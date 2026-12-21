//! Conservative storage proof for row-independent Cedar reads on SQLite.
//!
//! Mirrors `crates/schema-forge-postgres/src/cedar_read.rs`: executes metadata
//! verification, physical table/column inspection (`PRAGMA table_list` with
//! `strict = 1`, `PRAGMA table_xinfo`), unsafe-value certification, optional
//! `COUNT(*)`, and page `SELECT` inside a single pinned WAL `BEGIN DEFERRED`
//! read snapshot so every check observes identical schema and row state.
//!
//! Fail-closed: any projection, metadata drift, non-`STRICT` table, extra/missing
//! or generated column, unsupported field type, or unsafe stored value returns
//! `Ok(None)` so the caller falls back to full Cedar evaluation.

use std::collections::BTreeSet;

use schema_forge_backend::auth::CedarReadScope;
use schema_forge_backend::entity::QueryResult;
use schema_forge_backend::error::BackendError;
use schema_forge_core::query::{FieldPath, Filter, Query};
use schema_forge_core::types::{Cardinality, DynamicValue, FieldType, SchemaDefinition};
use sqlx::sqlite::SqliteRow;
use sqlx::Row;

use crate::backend::count_on;
use crate::ddl::quote_ident;
use crate::engine::SqliteEngine;
use crate::query::query_to_sql;
use crate::value::{bind_sql_values, row_to_entity};

fn database_error(error: sqlx::Error) -> BackendError {
    BackendError::QueryError {
        message: format!("Cedar-compatible read failed: {error}"),
    }
}

