//! Atomic 12-step shadow-table rebuild executor and cross-schema FK reconciler.
//!
//! Follows SQLite's canonical 12-step `ALTER TABLE` procedure (with `PRAGMA
//! foreign_keys = OFF` and `PRAGMA legacy_alter_table = OFF` managed outside
//! the transaction by [`crate::engine::SqliteEngine::begin_rebuild`]):
//!
//! 1. Capture existing user triggers & custom (non-SchemaForge) indexes on `"T"`.
//!    Refuse atomically if any custom trigger references a renamed or dropped column.
//! 2. `CREATE TABLE "__forge_rebuild_T" (...) STRICT` (with canonical constraints & FKs).
//! 3. `INSERT INTO "__forge_rebuild_T" (...) SELECT ... FROM "T"` (atomic copy + transform).
//! 4. `DROP TABLE "T"` (never rename `"T"` first, since `legacy_alter_table=OFF` rewrites child FKs).
//! 5. `ALTER TABLE "__forge_rebuild_T" RENAME TO "T"`.
//! 6. Recreate managed indexes/uniques from [`TableSpec`] plus captured custom indexes.
//! 7. Recreate captured triggers.
//! 8. Run `PRAGMA foreign_key_check` on `"T"` and every table referencing `"T"`.

use std::collections::{BTreeMap, BTreeSet};

use schema_forge_backend::error::BackendError;
use schema_forge_core::types::{
    BytesConstraints, Cardinality, DefaultValue, FieldName, FieldType, FloatConstraints,
    IntegerConstraints, SchemaDefinition, SchemaName, TextConstraints,
};
use sqlx::sqlite::SqliteConnection;
use sqlx::Row;

use crate::ddl::{
    field_type_to_sqlite, quote_ident, ColumnProjection, ColumnSpec, TablePlan, TableSpec,
};
use crate::error::map_migration_error;

async fn exec_ddl(
    conn: &mut SqliteConnection,
    sql: &str,
    step: impl Into<String>,
) -> Result<(), BackendError> {
    sqlx::query(sql)
        .execute(&mut *conn)
        .await
        .map_err(|err| map_migration_error(err, step))?;
    Ok(())
}

/// List all non-internal table names present in `sqlite_schema`.
///
/// Uses case-sensitive `NOT GLOB 'sqlite_*'` (not case-insensitive wildcard
/// `NOT LIKE 'sqlite_%'`) so valid user schema names like `SqliteJob` are preserved.
pub(crate) async fn list_existing_tables(
    conn: &mut SqliteConnection,
) -> Result<BTreeSet<String>, BackendError> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*';",
    )
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, "list SQLite tables"))?;
    Ok(names.into_iter().collect())
}

/// Check whether a table exists in `sqlite_schema` (exact case match).
pub(crate) async fn table_exists(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<bool, BackendError> {
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1 LIMIT 1;",
    )
    .bind(table)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, format!("check table existence '{table}'")))?;
    Ok(exists.is_some())
}

/// Reject distinct-case schema/table name collisions (e.g. `ApiKey` vs `APIKey`).
///
/// SQLite treats table identifiers ASCII-case-insensitively even when double-quoted,
/// so `CREATE TABLE IF NOT EXISTS "APIKey"` would silently merge into `"ApiKey"`.
pub(crate) async fn ensure_no_table_name_collision(
    conn: &mut SqliteConnection,
    name: &SchemaName,
) -> Result<(), BackendError> {
    let target = name.as_str();
    let physical: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema \
         WHERE type IN ('table', 'view') AND lower(name) = lower(?1) AND name != ?1 \
         LIMIT 1;",
    )
    .bind(target)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, format!("check table name collision '{target}'")))?;
    if let Some(existing) = physical {
        return Err(BackendError::MigrationFailed {
            step: format!("ensure schema '{target}'"),
            reason: format!(
                "SQLite table name '{target}' collides case-insensitively with existing table '{existing}'"
            ),
        });
    }
    if table_exists(conn, crate::backend::SCHEMA_META_TABLE).await? {
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT \"name\" FROM \"_schema_metadata\" \
             WHERE lower(\"name\") = lower(?1) AND \"name\" != ?1 \
             LIMIT 1;",
        )
        .bind(target)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|err| {
            map_migration_error(err, format!("check metadata name collision '{target}'"))
        })?;
        if let Some(existing) = stored {
            return Err(BackendError::MigrationFailed {
                step: format!("store schema metadata '{target}'"),
                reason: format!(
                    "schema name '{target}' collides case-insensitively with existing schema '{existing}'"
                ),
            });
        }
    }
    Ok(())
}

struct PhysicalColumn {
    name: String,
    col_type: String,
    notnull: bool,
    dflt_value: Option<String>,
}

/// Return `(has_tenant, user_columns)` for `table` via `PRAGMA table_info`.
async fn introspect_table_columns(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<(bool, Vec<PhysicalColumn>), BackendError> {
    let rows = sqlx::query(&format!("PRAGMA table_info({});", quote_ident(table)))
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| map_migration_error(err, format!("introspect table '{table}'")))?;

    let mut cols = Vec::with_capacity(rows.len());
    let mut has_tenant = false;
    for row in &rows {
        let name: String = row
            .try_get("name")
            .map_err(|err| map_migration_error(err, "read table_info.name"))?;
        let col_type: String = row
            .try_get("type")
            .map_err(|err| map_migration_error(err, "read table_info.type"))?;
        let notnull: i64 = row
            .try_get("notnull")
            .map_err(|err| map_migration_error(err, "read table_info.notnull"))?;
        let dflt_value: Option<String> = row.try_get("dflt_value").unwrap_or(None);
        if name == "_tenant" {
            has_tenant = true;
        } else if name != "id" {
            cols.push(PhysicalColumn {
                name,
                col_type,
                notnull: notnull != 0,
                dflt_value,
            });
        }
    }
    Ok((has_tenant, cols))
}

fn parse_sqlite_default(raw: &str, field_type: &FieldType) -> Option<DefaultValue> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("NULL") {
        return None;
    }
    if matches!(field_type, FieldType::Boolean) {
        return match trimmed {
            "1" | "true" | "TRUE" => Some(DefaultValue::Boolean(true)),
            "0" | "false" | "FALSE" => Some(DefaultValue::Boolean(false)),
            _ => None,
        };
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return Some(DefaultValue::String(inner.replace("''", "'")));
    }
    if trimmed == "(-9223372036854775807 - 1)" {
        return Some(DefaultValue::Integer(i64::MIN));
    }
    if matches!(field_type, FieldType::Float(_)) {
        let unparen = trimmed.trim_start_matches('(').trim_end_matches(')').trim();
        if unparen.parse::<f64>().is_ok_and(f64::is_finite) {
            return Some(DefaultValue::Float(unparen.to_owned()));
        }
        return None;
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return Some(DefaultValue::Integer(i));
    }
    if trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
        return Some(DefaultValue::Float(trimmed.to_owned()));
    }
    None
}