/// Certify physical SQLite storage shape and execute a row-independent Cedar
/// read under one pinned WAL snapshot.
pub(crate) async fn query_compatible(
    engine: &SqliteEngine,
    expected: &SchemaDefinition,
    query: &Query,
    scope: &CedarReadScope,
) -> Result<Option<QueryResult>, BackendError> {
    if engine.is_absent_read_only() {
        return Ok(None);
    }
    if query.projection.is_some()
        || query.schema != expected.id
        || expected.field("_tenant").is_some()
        || expected.field("id").is_some()
    {
        return Ok(None);
    }

    let mut tx = engine.begin_read().await?;

    // Check `_schema_metadata` exists in `main` and matches `expected` verbatim.
    let meta_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type = 'table' AND name = '_schema_metadata')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(database_error)?;
    if !meta_exists {
        return Ok(None);
    }

    let stored: Option<String> =
        sqlx::query_scalar("SELECT definition FROM main.\"_schema_metadata\" WHERE name = ?1")
            .bind(expected.name.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(database_error)?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    if serde_json::from_str::<SchemaDefinition>(&stored)
        .ok()
        .as_ref()
        != Some(expected)
    {
        return Ok(None);
    }

    // Certify the physical object is a regular `STRICT` table in `main` and is
    // not shadowed by a `temp` object of the same name on this connection.
    let table_rows =
        sqlx::query("SELECT schema, type, strict FROM pragma_table_list WHERE name = ?1")
            .bind(expected.name.as_str())
            .fetch_all(&mut *tx)
            .await
            .map_err(database_error)?;
    let mut main_meta = None;
    for row in table_rows {
        let schema_name: String = row.try_get("schema").map_err(database_error)?;
        if schema_name == "temp" {
            return Ok(None);
        }
        if schema_name == "main" {
            main_meta = Some(row);
        }
    }
    let Some(table_meta) = main_meta else {
        return Ok(None);
    };
    let table_type: String = table_meta.try_get("type").map_err(database_error)?;
    let strict: i64 = table_meta.try_get("strict").map_err(database_error)?;
    if table_type != "table" || strict != 1 {
        return Ok(None);
    }

    // `pragma_table_xinfo` omits column collations. Inspect the table DDL in
    // the same pinned read snapshot and fail closed if an explicit `COLLATE`
    // clause (e.g. `COLLATE NOCASE` / `RTRIM`) is present, since non-BINARY
    // collations diverge from Cedar's case-sensitive string comparisons.
    let table_ddl: Option<Option<String>> =
        sqlx::query_scalar("SELECT sql FROM main.sqlite_schema WHERE type = 'table' AND name = ?1")
            .bind(expected.name.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(database_error)?;
    let Some(Some(table_ddl)) = table_ddl else {
        return Ok(None);
    };
    if ddl_contains_collate(&table_ddl) {
        return Ok(None);
    }

    // Inspect every column including hidden/generated columns.
    let columns: Vec<SqliteRow> =
        sqlx::query("SELECT name, type, hidden FROM pragma_table_xinfo(?1)")
            .bind(expected.name.as_str())
            .fetch_all(&mut *tx)
            .await
            .map_err(database_error)?;
    let Some(proof) = certify_columns(expected, &columns)? else {
        return Ok(None);
    };

    // Single-scan certification: only the first rejected row evaluates CASE.
    let table = quote_ident(expected.name.as_str());
    let cases = proof
        .unsafe_values
        .iter()
        .enumerate()
        .map(|(index, check)| format!("WHEN {} THEN {index}", check.predicate))
        .collect::<Vec<_>>()
        .join(" ");
    let predicates = proof
        .unsafe_values
        .iter()
        .map(|check| check.predicate.as_str())
        .collect::<Vec<_>>()
        .join(" OR ");
    let unsafe_sql = format!("SELECT CASE {cases} END FROM {table} WHERE {predicates} LIMIT 1");
    let rejected: Option<i64> = sqlx::query_scalar(&unsafe_sql)
        .fetch_optional(&mut *tx)
        .await
        .map_err(database_error)?;
    if let Some(index) = rejected {
        if let Some(check) = usize::try_from(index)
            .ok()
            .and_then(|i| proof.unsafe_values.get(i))
        {
            tracing::debug!(
                schema = %expected.name,
                field = %check.field,
                reason = check.reason,
                "SQLite Cedar storage certification fell back"
            );
        }
        return Ok(None);
    }

    let scoped = scoped_query(query, scope, proof.has_tenant, expected);
    let total = if scoped.include_total {
        Some(count_on(&mut tx, &scoped, expected.name.as_str(), Some(expected)).await?)
    } else {
        None
    };

    let compiled = query_to_sql(&scoped, expected.name.as_str(), Some(expected))?;
    let rows = sqlx::query_with(&compiled.sql, bind_sql_values(&compiled.params)?)
        .fetch_all(&mut *tx)
        .await
        .map_err(database_error)?;
    let entities = rows
        .iter()
        .map(|row| row_to_entity(row, &expected.name, Some(expected)))
        .collect::<Result<Vec<_>, _>>()?;

    tx.commit().await?;
    Ok(Some(QueryResult::new(entities, total)))
}

struct StorageProof {
    has_tenant: bool,
    unsafe_values: Vec<UnsafeValueCheck>,
}

struct UnsafeValueCheck {
    field: String,
    reason: &'static str,
    predicate: String,
}

impl UnsafeValueCheck {
    fn new(field: &str, reason: &'static str, predicate: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason,
            predicate: predicate.into(),
        }
    }
}

fn skip_quoted(bytes: &[u8], start: usize, close: u8, doubled_escape: bool) -> Option<usize> {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == close {
            if doubled_escape && bytes.get(i + 1) == Some(&close) {
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Returns `true` if a `CREATE TABLE` DDL statement contains an unquoted
/// `COLLATE` keyword (outside string literals, quoted identifiers, and SQL
/// comments) or malformed/unterminated quoting or comment syntax (fail closed).
fn ddl_contains_collate(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                let Some(next) = skip_quoted(bytes, i + 1, bytes[i], true) else {
                    return true;
                };
                i = next;
            }
            b'[' => {
                let Some(next) = skip_quoted(bytes, i + 1, b']', false) else {
                    return true;
                };
                i = next;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let Some(rel) = bytes[i + 2..].windows(2).position(|w| w == b"*/") else {
                    return true;
                };
                i += rel + 4;
            }
            b if is_sqlite_ident_byte(b) => {
                let start = i;
                i += 1;
                while i < bytes.len() && is_sqlite_ident_byte(bytes[i]) {
                    i += 1;
                }
                if bytes[start..i].eq_ignore_ascii_case(b"collate") {
                    return true;
                }
            }
            _ => i += 1,
        }
    }

    false
}