/// Reconcile stored [`SchemaDefinition`] metadata with the live physical table shape
/// (`PRAGMA table_info` / `index_list` / `foreign_key_list`) so standalone or sequential
/// `apply_migration` calls preserve `_tenant`, `NOT NULL`, defaults, indexes, uniques,
/// and any columns added before metadata was stored.
pub(crate) async fn hydrate_live_table_spec(
    conn: &mut SqliteConnection,
    table: &SchemaName,
    stored: Option<&SchemaDefinition>,
) -> Result<Option<TableSpec>, BackendError> {
    if !table_exists(conn, table.as_str()).await? {
        return Ok(stored.map(TableSpec::from_schema));
    }

    let (has_tenant, physical_cols) = introspect_table_columns(conn, table.as_str()).await?;
    let (indexed_cols, unique_cols, live_unique_per_tenant) =
        introspect_indexes(conn, table.as_str()).await?;

    let mut spec = stored
        .map(TableSpec::from_schema)
        .unwrap_or_else(|| TableSpec {
            name: table.clone(),
            tenanted: has_tenant,
            unique_per_tenant: false,
            columns: Vec::new(),
        });
    spec.tenanted |= has_tenant;

    let physical_meta: BTreeMap<&str, &PhysicalColumn> = physical_cols
        .iter()
        .map(|col| (col.name.as_str(), col))
        .collect();
    spec.columns
        .retain(|col| physical_meta.contains_key(col.name.as_str()));

    for col in &mut spec.columns {
        let name = col.name.as_str();
        if let Some(phys) = physical_meta.get(name) {
            col.required = phys.notnull;
            if !phys
                .col_type
                .eq_ignore_ascii_case(field_type_to_sqlite(&col.field_type))
            {
                col.field_type = infer_field_type(&phys.col_type);
            }
            col.default = phys
                .dflt_value
                .as_deref()
                .and_then(|raw| parse_sqlite_default(raw, &col.field_type));
        }
        col.indexed = indexed_cols.contains(name);
        col.unique = unique_cols.contains(name);
    }
    if !unique_cols.is_empty() {
        spec.unique_per_tenant = live_unique_per_tenant;
    }

    let spec_names: BTreeSet<String> = spec.columns.iter().map(|c| c.name.to_string()).collect();
    if physical_cols.iter().any(|c| !spec_names.contains(&c.name)) {
        let fk_map = introspect_fks_map(conn, table.as_str()).await?;
        for phys in physical_cols {
            if spec_names.contains(&phys.name) {
                continue;
            }
            if let Ok(fname) = FieldName::new(&phys.name) {
                let field_type = fk_map
                    .get(&phys.name)
                    .and_then(|t| SchemaName::new(t).ok())
                    .map(|target| FieldType::Relation {
                        target,
                        cardinality: Cardinality::One,
                    })
                    .unwrap_or_else(|| infer_field_type(&phys.col_type));
                let default = phys
                    .dflt_value
                    .as_deref()
                    .and_then(|raw| parse_sqlite_default(raw, &field_type));
                spec.columns.push(ColumnSpec {
                    name: fname,
                    field_type,
                    required: phys.notnull,
                    indexed: indexed_cols.contains(&phys.name),
                    unique: unique_cols.contains(&phys.name),
                    default,
                });
            }
        }
    }

    Ok(Some(spec))
}

fn infer_field_type(sqlite_type: &str) -> FieldType {
    match sqlite_type.to_ascii_uppercase().as_str() {
        "INTEGER" | "INT" => FieldType::Integer(IntegerConstraints::unconstrained()),
        "REAL" => FieldType::Float(FloatConstraints::unconstrained()),
        "BLOB" => FieldType::Bytes(BytesConstraints::unconstrained()),
        _ => FieldType::Text(TextConstraints::unconstrained()),
    }
}

async fn index_columns(
    conn: &mut SqliteConnection,
    index_name: &str,
) -> Result<Vec<String>, BackendError> {
    let rows = sqlx::query(&format!("PRAGMA index_info({});", quote_ident(index_name)))
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| map_migration_error(err, format!("read index_info '{index_name}'")))?;
    let mut cols = Vec::with_capacity(rows.len());
    for row in rows {
        if let Ok(Some(name)) = row.try_get::<Option<String>, _>("name") {
            cols.push(name);
        }
    }
    Ok(cols)
}

async fn introspect_indexes(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<(BTreeSet<String>, BTreeSet<String>, bool), BackendError> {
    let rows = sqlx::query(&format!("PRAGMA index_list({});", quote_ident(table)))
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| map_migration_error(err, format!("introspect indexes for '{table}'")))?;

    let mut indexed = BTreeSet::new();
    let mut unique = BTreeSet::new();
    let mut unique_per_tenant = false;
    let idx_prefix = format!("idx_{table}_");
    let uq_prefix = format!("uq_{table}_");

    for row in rows {
        let name: String = row
            .try_get("name")
            .map_err(|err| map_migration_error(err, "read index_list.name"))?;
        let is_unique: i64 = row
            .try_get("unique")
            .map_err(|err| map_migration_error(err, "read index_list.unique"))?;
        let partial: i64 = row.try_get("partial").unwrap_or(0);
        // Partial indexes are always custom user indexes, never SchemaForge-managed.
        if partial != 0 {
            continue;
        }

        if name.starts_with(&uq_prefix) && is_unique != 0 {
            let cols = index_columns(conn, &name).await?;
            match cols.as_slice() {
                [first, second] if first == "_tenant" && name == format!("{uq_prefix}{second}") => {
                    unique_per_tenant = true;
                    unique.insert(second.clone());
                }
                [only] if name == format!("{uq_prefix}{only}") => {
                    unique.insert(only.clone());
                }
                _ => {}
            }
        } else if name.starts_with(&idx_prefix) && is_unique == 0 {
            // Inspect actual indexed column via `PRAGMA index_info` and require exact
            // managed index name so system `_tenant` indexes or custom `idx_{table}_*`
            // indexes never collide with or promote user columns.
            let cols = index_columns(conn, &name).await?;
            if let [only] = cols.as_slice() {
                if only != "_tenant" && name == format!("{idx_prefix}{only}") {
                    indexed.insert(only.clone());
                }
            }
        }
    }

    Ok((indexed, unique, unique_per_tenant))
}