fn is_sqlite_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// SQL predicate matching any row whose `id` does NOT conform to the strict
/// TypeID shape (`[prefix_]suffix` with 26-char Crockford base32 suffix whose
/// first char is `0..=7`, optional `[a-z]([a-z_]*[a-z])?` prefix up to 63 chars).
///
/// `length(CAST("id" AS BLOB)) = length("id")` rejects embedded NUL (`\x00`)
/// bytes and multi-byte UTF-8, preventing SQLite's NUL-truncating `length()`,
/// `substr()`, and `GLOB` functions from over-certifying `"valid\0evil"`.
fn id_unsafe_predicate() -> &'static str {
    r#"NOT (
        "id" IS NOT NULL
        AND length(CAST("id" AS BLOB)) = length("id")
        AND length("id") BETWEEN 26 AND 90
        AND substr("id", -26, 1) GLOB '[0-7]'
        AND NOT (substr("id", -26) GLOB '*[^0-9a-hjkmnp-tv-z]*')
        AND (
            length("id") = 26
            OR (
                length("id") >= 28
                AND substr("id", -27, 1) = '_'
                AND NOT (substr("id", 1, length("id") - 27) GLOB '*[^a-z_]*')
                AND substr("id", 1, 1) GLOB '[a-z]'
                AND substr("id", -28, 1) GLOB '[a-z]'
            )
        )
    )"#
}

/// SQL predicate matching any non-null `_tenant` identity that is empty,
/// contains embedded NUL / non-ASCII bytes, or contains characters outside
/// `[a-zA-Z0-9_:-]`.
fn tenant_unsafe_predicate() -> &'static str {
    r#"("_tenant" IS NOT NULL AND (
        "_tenant" = ''
        OR length(CAST("_tenant" AS BLOB)) != length("_tenant")
        OR "_tenant" GLOB '*[^a-zA-Z0-9_:-]*'
    ))"#
}

/// SQL predicate matching any non-null `DateTime` value that is NOT a valid
/// ASCII calendar RFC3339 timestamp in `0001-01-01`..`9999-12-31` (rejecting
/// embedded NUL bytes and non-ASCII characters).
fn datetime_unsafe_predicate(col: &str) -> String {
    format!(
        r#"({col} IS NOT NULL AND NOT (
            length(CAST({col} AS BLOB)) = length({col})
            AND length({col}) >= 20
            AND substr({col}, 1, 19) GLOB '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]T[0-2][0-9]:[0-5][0-9]:[0-5][0-9]'
            AND substr({col}, 1, 4) >= '0001'
            AND substr({col}, 12, 2) <= '23'
            AND strftime('%Y-%m-%d', substr({col}, 1, 10)) IS substr({col}, 1, 10)
            AND (
                substr({col}, 20) = 'Z'
                OR (
                    length({col}) BETWEEN 22 AND 30
                    AND substr({col}, 20) GLOB '.[0-9]*Z'
                    AND NOT (substr({col}, 21, length({col}) - 21) GLOB '*[^0-9]*')
                )
                OR (
                    length({col}) = 25
                    AND substr({col}, 20) GLOB '[+-][0-2][0-9]:[0-5][0-9]'
                    AND substr({col}, 21, 2) <= '23'
                )
                OR (
                    length({col}) BETWEEN 27 AND 35
                    AND substr({col}, 20) GLOB '.[0-9]*[+-][0-2][0-9]:[0-5][0-9]'
                    AND substr({col}, -5, 2) <= '23'
                    AND NOT (substr({col}, 21, length({col}) - 26) GLOB '*[^0-9]*')
                )
            )
        ))"#
    )
}

/// SQL predicate matching any non-null `Array(Text|RichText|Enum)` column that
/// contains a raw NUL byte (which would truncate SQLite's JSON parser while
/// failing `serde_json`), invalid JSON, a non-array JSON value, or any
/// non-string element.
///
/// Qualifies the outer column with `table` and aliases `json_each` so columns
/// literally named `value`, `type`, `key`, etc. never collide with `json_each`'s
/// own virtual-table columns.
fn array_unsafe_predicate(table: &str, col: &str) -> String {
    let qcol = format!("{}.{}", quote_ident(table), quote_ident(col));
    format!(
        "({qcol} IS NOT NULL AND (CASE WHEN instr(CAST({qcol} AS BLOB), X'00') > 0 OR NOT json_valid({qcol}) THEN 1 WHEN json_type({qcol}) != 'array' THEN 1 ELSE EXISTS (SELECT 1 FROM json_each({qcol}) AS \"__sf_je\" WHERE \"__sf_je\".\"type\" != 'text') END))"
    )
}

fn certify_columns(
    schema: &SchemaDefinition,
    columns: &[SqliteRow],
) -> Result<Option<StorageProof>, BackendError> {
    let mut names = BTreeSet::new();
    let mut proof = StorageProof {
        has_tenant: false,
        unsafe_values: vec![UnsafeValueCheck::new(
            "id",
            "identifier_shape",
            id_unsafe_predicate(),
        )],
    };

    for column in columns {
        let name: String = column.try_get("name").map_err(database_error)?;
        let sql_type: String = column.try_get("type").map_err(database_error)?;
        let hidden: i64 = column.try_get("hidden").map_err(database_error)?;
        // Reject hidden or generated columns.
        if hidden != 0 {
            return Ok(None);
        }
        names.insert(name.clone());

        if name == "id" {
            if !sql_type.eq_ignore_ascii_case("TEXT") {
                return Ok(None);
            }
            continue;
        }
        if name == "_tenant" && schema.field(&name).is_none() {
            if !sql_type.eq_ignore_ascii_case("TEXT") {
                return Ok(None);
            }
            proof.has_tenant = true;
            proof.unsafe_values.push(UnsafeValueCheck::new(
                "_tenant",
                "tenant_identity",
                tenant_unsafe_predicate(),
            ));
            continue;
        }

        let Some(field) = schema.field(&name) else {
            return Ok(None);
        };
        let Some(expected_type) = supported_type(&field.field_type) else {
            return Ok(None);
        };
        if !sql_type.eq_ignore_ascii_case(expected_type) {
            return Ok(None);
        }

        let col = quote_ident(&name);
        if !field.is_hidden() && field.is_required() && !matches!(field.field_type, FieldType::Json)
        {
            proof.unsafe_values.push(UnsafeValueCheck::new(
                &name,
                "required_null",
                format!("{col} IS NULL"),
            ));
        }
        if matches!(field.field_type, FieldType::Boolean) {
            proof.unsafe_values.push(UnsafeValueCheck::new(
                &name,
                "boolean_domain",
                format!("({col} IS NOT NULL AND {col} NOT IN (0, 1))"),
            ));
        }
        if matches!(field.field_type, FieldType::Array(_)) {
            proof.unsafe_values.push(UnsafeValueCheck::new(
                &name,
                "array_shape",
                array_unsafe_predicate(schema.name.as_str(), &name),
            ));
        }
        if matches!(field.field_type, FieldType::DateTime) {
            proof.unsafe_values.push(UnsafeValueCheck::new(
                &name,
                "date_range",
                datetime_unsafe_predicate(&col),
            ));
        }
    }

    if (schema.is_tenanted() && !proof.has_tenant)
        || !names.contains("id")
        || schema
            .fields
            .iter()
            .any(|field| !names.contains(field.name.as_str()))
    {
        return Ok(None);
    }

    Ok(Some(proof))
}

fn supported_type(field: &FieldType) -> Option<&'static str> {
    match field {
        FieldType::Text(_) | FieldType::RichText | FieldType::Enum(_) => Some("TEXT"),
        FieldType::Integer(_) => Some("INTEGER"),
        FieldType::Float(_) => Some("REAL"),
        FieldType::Boolean => Some("INTEGER"),
        FieldType::DateTime => Some("TEXT"),
        FieldType::Json => Some("TEXT"),
        FieldType::Relation {
            cardinality: Cardinality::One,
            ..
        } => Some("TEXT"),
        FieldType::Array(inner)
            if matches!(
                inner.as_ref(),
                FieldType::Text(_) | FieldType::RichText | FieldType::Enum(_)
            ) =>
        {
            Some("TEXT")
        }
        _ => None,
    }
}