async fn introspect_fks_map(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<BTreeMap<String, String>, BackendError> {
    Ok(list_table_foreign_keys(conn, table)
        .await?
        .into_iter()
        .filter(|fk| fk.to_col == "id")
        .map(|fk| (fk.from_col, fk.target_table))
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveForeignKey {
    pub id: i64,
    pub from_col: String,
    pub target_table: String,
    pub to_col: String,
    pub on_delete: String,
}

pub(crate) async fn list_table_foreign_keys(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<LiveForeignKey>, BackendError> {
    let rows = sqlx::query(&format!("PRAGMA foreign_key_list({});", quote_ident(table)))
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| map_migration_error(err, format!("introspect foreign keys '{table}'")))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(LiveForeignKey {
            id: row.try_get("id").unwrap_or(-1),
            target_table: row
                .try_get("table")
                .map_err(|err| map_migration_error(err, "read foreign_key_list.table"))?,
            from_col: row
                .try_get("from")
                .map_err(|err| map_migration_error(err, "read foreign_key_list.from"))?,
            to_col: row.try_get("to").unwrap_or_else(|_| "id".to_owned()),
            on_delete: row
                .try_get("on_delete")
                .unwrap_or_else(|_| "NO ACTION".to_owned()),
        });
    }
    Ok(out)
}

/// Check whether a SQLite `CREATE TRIGGER` statement references any column name in
/// `removed_or_renamed` (outside string literals, SQL comments, the trigger name,
/// and the target table name after `ON`).
fn trigger_references_any_column(sql: &str, removed_or_renamed: &[String]) -> Option<String> {
    if removed_or_renamed.is_empty() {
        return None;
    }
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut prev_keyword = String::new();
    let mut skip_next_ident = false;

    while i < len {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
            }
            // Single-quoted string literal — skip contents completely.
            b'\'' => {
                i += 1;
                while i < len {
                    if bytes[i] == b'\'' {
                        if i + 1 < len && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                prev_keyword.clear();
                skip_next_ident = false;
            }
            // Line comment (`-- ... \n`).
            b'-' if i + 1 < len && bytes[i + 1] == b'-' => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            // Block comment (`/* ... */`).
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < len {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Double-quoted or backtick-quoted identifier (preserve UTF-8 byte sequences).
            b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                let mut ident_bytes = Vec::new();
                while i < len {
                    if bytes[i] == quote {
                        if i + 1 < len && bytes[i + 1] == quote {
                            ident_bytes.push(quote);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    ident_bytes.push(bytes[i]);
                    i += 1;
                }
                let ident = String::from_utf8_lossy(&ident_bytes);
                if !skip_next_ident {
                    if let Some(hit) = removed_or_renamed
                        .iter()
                        .find(|c| c.eq_ignore_ascii_case(&ident))
                    {
                        return Some(hit.clone());
                    }
                }
                skip_next_ident = false;
                prev_keyword.clear();
            }
            // Bracket-quoted identifier `[...]`.
            b'[' => {
                i += 1;
                let start = i;
                while i < len && bytes[i] != b']' {
                    i += 1;
                }
                let ident = &sql[start..i];
                if i < len {
                    i += 1;
                }
                if !skip_next_ident {
                    if let Some(hit) = removed_or_renamed
                        .iter()
                        .find(|c| c.eq_ignore_ascii_case(ident))
                    {
                        return Some(hit.clone());
                    }
                }
                skip_next_ident = false;
                prev_keyword.clear();
            }
            // Unquoted identifier or SQL keyword.
            b if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 => {
                let start = i;
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric()
                        || bytes[i] == b'_'
                        || bytes[i] == b'$'
                        || bytes[i] >= 0x80)
                {
                    i += 1;
                }
                let token = &sql[start..i];
                let upper = token.to_ascii_uppercase();
                if skip_next_ident {
                    // Handle `CREATE TRIGGER IF NOT EXISTS <name>` cleanly.
                    if upper == "IF" || upper == "NOT" || upper == "EXISTS" {
                        prev_keyword = upper;
                        continue;
                    }
                    skip_next_ident = false;
                    prev_keyword.clear();
                    continue;
                }
                if upper == "TRIGGER" || upper == "ON" {
                    skip_next_ident = true;
                    prev_keyword = upper;
                    continue;
                }
                if let Some(hit) = removed_or_renamed
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case(token))
                {
                    return Some(hit.clone());
                }
                prev_keyword = upper;
            }
            _ => {
                i += 1;
                prev_keyword.clear();
            }
        }
    }
    let _ = prev_keyword;
    None
}

/// Execute a compiled [`TablePlan`] inside an active transaction on `conn`.
///
/// When `plan` is [`TablePlan::RebuildTable`], the caller **must** invoke this
/// inside [`crate::engine::SqliteEngine::begin_rebuild`].
pub(crate) async fn execute_table_plan(
    conn: &mut SqliteConnection,
    plan: &TablePlan,
    all_definitions: &[SchemaDefinition],
) -> Result<(), BackendError> {
    match plan {
        TablePlan::NoOp => Ok(()),
        TablePlan::DropTable(name) => {
            let sql = format!("DROP TABLE IF EXISTS {};", quote_ident(name.as_str()));
            exec_ddl(conn, &sql, format!("drop schema '{name}'")).await
        }
        TablePlan::CreateTable(spec) => {
            ensure_no_table_name_collision(conn, &spec.name).await?;
            let existing = list_existing_tables(conn).await?;
            let create_sql = spec.create_table_sql(spec.name.as_str(), &existing)?;
            exec_ddl(conn, &create_sql, format!("create schema '{}'", spec.name)).await?;
            for idx_sql in spec.index_sqls() {
                exec_ddl(conn, &idx_sql, format!("create index on '{}'", spec.name)).await?;
            }
            Ok(())
        }
        TablePlan::InPlace(stmts) => {
            for stmt in stmts {
                exec_ddl(conn, stmt, stmt.as_str()).await?;
            }
            Ok(())
        }
        TablePlan::RebuildTable {
            target,
            projections,
        } => rebuild_table(conn, target, projections, all_definitions).await,
    }
}

/// Execute SQLite's canonical 12-step shadow-table rebuild inside an active
/// `begin_rebuild` transaction.
async fn rebuild_table(
    conn: &mut SqliteConnection,
    target: &TableSpec,
    projections: &[ColumnProjection],
    all_definitions: &[SchemaDefinition],
) -> Result<(), BackendError> {
    let table = target.name.as_str();
    let table_q = quote_ident(table);
    let shadow = format!("__forge_rebuild_{table}");
    let shadow_q = quote_ident(&shadow);

    let mut existing_tables = list_existing_tables(conn).await?;
    existing_tables.remove(&shadow);

    let (source_has_tenant, source_cols) = introspect_table_columns(conn, table).await?;
    let removed_or_renamed: Vec<String> = source_cols
        .iter()
        .map(|c| &c.name)
        .filter(|old| {
            !target
                .columns
                .iter()
                .any(|new_col| new_col.name.as_str().eq_ignore_ascii_case(old))
        })
        .cloned()
        .collect();

    // Step 1a: Capture existing user triggers on `"T"` and refuse atomically if any
    // trigger references a renamed or dropped column (preventing silent dead triggers).
    let triggers: Vec<(String, String)> = sqlx::query(
        "SELECT name, sql FROM sqlite_schema \
         WHERE type = 'trigger' AND tbl_name = ?1 AND sql IS NOT NULL \
         ORDER BY name;",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, format!("capture triggers on '{table}'")))?
    .into_iter()
    .map(|row| {
        (
            row.try_get("name").unwrap_or_default(),
            row.try_get("sql").unwrap_or_default(),
        )
    })
    .collect();

    for (trig_name, trig_sql) in &triggers {
        if let Some(col) = trigger_references_any_column(trig_sql, &removed_or_renamed) {
            return Err(BackendError::MigrationFailed {
                step: format!("preserve trigger '{trig_name}' during rebuild of '{table}'"),
                reason: format!(
                    "custom trigger '{trig_name}' references renamed or dropped column '{col}'; \
                     drop or update the trigger before retrying the migration"
                ),
            });
        }
    }

    // Step 1b: Capture non-SchemaForge custom indexes (e.g. partial unique indexes)
    // so they survive rebuilds and fail cleanly if incompatible with renamed/dropped columns.
    let mut managed_index_names: BTreeSet<String> = BTreeSet::new();
    managed_index_names.insert(format!("idx_{table}__tenant"));
    for col in source_cols
        .iter()
        .map(|c| c.name.as_str())
        .chain(target.columns.iter().map(|c| c.name.as_str()))
    {
        managed_index_names.insert(format!("idx_{table}_{col}"));
        managed_index_names.insert(format!("uq_{table}_{col}"));
    }
    let all_indexes: Vec<(String, String)> = sqlx::query(
        "SELECT name, sql FROM sqlite_schema \
         WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL \
         ORDER BY name;",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, format!("capture custom indexes on '{table}'")))?
    .into_iter()
    .map(|row| {
        (
            row.try_get("name").unwrap_or_default(),
            row.try_get("sql").unwrap_or_default(),
        )
    })
    .collect();

    let mut custom_indexes = Vec::new();
    let legacy_tenant_idx = format!("idx_{table}_tenant");
    for (idx_name, idx_sql) in all_indexes {
        if managed_index_names.contains(&idx_name) {
            continue;
        }
        // Skip legacy single-underscore `idx_{table}_tenant` only when it indexes `_tenant`.
        if idx_name == legacy_tenant_idx {
            let cols = index_columns(conn, &idx_name).await?;
            if cols.as_slice() == ["_tenant"] {
                continue;
            }
        }
        custom_indexes.push((idx_name, idx_sql));
    }

    exec_ddl(
        conn,
        &format!("DROP TABLE IF EXISTS {shadow_q};"),
        format!("drop stale shadow table '{shadow}'"),
    )
    .await?;

    // Step 2: Create shadow table with full canonical STRICT DDL & constraints.
    let create_shadow = target.create_table_sql(&shadow, &existing_tables)?;
    exec_ddl(
        conn,
        &create_shadow,
        format!("create shadow table '{shadow}'"),
    )
    .await?;

    // Step 3: Copy & transform rows in one atomic INSERT ... SELECT pass.
    let mut target_cols = vec!["\"id\"".to_owned()];
    let mut select_exprs = vec!["\"id\"".to_owned()];
    if target.tenanted {
        target_cols.push("\"_tenant\"".to_owned());
        select_exprs.push(if source_has_tenant {
            "\"_tenant\"".to_owned()
        } else {
            "NULL".to_owned()
        });
    }
    for proj in projections {
        target_cols.push(quote_ident(&proj.target_column));
        select_exprs.push(proj.source_sql.clone());
    }
    let copy_sql = format!(
        "INSERT INTO {shadow_q} ({}) SELECT {} FROM {table_q};",
        target_cols.join(", "),
        select_exprs.join(", ")
    );
    exec_ddl(
        conn,
        &copy_sql,
        format!("copy & transform rows during rebuild of '{table}'"),
    )
    .await?;

    // Step 4 & 5: Drop old table first, then rename shadow table into place.
    exec_ddl(
        conn,
        &format!("DROP TABLE {table_q};"),
        format!("drop old table '{table}'"),
    )
    .await?;
    exec_ddl(
        conn,
        &format!("ALTER TABLE {shadow_q} RENAME TO {table_q};"),
        format!("rename shadow table '{shadow}' to '{table}'"),
    )
    .await?;

    // Step 6 & 7: Recreate managed indexes, custom user indexes, and captured user triggers.
    for idx_sql in target.index_sqls() {
        exec_ddl(
            conn,
            &idx_sql,
            format!("recreate index on rebuilt '{table}'"),
        )
        .await?;
    }
    for (idx_name, idx_sql) in custom_indexes {
        exec_ddl(
            conn,
            &idx_sql,
            format!("recreate custom index '{idx_name}' on rebuilt '{table}'"),
        )
        .await?;
    }
    for (trig_name, trig_sql) in triggers {
        exec_ddl(
            conn,
            &trig_sql,
            format!("recreate trigger '{trig_name}' on rebuilt '{table}'"),
        )
        .await?;
    }

    // Step 8: Verify foreign-key integrity on the rebuilt table and any referencing tables.
    check_table_foreign_keys(conn, table).await?;
    let mut referencing_tables: BTreeSet<String> = all_definitions
        .iter()
        .filter(|def| def.name.as_str() != table && existing_tables.contains(def.name.as_str()))
        .filter(|def| {
            def.fields.iter().any(|f| {
                !f.is_derived()
                    && matches!(
                        &f.field_type,
                        FieldType::Relation {
                            target,
                            cardinality: Cardinality::One,
                        } if target.as_str() == table
                    )
            })
        })
        .map(|def| def.name.to_string())
        .collect();

    for other in &existing_tables {
        if other == table
            || other.starts_with("_schema_")
            || other.starts_with("_forge_")
            || referencing_tables.contains(other)
        {
            continue;
        }
        if list_table_foreign_keys(conn, other)
            .await?
            .iter()
            .any(|fk| fk.target_table == table)
        {
            referencing_tables.insert(other.clone());
        }
    }
    for ref_table in referencing_tables {
        check_table_foreign_keys(conn, &ref_table).await?;
    }

    Ok(())
}