fn scoped_query(
    query: &Query,
    scope: &CedarReadScope,
    has_tenant: bool,
    schema: &SchemaDefinition,
) -> Query {
    let mut query = query.clone();
    if let CedarReadScope::TenantMembers(members) = scope {
        if has_tenant {
            let root = schema.annotations.iter().any(|annotation| {
                matches!(
                    annotation,
                    schema_forge_core::types::Annotation::Tenant(
                        schema_forge_core::types::TenantKind::Root
                    )
                )
            });
            let tenant = Filter::in_set(
                FieldPath::single(if root { "id" } else { "_tenant" }),
                members.iter().cloned().map(DynamicValue::Text).collect(),
            );
            let tenant = if schema.is_tenanted() {
                tenant
            } else {
                // Legacy unannotated resources may carry tenant metadata; their
                // generated guard permits missing metadata, so retain parity.
                Filter::Or {
                    filters: vec![
                        Filter::eq(FieldPath::single("_tenant"), DynamicValue::Null),
                        tenant,
                    ],
                }
            };
            query.filter = Some(match query.filter.take() {
                Some(filter) => Filter::And {
                    filters: vec![filter, tenant],
                },
                None => tenant,
            });
        }
    }
    query
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_core::types::{
        EntityId, FieldDefinition, FieldName, SchemaId, SchemaName, TextConstraints,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    async fn check_predicate(col: &str, predicate: &str, cases: &[(Option<&str>, bool)]) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(&format!(
            "CREATE TABLE \"T\" ({} TEXT) STRICT",
            quote_ident(col)
        ))
        .execute(&pool)
        .await
        .unwrap();
        let sql = format!("SELECT EXISTS(SELECT 1 FROM \"T\" WHERE ({predicate}))");
        for &(val, accepted) in cases {
            sqlx::query("DELETE FROM \"T\"")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO \"T\" VALUES (?1)")
                .bind(val)
                .execute(&pool)
                .await
                .unwrap();
            let is_unsafe: i64 = sqlx::query_scalar(&sql).fetch_one(&pool).await.unwrap();
            assert_eq!(
                is_unsafe == 0,
                accepted,
                "{col} certification mismatch for {val:?}"
            );
        }
        pool.close().await;
    }

    async fn exec_bind(engine: &SqliteEngine, sql: &str, val: &str) {
        let mut tx = engine.begin_write().await.unwrap();
        sqlx::query(sql).bind(val).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn id_unsafe_predicate_matches_exact_typeid_boundaries() {
        let sample = EntityId::new("contact");
        let suffix = sample.as_str().rsplit_once('_').unwrap().1;
        let owned = [
            (format!("a_{suffix}"), true),
            (suffix.to_string(), true),
            (format!("{}_{suffix}", "a".repeat(63)), true),
            (format!("a_b_{suffix}"), true),
            (format!("{}_{suffix}", "a".repeat(64)), false),
            (format!("_a_{suffix}"), false),
            (format!("a__{suffix}"), false),
            (format!("1_{suffix}"), false),
            (format!("a_8{}", &suffix[1..]), false),
            (format!("a_{}i", &suffix[..25]), false),
            (format!("a_{}", &suffix[..25]), false),
            (format!("a_{suffix}0"), false),
            (format!("a_{suffix}\0evil"), false),
            (format!("a_{suffix}\0"), false),
            (format!("{suffix}\0evil"), false),
            (format!("\0a_{suffix}"), false),
            (String::new(), false),
        ];
        for (id, accepted) in &owned {
            if *accepted {
                assert!(EntityId::parse(id).is_ok(), "must parse: {id}");
            }
        }
        let cases: Vec<_> = owned
            .iter()
            .map(|(id, ok)| (Some(id.as_str()), *ok))
            .collect();
        check_predicate("id", id_unsafe_predicate(), &cases).await;
    }

    #[tokio::test]
    async fn tenant_datetime_and_array_predicates_reject_nul_and_invalid_values() {
        check_predicate(
            "_tenant",
            tenant_unsafe_predicate(),
            &[
                (None, true),
                (Some("tenant_a"), true),
                (Some("Org-1:sub_2"), true),
                (Some(""), false),
                (Some("has\"quote"), false),
                (Some("has space"), false),
                (Some("tenant_a\0evil"), false),
                (Some("tenant_a\0"), false),
                (Some("\0"), false),
                (Some("tenant_é"), false),
            ],
        )
        .await;

        check_predicate(
            "ts",
            &datetime_unsafe_predicate("\"ts\""),
            &[
                (Some("2026-01-01T00:00:00.000000000Z"), true),
                (Some("2026-01-01T00:00:00Z"), true),
                (Some("2024-02-29T23:59:59.5+02:30"), true),
                (Some("0001-01-01T00:00:00.000000000Z"), true),
                (Some("9999-12-31T23:59:59.999999999Z"), true),
                (None, true),
                (Some("infinity"), false),
                (Some("0000-01-01T00:00:00Z"), false),
                (Some("2025-02-29T00:00:00Z"), false),
                (Some("2026-02-30T00:00:00Z"), false),
                (Some("2026-13-01T00:00:00Z"), false),
                (Some("2026-00-01T00:00:00Z"), false),
                (Some("2026-01-00T00:00:00Z"), false),
                (Some("2026-01-32T00:00:00Z"), false),
                (Some("2026-01-01T24:00:00Z"), false),
                (Some("2026-01-01T00:00:00.12aZ"), false),
                (Some("2026-01-01T00:00:00Zjunk"), false),
                (Some("2026-01-01T00:00:00Z\0evil"), false),
                (Some("2026-01-01T00:00:00.000000000Z\0"), false),
                (Some("\x002026-01-01T00:00:00Z"), false),
                (Some(""), false),
            ],
        )
        .await;

        let array_cases = [
            (None, true),
            (Some("[]"), true),
            (Some(r#"["ok","café","日本語"]"#), true),
            (Some(r#"["escaped\u0000ok"]"#), true),
            (Some("[\"ok\"]\0evil"), false),
            (Some("[\"ok\"]\0"), false),
            (Some("[\"raw\0nul\"]"), false),
            (Some(r#"["ok",null]"#), false),
            (Some("[1,2]"), false),
            (Some("not-json"), false),
        ];
        for col in ["tags", "value", "type"] {
            check_predicate(col, &array_unsafe_predicate("T", col), &array_cases).await;
        }
    }

    #[test]
    fn ddl_contains_collate_distinguishes_keyword_from_literals_identifiers_and_comments() {
        for rejected in [
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "_tenant" TEXT COLLATE NOCASE) STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "label" TEXT collate rtrim) STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "label" TEXT COLLATE BINARY) STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "label" TEXT COLLATE"NOCASE") STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "label" TEXT/*note*/COLLATE NOCASE) STRICT"#,
            "CREATE TABLE \"T\" (\"id\" TEXT PRIMARY KEY, \"label\" TEXT -- note\nCOLLATE NOCASE) STRICT",
            r#"CREATE TABLE "T" ("label" TEXT DEFAULT 'a''b' COLLATE NOCASE) STRICT"#,
            r#"CREATE TABLE "T" ("a" TEXT DEFAULT 'unterminated)"#,
            r#"CREATE TABLE "T" ("a" TEXT /* unterminated)"#,
            r#"CREATE TABLE "T" ([unterminated TEXT)"#,
        ] {
            assert!(ddl_contains_collate(rejected), "expected reject: {rejected}");
        }
        for allowed in [
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY NOT NULL, "label" TEXT) STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, "collate" TEXT DEFAULT 'COLLATE NOCASE') STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, `collate` TEXT DEFAULT 'it''s COLLATE') STRICT"#,
            r#"CREATE TABLE "T" ("id" TEXT PRIMARY KEY, [collate] TEXT, collate_mode TEXT) STRICT"#,
            "CREATE TABLE \"T\" (\"id\" TEXT PRIMARY KEY, \"a\" TEXT -- COLLATE NOCASE\n) STRICT /* COLLATE RTRIM */",
        ] {
            assert!(!ddl_contains_collate(allowed), "unexpected reject: {allowed}");
        }
    }

    #[tokio::test]
    async fn query_compatible_rejects_nul_poisoned_values_and_collate_columns() {
        let engine = SqliteEngine::connect_in_memory().await.unwrap();
        let text = || FieldType::Text(TextConstraints::unconstrained());
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("CollateProof").unwrap(),
            vec![
                FieldDefinition::new(FieldName::new("collate").unwrap(), text()),
                FieldDefinition::new(FieldName::new("ts").unwrap(), FieldType::DateTime),
                FieldDefinition::new(
                    FieldName::new("value").unwrap(),
                    FieldType::Array(Box::new(text())),
                ),
            ],
            vec![],
        )
        .unwrap();

        engine
            .execute_raw_write_sql(
                r#"CREATE TABLE "_schema_metadata" ("name" TEXT PRIMARY KEY NOT NULL, "definition" TEXT NOT NULL) STRICT"#,
            )
            .await
            .unwrap();
        {
            let mut tx = engine.begin_write().await.unwrap();
            sqlx::query(r#"INSERT INTO "_schema_metadata" ("name", "definition") VALUES (?1, ?2)"#)
                .bind(schema.name.as_str())
                .bind(serde_json::to_string(&schema).unwrap())
                .execute(&mut *tx)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        // Baseline: STRICT table with quoted `"collate"` column, `'COLLATE NOCASE'` literal,
        // and an array field literally named `"value"` certifies cleanly.
        engine
            .execute_raw_write_sql(
                r#"CREATE TABLE "CollateProof" (
                    "id" TEXT PRIMARY KEY NOT NULL, "_tenant" TEXT,
                    "collate" TEXT DEFAULT 'COLLATE NOCASE', "ts" TEXT, "value" TEXT
                ) STRICT"#,
            )
            .await
            .unwrap();

        let valid_id = EntityId::new("collateproof").to_string();
        exec_bind(
            &engine,
            r#"INSERT INTO "CollateProof" ("id", "_tenant", "collate", "ts", "value")
               VALUES (?1, 'tenant_a', 'ok', '2026-01-01T00:00:00Z', '["ok"]')"#,
            &valid_id,
        )
        .await;

        let query = Query::new(schema.id.clone());
        let scope = CedarReadScope::TenantMembers(vec!["tenant_a".into()]);
        assert_eq!(
            query_compatible(&engine, &schema, &query, &scope)
                .await
                .unwrap()
                .unwrap()
                .total_count,
            Some(1)
        );

        let nul_id = format!("{valid_id}\0evil");
        for (col, bad, restore) in [
            ("id", nul_id.as_str(), valid_id.as_str()),
            ("_tenant", "tenant_a\0evil", "tenant_a"),
            ("ts", "2026-01-01T00:00:00Z\0evil", "2026-01-01T00:00:00Z"),
            ("ts", "2026-13-01T00:00:00Z", "2026-01-01T00:00:00Z"),
            ("value", "[\"ok\"]\0evil", "[\"ok\"]"),
            ("value", "[\"ok\",1]", "[\"ok\"]"),
            ("value", "not-json", "[\"ok\"]"),
        ] {
            let update = format!(r#"UPDATE "CollateProof" SET {} = ?1"#, quote_ident(col));
            exec_bind(&engine, &update, bad).await;
            assert!(
                query_compatible(&engine, &schema, &query, &scope)
                    .await
                    .unwrap()
                    .is_none(),
                "unsafe {col}={bad:?} must fail closed"
            );
            exec_bind(&engine, &update, restore).await;
        }

        // STRICT table with `COLLATE NOCASE` on `_tenant` must fail closed.
        engine
            .execute_raw_write_sql(r#"DROP TABLE "CollateProof""#)
            .await
            .unwrap();
        engine
            .execute_raw_write_sql(
                r#"CREATE TABLE "CollateProof" (
                    "id" TEXT PRIMARY KEY NOT NULL, "_tenant" TEXT COLLATE NOCASE,
                    "collate" TEXT, "ts" TEXT, "value" TEXT
                ) STRICT"#,
            )
            .await
            .unwrap();
        exec_bind(
            &engine,
            r#"INSERT INTO "CollateProof" ("id", "_tenant", "collate", "ts", "value")
               VALUES (?1, 'TENANT_A', 'ok', '2026-01-01T00:00:00Z', '["ok"]')"#,
            &valid_id,
        )
        .await;
        assert!(
            query_compatible(&engine, &schema, &query, &scope)
                .await
                .unwrap()
                .is_none(),
            "STRICT table with COLLATE NOCASE must fail closed"
        );

        engine.close().await;
    }
}