/// Run `PRAGMA foreign_key_check("table")` and fail closed if any orphan exists.
async fn check_table_foreign_keys(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<(), BackendError> {
    let violations = sqlx::query(&format!(
        "PRAGMA foreign_key_check({});",
        quote_ident(table)
    ))
    .fetch_all(&mut *conn)
    .await
    .map_err(|err| map_migration_error(err, format!("foreign_key_check on '{table}'")))?;

    if let Some(first) = violations.first() {
        let parent: String = first.try_get("parent").unwrap_or_default();
        let fkid: i64 = first.try_get("fkid").unwrap_or(-1);
        let col_hint = list_table_foreign_keys(conn, table)
            .await
            .ok()
            .and_then(|fks| {
                fks.iter()
                    .find(|fk| fk.id == fkid)
                    .or_else(|| fks.iter().find(|fk| fk.target_table == parent))
                    .map(|fk| fk.from_col.clone())
            })
            .unwrap_or_else(|| format!("fk#{fkid}"));
        return Err(BackendError::MigrationFailed {
            step: format!("ensure relation constraint {table}.{col_hint} -> {parent}"),
            reason: format!(
                "foreign key violation in '{table}.{col_hint}' referencing '{parent}'; \
                 repair orphaned relation values before retrying the migration"
            ),
        });
    }
    Ok(())
}

fn first_missing_target(
    definitions: &[SchemaDefinition],
    existing: &BTreeSet<String>,
) -> Option<(String, String, String)> {
    for def in definitions {
        for (col, target) in TableSpec::from_schema(def).desired_foreign_keys() {
            if !existing.contains(target.as_str()) {
                return Some((def.name.to_string(), col, target));
            }
        }
    }
    None
}

async fn table_needs_fk_repair(
    conn: &mut SqliteConnection,
    def: &SchemaDefinition,
    existing: &BTreeSet<String>,
) -> Result<bool, BackendError> {
    let table = def.name.as_str();
    if !existing.contains(table) {
        return Ok(false);
    }
    let live_fks = list_table_foreign_keys(conn, table).await?;
    // Repair any dangling FK referencing a dropped table even if `desired` is now empty.
    if live_fks
        .iter()
        .any(|fk| !existing.contains(fk.target_table.as_str()))
    {
        return Ok(true);
    }
    let desired = TableSpec::from_schema(def).desired_foreign_keys();
    if desired.is_empty() {
        return Ok(false);
    }
    let (_, cols) = introspect_table_columns(conn, table).await?;
    let physical_cols: BTreeSet<&str> = cols.iter().map(|c| c.name.as_str()).collect();
    Ok(desired.iter().any(|(col, target)| {
        existing.contains(target.as_str())
            && physical_cols.contains(col.as_str())
            && !has_matching_fk(&live_fks, col, target)
    }))
}

/// Determine whether any schema in `definitions` requires FK installation/repair
/// (or is missing a target when `finalizing == true`).
pub(crate) async fn needs_fk_reconciliation(
    conn: &mut SqliteConnection,
    definitions: &[SchemaDefinition],
    finalizing: bool,
) -> Result<bool, BackendError> {
    let existing = list_existing_tables(conn).await?;
    if finalizing && first_missing_target(definitions, &existing).is_some() {
        return Ok(true);
    }
    for def in definitions {
        if table_needs_fk_repair(conn, def, &existing).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reconcile to-one relation foreign keys across all `definitions` inside an active
/// `begin_rebuild` transaction.
pub(crate) async fn reconcile_relation_constraints_on(
    conn: &mut SqliteConnection,
    definitions: &[SchemaDefinition],
    finalizing: bool,
) -> Result<(), BackendError> {
    let existing = list_existing_tables(conn).await?;

    if finalizing {
        if let Some((schema, col, target)) = first_missing_target(definitions, &existing) {
            return Err(BackendError::MigrationFailed {
                step: format!("ensure relation constraint {schema}.{col} -> {target}"),
                reason: format!("relation target {target} for {schema}.{col} does not exist"),
            });
        }
    }

    for def in definitions {
        let table = def.name.as_str();
        if !existing.contains(table) {
            continue;
        }
        if table_needs_fk_repair(conn, def, &existing).await? {
            let hydrated = hydrate_live_table_spec(conn, &def.name, Some(def))
                .await?
                .unwrap_or_else(|| TableSpec::from_schema(def));
            let projections: Vec<ColumnProjection> = hydrated
                .columns
                .iter()
                .map(|c| ColumnProjection {
                    target_column: c.name.to_string(),
                    source_sql: quote_ident(c.name.as_str()),
                })
                .collect();
            rebuild_table(conn, &hydrated, &projections, definitions).await?;
        } else if finalizing
            && !TableSpec::from_schema(def)
                .desired_foreign_keys()
                .is_empty()
        {
            check_table_foreign_keys(conn, table).await?;
        }
    }

    Ok(())
}

fn has_matching_fk(live: &[LiveForeignKey], col: &str, target: &str) -> bool {
    live.iter().any(|fk| {
        fk.from_col == col
            && fk.target_table == target
            && fk.to_col == "id"
            && (fk.on_delete.eq_ignore_ascii_case("RESTRICT")
                || fk.on_delete.eq_ignore_ascii_case("NO ACTION"))
    })
}
