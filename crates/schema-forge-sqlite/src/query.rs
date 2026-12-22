//! Pure SQLite query compiler translating `schema-forge-core` query IR
//! (`Filter`, `Query`, `AggregateQuery`) into parameterized SQLite SQL.
//!
//! Design choices tailored to SQLite semantics:
//! - Numbered `?1, ?2, ...` placeholders paired with `Vec<SqlValue>`.
//! - `Ne(col, non_null)` → `col IS NOT ?N` (SQLite's `IS DISTINCT FROM`, so
//!   `NULL` rows match `!= val`, matching PostgreSQL parity).
//! - `Contains`:
//!   - Text / RichText / Enum / dotted paths → `instr(col, ?N) > 0`
//!     (100% case-sensitive, literal, NULL-safe; avoids SQLite's ASCII
//!     case-insensitive `LIKE` and wildcard escaping traps).
//!   - `Array` / `Relation(Many)` →
//!     `EXISTS (SELECT 1 FROM json_each(col) WHERE value = ?N)`.
//! - `StartsWith` → exact UTF-8 / Unicode prefix range `(col >= ?1 AND col < ?2)`
//!   via [`next_prefix`] (case-sensitive, literal, and eligible for B-Tree index
//!   range scans). Empty strings and all-`U+10FFFF` strings fall back cleanly to
//!   `col >= ?1`.
//! - Dotted `FieldPath` (`a.b.c`) → `json_extract("a", '$."b"."c"')`.
//! - `ORDER BY`: omits `NULLS LAST`/`NULLS FIRST` on `id` and `NOT NULL`
//!   columns (preserving direct B-Tree index ordering), and emits `ASC NULLS LAST`
//!   / `DESC NULLS FIRST` on nullable columns for PostgreSQL parity.
//! - `OFFSET` without `LIMIT` emits `LIMIT -1 OFFSET N` (required by SQLite).

use schema_forge_backend::error::BackendError;
use schema_forge_core::query::{AggregateOp, AggregateQuery, FieldPath, Filter, Query, SortOrder};
use schema_forge_core::types::{Cardinality, DynamicValue, FieldType, SchemaDefinition};

use crate::ddl::quote_ident;
use crate::value::{dynamic_to_filter_sql_value, SqlValue};

/// Compiled SQLite SQL statement paired with ordered positional bind values.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledQuery {
    pub sql: String,
    pub params: Vec<SqlValue>,
}

/// Compute the smallest UTF-8 string strictly greater than every string having
/// `prefix` as a prefix, or `None` when no upper bound exists (empty prefix or
/// a prefix consisting exclusively of `char::MAX` / `U+10FFFF`).
///
/// Because SQLite's default `BINARY` collation compares UTF-8 strings by raw
/// unsigned byte order, and UTF-8 preserves Unicode scalar value order, the
/// half-open interval `[prefix, next_prefix(prefix))` matches **exactly** the
/// set of UTF-8 strings starting with `prefix` — case-sensitively, without
/// escaping, and using any B-Tree index on the column.
pub fn next_prefix(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        if let Some(bumped) = next_unicode_scalar(last) {
            chars.push(bumped);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn next_unicode_scalar(c: char) -> Option<char> {
    let code = c as u32;
    if code == 0xD7FF {
        // Skip the UTF-16 surrogate gap (0xD800..=0xDFFF).
        char::from_u32(0xE000)
    } else if code < char::MAX as u32 {
        char::from_u32(code + 1)
    } else {
        None
    }
}

/// Compile a [`Query`] into a parameterized SQLite `SELECT` statement.
pub fn query_to_sql(
    query: &Query,
    table: &str,
    schema: Option<&SchemaDefinition>,
) -> Result<CompiledQuery, BackendError> {
    let mut params = Vec::new();
    let select_clause = match &query.projection {
        None => "*".to_string(),
        Some(fields) => {
            let mut cols = vec![quote_ident("id")];
            for f in fields {
                if f != "id" {
                    cols.push(quote_ident(f));
                }
            }
            cols.join(", ")
        }
    };
    let mut sql = format!("SELECT {select_clause} FROM {}", quote_ident(table));
    append_where(&mut sql, query.filter.as_ref(), table, schema, &mut params)?;

    let sort = query.deterministic_sort();
    if !sort.is_empty() {
        sql.push_str(" ORDER BY ");
        let clauses: Vec<String> = sort
            .iter()
            .map(|(path, order)| {
                let expr = field_path_to_sql(path);
                let non_null = is_non_null_column(path, schema);
                match (order, non_null) {
                    (SortOrder::Ascending, true) => format!("{expr} ASC"),
                    (SortOrder::Descending, true) => format!("{expr} DESC"),
                    (SortOrder::Ascending, false) => format!("{expr} ASC NULLS LAST"),
                    (SortOrder::Descending, false) => format!("{expr} DESC NULLS FIRST"),
                }
            })
            .collect();
        sql.push_str(&clauses.join(", "));
    }

    match (query.limit, query.offset) {
        (Some(limit), Some(offset)) => sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}")),
        (Some(limit), None) => sql.push_str(&format!(" LIMIT {limit}")),
        (None, Some(offset)) => sql.push_str(&format!(" LIMIT -1 OFFSET {offset}")),
        (None, None) => {}
    }

    sql.push(';');
    Ok(CompiledQuery { sql, params })
}

/// Compile a [`Query`] into a parameterized SQLite `SELECT COUNT(*)` statement.
///
/// Ignores `limit`, `offset`, `sort`, and `projection`.
pub fn count_to_sql(
    query: &Query,
    table: &str,
    schema: Option<&SchemaDefinition>,
) -> Result<CompiledQuery, BackendError> {
    let mut params = Vec::new();
    let mut sql = format!("SELECT COUNT(*) AS \"count\" FROM {}", quote_ident(table));
    append_where(&mut sql, query.filter.as_ref(), table, schema, &mut params)?;
    sql.push(';');
    Ok(CompiledQuery { sql, params })
}

/// Compile an [`AggregateQuery`] into a parameterized SQLite `SELECT` statement.
///
/// Uses index-based aliases (`agg_0`, `agg_1`, ...) matching PostgreSQL.
pub fn aggregate_to_sql(
    query: &AggregateQuery,
    table: &str,
    schema: Option<&SchemaDefinition>,
) -> Result<CompiledQuery, BackendError> {
    let mut params = Vec::new();

    let projections: Vec<String> = query
        .ops
        .iter()
        .enumerate()
        .map(|(i, op)| match op {
            AggregateOp::Count => format!("COUNT(*) AS \"agg_{i}\""),
            AggregateOp::Sum { field } => {
                let col = field_path_to_sql(field);
                format!("CASE WHEN COUNT({col}) = 0 THEN NULL ELSE TOTAL({col}) END AS \"agg_{i}\"")
            }
            AggregateOp::Avg { field } => {
                format!(
                    "COALESCE(AVG({}), 0) AS \"agg_{i}\"",
                    field_path_to_sql(field)
                )
            }
            _ => format!("COUNT(*) AS \"agg_{i}\""),
        })
        .collect();

    let mut sql = format!(
        "SELECT {} FROM {}",
        projections.join(", "),
        quote_ident(table)
    );
    append_where(&mut sql, query.filter.as_ref(), table, schema, &mut params)?;
    sql.push(';');
    Ok(CompiledQuery { sql, params })
}

fn append_where(
    sql: &mut String,
    filter: Option<&Filter>,
    table: &str,
    schema: Option<&SchemaDefinition>,
    params: &mut Vec<SqlValue>,
) -> Result<(), BackendError> {
    if let Some(filter) = filter {
        let where_clause = filter_to_sql(filter, table, schema, params)?;
        sql.push_str(" WHERE ");
        sql.push_str(&where_clause);
    }
    Ok(())
}

/// Compile a [`Filter`] into a SQLite `WHERE` predicate fragment (no leading `WHERE`).
///
/// Appends bound parameters into `params` and emits `?1`, `?2`, ... placeholders.
pub fn filter_to_sql(
    filter: &Filter,
    table: &str,
    schema: Option<&SchemaDefinition>,
    params: &mut Vec<SqlValue>,
) -> Result<String, BackendError> {
    match filter {
        Filter::Eq {
            path,
            value: DynamicValue::Null,
        } => Ok(format!("{} IS NULL", field_path_to_sql(path))),
        Filter::Ne {
            path,
            value: DynamicValue::Null,
        } => Ok(format!("{} IS NOT NULL", field_path_to_sql(path))),
        Filter::Eq { path, value } => binary_cmp(path, value, "=", schema, params),
        Filter::Ne { path, value } => binary_cmp(path, value, "IS NOT", schema, params),
        Filter::Gt { path, value } => binary_cmp(path, value, ">", schema, params),
        Filter::Gte { path, value } => binary_cmp(path, value, ">=", schema, params),
        Filter::Lt { path, value } => binary_cmp(path, value, "<", schema, params),
        Filter::Lte { path, value } => binary_cmp(path, value, "<=", schema, params),
        Filter::Contains { path, value } => {
            let ft = resolve_field_type(path, schema);
            let idx = push_param(params, SqlValue::Text(value.clone()));
            if is_json_array_field(ft) {
                let qualified = field_path_to_qualified_sql(table, path);
                Ok(format!(
                    "EXISTS (SELECT 1 FROM json_each({qualified}) AS \"__sf_je\" WHERE \"__sf_je\".\"value\" = ?{idx})"
                ))
            } else {
                Ok(format!("instr({}, ?{idx}) > 0", field_path_to_sql(path)))
            }
        }
        Filter::StartsWith { path, value } => {
            let col = field_path_to_sql(path);
            let lower_idx = push_param(params, SqlValue::Text(value.clone()));
            if let Some(upper) = next_prefix(value) {
                let upper_idx = push_param(params, SqlValue::Text(upper));
                Ok(format!("({col} >= ?{lower_idx} AND {col} < ?{upper_idx})"))
            } else {
                Ok(format!("{col} >= ?{lower_idx}"))
            }
        }
        Filter::In { path, values } => {
            if values.is_empty() {
                return Ok("FALSE".to_string());
            }
            let ft = resolve_field_type(path, schema);
            let dotted = !path.is_simple();
            let mut placeholders = Vec::with_capacity(values.len());
            for v in values {
                let idx = push_param(params, dynamic_to_filter_sql_value(v, dotted, ft)?);
                placeholders.push(format!("?{idx}"));
            }
            Ok(format!(
                "{} IN ({})",
                field_path_to_sql(path),
                placeholders.join(", ")
            ))
        }
        Filter::And { filters } => join_filters(filters, " AND ", "TRUE", table, schema, params),
        Filter::Or { filters } => join_filters(filters, " OR ", "FALSE", table, schema, params),
        Filter::Not { filter } => Ok(format!(
            "NOT ({})",
            filter_to_sql(filter, table, schema, params)?
        )),
        _ => Ok("TRUE".to_string()),
    }
}

fn binary_cmp(
    path: &FieldPath,
    value: &DynamicValue,
    op: &str,
    schema: Option<&SchemaDefinition>,
    params: &mut Vec<SqlValue>,
) -> Result<String, BackendError> {
    let ft = resolve_field_type(path, schema);
    let idx = push_param(
        params,
        dynamic_to_filter_sql_value(value, !path.is_simple(), ft)?,
    );
    Ok(format!("{} {op} ?{idx}", field_path_to_sql(path)))
}

fn join_filters(
    filters: &[Filter],
    sep: &str,
    empty: &str,
    table: &str,
    schema: Option<&SchemaDefinition>,
    params: &mut Vec<SqlValue>,
) -> Result<String, BackendError> {
    if filters.is_empty() {
        return Ok(empty.to_string());
    }
    let parts = filters
        .iter()
        .map(|f| filter_to_sql(f, table, schema, params))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("({})", parts.join(sep)))
}

fn push_param(params: &mut Vec<SqlValue>, value: SqlValue) -> usize {
    params.push(value);
    params.len()
}

fn is_non_null_column(path: &FieldPath, schema: Option<&SchemaDefinition>) -> bool {
    if !path.is_simple() {
        return false;
    }
    if path.root() == "id" {
        return true;
    }
    schema
        .and_then(|s| s.field(path.root()))
        .is_some_and(|f| f.is_required())
}

fn is_json_array_field(field_type: Option<&FieldType>) -> bool {
    matches!(
        field_type,
        Some(
            FieldType::Array(_)
                | FieldType::Relation {
                    cardinality: Cardinality::Many,
                    ..
                }
        )
    )
}

fn resolve_field_type<'a>(
    path: &FieldPath,
    schema: Option<&'a SchemaDefinition>,
) -> Option<&'a FieldType> {
    let schema = schema?;
    let segments = path.segments();
    let mut current = &schema.field(&segments[0])?.field_type;
    for segment in &segments[1..] {
        current = match current {
            FieldType::Composite(fields) => {
                &fields
                    .iter()
                    .find(|f| f.name.as_str() == segment.as_str())?
                    .field_type
            }
            FieldType::Map { value, .. } => value.as_ref(),
            _ => return None,
        };
    }
    Some(current)
}

/// Convert a [`FieldPath`] into a SQLite column or `json_extract(...)` expression.
fn field_path_to_sql(path: &FieldPath) -> String {
    format_field_path(None, path)
}

/// Convert a [`FieldPath`] into a table-qualified SQLite expression so
/// subqueries (such as `json_each(...)`) never shadow outer columns named
/// `value`, `type`, `key`, etc.
fn field_path_to_qualified_sql(table: &str, path: &FieldPath) -> String {
    format_field_path(Some(table), path)
}

fn format_field_path(table: Option<&str>, path: &FieldPath) -> String {
    let segments = path.segments();
    let root = match table {
        Some(t) => format!("{}.{}", quote_ident(t), quote_ident(&segments[0])),
        None => quote_ident(&segments[0]),
    };
    if segments.len() == 1 {
        root
    } else {
        let mut json_path = String::from("$");
        for seg in &segments[1..] {
            json_path.push_str(".\"");
            for ch in seg.chars() {
                match ch {
                    '\\' => json_path.push_str("\\\\"),
                    '"' => json_path.push_str("\\\""),
                    other => json_path.push(other),
                }
            }
            json_path.push('"');
        }
        let sql_path = json_path.replace('\'', "''");
        format!("json_extract({root}, '{sql_path}')")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_core::types::{
        FieldDefinition, FieldModifier, FieldName, IntegerConstraints, SchemaId, SchemaName,
        TextConstraints,
    };

    fn test_schema() -> SchemaDefinition {
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Contact").unwrap(),
            vec![
                FieldDefinition::with_modifiers(
                    FieldName::new("name").unwrap(),
                    FieldType::Text(TextConstraints::unconstrained()),
                    vec![FieldModifier::Required],
                ),
                FieldDefinition::new(
                    FieldName::new("email").unwrap(),
                    FieldType::Text(TextConstraints::unconstrained()),
                ),
                FieldDefinition::new(
                    FieldName::new("age").unwrap(),
                    FieldType::Integer(IntegerConstraints::unconstrained()),
                ),
                FieldDefinition::new(FieldName::new("active").unwrap(), FieldType::Boolean),
                FieldDefinition::new(
                    FieldName::new("tags").unwrap(),
                    FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
                ),
                FieldDefinition::new(
                    FieldName::new("address").unwrap(),
                    FieldType::Composite(vec![FieldDefinition::new(
                        FieldName::new("city").unwrap(),
                        FieldType::Text(TextConstraints::unconstrained()),
                    )]),
                ),
            ],
            vec![],
        )
        .unwrap()
    }

    #[test]
    fn null_filters_do_not_consume_bind_positions_and_ne_uses_is_not() {
        let filter = Filter::and(vec![
            Filter::eq(FieldPath::single("email"), DynamicValue::Null),
            Filter::ne(FieldPath::single("status"), DynamicValue::Null),
            Filter::ne(FieldPath::single("name"), DynamicValue::Text("x".into())),
        ]);
        let mut params = Vec::new();
        let sql = filter_to_sql(&filter, "Contact", None, &mut params).unwrap();
        assert_eq!(
            sql,
            "(\"email\" IS NULL AND \"status\" IS NOT NULL AND \"name\" IS NOT ?1)"
        );
        assert_eq!(params, vec![SqlValue::Text("x".into())]);
    }

    #[test]
    fn next_prefix_handles_ascii_unicode_surrogate_gap_and_max_scalar() {
        assert_eq!(next_prefix(""), None);
        assert_eq!(next_prefix("A"), Some("B".into()));
        assert_eq!(next_prefix("A%_\\"), Some("A%_]".into()));
        assert_eq!(next_prefix("O'"), Some("O(".into()));
        assert_eq!(next_prefix("a\u{D7FF}"), Some("a\u{E000}".into()));
        assert_eq!(next_prefix("a\u{10FFFF}"), Some("b".into()));
        assert_eq!(next_prefix("\u{10FFFF}"), None);
        assert_eq!(next_prefix("\u{10FFFF}\u{10FFFF}"), None);
    }

    #[test]
    fn starts_with_emits_range_for_normal_prefix_and_lower_bound_for_edge_cases() {
        let q = Query::new(SchemaId::new())
            .with_filter(Filter::starts_with(FieldPath::single("name"), "Ada"));
        let compiled = query_to_sql(&q, "Contact", None).unwrap();
        assert_eq!(
            compiled.sql,
            "SELECT * FROM \"Contact\" WHERE (\"name\" >= ?1 AND \"name\" < ?2);"
        );
        assert_eq!(
            compiled.params,
            vec![SqlValue::Text("Ada".into()), SqlValue::Text("Adb".into())]
        );

        let empty = Query::new(SchemaId::new())
            .with_filter(Filter::starts_with(FieldPath::single("name"), ""));
        let compiled_empty = query_to_sql(&empty, "Contact", None).unwrap();
        assert_eq!(
            compiled_empty.sql,
            "SELECT * FROM \"Contact\" WHERE \"name\" >= ?1;"
        );
        assert_eq!(compiled_empty.params, vec![SqlValue::Text(String::new())]);

        let carry = Query::new(SchemaId::new()).with_filter(Filter::starts_with(
            FieldPath::single("name"),
            "a\u{10FFFF}",
        ));
        let compiled_carry = query_to_sql(&carry, "Contact", None).unwrap();
        assert_eq!(
            compiled_carry.sql,
            "SELECT * FROM \"Contact\" WHERE (\"name\" >= ?1 AND \"name\" < ?2);"
        );
        assert_eq!(
            compiled_carry.params,
            vec![
                SqlValue::Text("a\u{10FFFF}".into()),
                SqlValue::Text("b".into())
            ]
        );

        let max_scalar = Query::new(SchemaId::new())
            .with_filter(Filter::starts_with(FieldPath::single("name"), "\u{10FFFF}"));
        let compiled_max = query_to_sql(&max_scalar, "Contact", None).unwrap();
        assert_eq!(
            compiled_max.sql,
            "SELECT * FROM \"Contact\" WHERE \"name\" >= ?1;"
        );
        assert_eq!(
            compiled_max.params,
            vec![SqlValue::Text("\u{10FFFF}".into())]
        );
    }

    #[test]
    fn contains_uses_instr_for_text_and_json_each_for_arrays() {
        let schema = test_schema();
        let text_q = Query::new(schema.id.clone())
            .with_filter(Filter::contains(FieldPath::single("email"), "%_\\"));
        let compiled_text = query_to_sql(&text_q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled_text.sql,
            "SELECT * FROM \"Contact\" WHERE instr(\"email\", ?1) > 0;"
        );
        assert_eq!(compiled_text.params, vec![SqlValue::Text("%_\\".into())]);

        let arr_q = Query::new(schema.id.clone())
            .with_filter(Filter::contains(FieldPath::single("tags"), "vip"));
        let compiled_arr = query_to_sql(&arr_q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled_arr.sql,
            "SELECT * FROM \"Contact\" WHERE EXISTS (SELECT 1 FROM json_each(\"Contact\".\"tags\") AS \"__sf_je\" WHERE \"__sf_je\".\"value\" = ?1);"
        );
        assert_eq!(compiled_arr.params, vec![SqlValue::Text("vip".into())]);
    }

    #[test]
    fn dotted_path_uses_json_extract_with_escaped_member_names() {
        let path =
            FieldPath::from_segments(vec!["meta".into(), "a\"b".into(), "c'd".into()]).unwrap();
        assert_eq!(
            field_path_to_sql(&path),
            "json_extract(\"meta\", '$.\"a\\\"b\".\"c''d\"')"
        );

        let schema = test_schema();
        let q = Query::new(schema.id.clone()).with_filter(Filter::eq(
            FieldPath::parse("address.city").unwrap(),
            DynamicValue::Text("Denver".into()),
        ));
        let compiled = query_to_sql(&q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled.sql,
            "SELECT * FROM \"Contact\" WHERE json_extract(\"address\", '$.\"city\"') = ?1;"
        );
    }

    #[test]
    fn order_by_omits_nulls_clause_for_id_and_required_columns_and_adds_for_nullable() {
        let schema = test_schema();
        let q = Query::new(schema.id.clone())
            .with_sort(FieldPath::single("name"), SortOrder::Ascending)
            .with_sort(FieldPath::single("email"), SortOrder::Ascending)
            .with_sort(FieldPath::single("age"), SortOrder::Descending);
        let compiled = query_to_sql(&q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled.sql,
            "SELECT * FROM \"Contact\" ORDER BY \"name\" ASC, \"email\" ASC NULLS LAST, \"age\" DESC NULLS FIRST, \"id\" ASC;"
        );
    }

    #[test]
    fn offset_without_limit_emits_limit_minus_one() {
        let q = Query::new(SchemaId::new()).with_offset(15);
        let compiled = query_to_sql(&q, "Contact", None).unwrap();
        assert_eq!(
            compiled.sql,
            "SELECT * FROM \"Contact\" ORDER BY \"id\" ASC LIMIT -1 OFFSET 15;"
        );
    }

    #[test]
    fn in_and_logical_empty_edge_cases() {
        let empty_in = Query::new(SchemaId::new())
            .with_filter(Filter::in_set(FieldPath::single("status"), vec![]));
        assert_eq!(
            query_to_sql(&empty_in, "Contact", None).unwrap().sql,
            "SELECT * FROM \"Contact\" WHERE FALSE;"
        );

        let empty_and = Query::new(SchemaId::new()).with_filter(Filter::and(vec![]));
        assert_eq!(
            query_to_sql(&empty_and, "Contact", None).unwrap().sql,
            "SELECT * FROM \"Contact\" WHERE TRUE;"
        );

        let empty_or = Query::new(SchemaId::new()).with_filter(Filter::or(vec![]));
        assert_eq!(
            query_to_sql(&empty_or, "Contact", None).unwrap().sql,
            "SELECT * FROM \"Contact\" WHERE FALSE;"
        );
    }

    #[test]
    fn aggregates_and_projection_and_count() {
        let schema = test_schema();
        let q = Query::new(schema.id.clone())
            .with_projection(vec!["id".into(), "name".into(), "email".into()])
            .with_filter(Filter::eq(
                FieldPath::single("active"),
                DynamicValue::Boolean(true),
            ))
            .with_limit(5)
            .with_offset(10);
        let compiled = query_to_sql(&q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled.sql,
            "SELECT \"id\", \"name\", \"email\" FROM \"Contact\" WHERE \"active\" = ?1 ORDER BY \"id\" ASC LIMIT 5 OFFSET 10;"
        );
        assert_eq!(compiled.params, vec![SqlValue::Integer(1)]);

        let count = count_to_sql(&q, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            count.sql,
            "SELECT COUNT(*) AS \"count\" FROM \"Contact\" WHERE \"active\" = ?1;"
        );

        let agg = AggregateQuery::new(schema.id.clone())
            .with_op(AggregateOp::Count)
            .with_op(AggregateOp::Sum {
                field: FieldPath::single("age"),
            })
            .with_op(AggregateOp::Avg {
                field: FieldPath::single("age"),
            });
        let compiled_agg = aggregate_to_sql(&agg, "Contact", Some(&schema)).unwrap();
        assert_eq!(
            compiled_agg.sql,
            "SELECT COUNT(*) AS \"agg_0\", CASE WHEN COUNT(\"age\") = 0 THEN NULL ELSE TOTAL(\"age\") END AS \"agg_1\", COALESCE(AVG(\"age\"), 0) AS \"agg_2\" FROM \"Contact\";"
        );
    }

    #[tokio::test]
    async fn live_sqlite_array_named_value_dotted_duration_bytes_and_sum_overflow() {
        use crate::value::{bind_dynamic_value, bind_sql_values};
        use chrono::TimeDelta;
        use schema_forge_core::types::BytesConstraints;
        use sqlx::sqlite::{SqliteArguments, SqlitePoolOptions};
        use sqlx::{Arguments, Row};
        use std::collections::BTreeMap;

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("EdgeCases").unwrap(),
            vec![
                FieldDefinition::new(
                    FieldName::new("value").unwrap(),
                    FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
                ),
                FieldDefinition::new(
                    FieldName::new("meta").unwrap(),
                    FieldType::Composite(vec![
                        FieldDefinition::new(FieldName::new("ttl").unwrap(), FieldType::Duration),
                        FieldDefinition::new(
                            FieldName::new("bin").unwrap(),
                            FieldType::Bytes(BytesConstraints::with_max_size(16)),
                        ),
                    ]),
                ),
                FieldDefinition::new(
                    FieldName::new("big").unwrap(),
                    FieldType::Integer(IntegerConstraints::unconstrained()),
                ),
            ],
            vec![],
        )
        .unwrap();

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            r#"CREATE TABLE "EdgeCases" (
                "id" TEXT PRIMARY KEY NOT NULL,
                "value" TEXT,
                "meta" TEXT,
                "big" INTEGER
            ) STRICT"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let ttl_1 = TimeDelta::minutes(5) + TimeDelta::seconds(30);
        let ttl_2 = TimeDelta::hours(2);
        let bin_1 = vec![0_u8, 1, 255];
        let bin_2 = vec![9_u8, 8, 7];

        for (id, arr, ttl, bin, big) in [
            ("e_1", r#"["alpha","beta"]"#, ttl_1, bin_1.clone(), i64::MAX),
            ("e_2", r#"["gamma"]"#, ttl_2, bin_2.clone(), 1_i64),
        ] {
            let meta = DynamicValue::Composite(BTreeMap::from([
                ("ttl".into(), DynamicValue::Duration(ttl)),
                ("bin".into(), DynamicValue::Bytes(bin)),
            ]));
            let mut args = SqliteArguments::default();
            args.add(id.to_string()).unwrap();
            args.add(arr.to_string()).unwrap();
            bind_dynamic_value(
                &mut args,
                &meta,
                schema.field("meta").map(|f| &f.field_type),
            )
            .unwrap();
            args.add(big).unwrap();
            sqlx::query_with(r#"INSERT INTO "EdgeCases" VALUES (?1, ?2, ?3, ?4)"#, args)
                .execute(&pool)
                .await
                .unwrap();
        }

        // 1. Array field literally named `value` must not shadow `json_each.value`.
        let arr_q = Query::new(schema.id.clone())
            .with_filter(Filter::contains(FieldPath::single("value"), "beta"));
        let compiled_arr = query_to_sql(&arr_q, "EdgeCases", Some(&schema)).unwrap();
        let ids: Vec<(String,)> = sqlx::query_as_with(
            &compiled_arr.sql.replace("SELECT *", "SELECT \"id\""),
            bind_sql_values(&compiled_arr.params).unwrap(),
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(ids, vec![("e_1".to_string(),)]);

        // 2. Dotted Duration & Bytes equality and `In` bind JSON string forms.
        for (filter, expected) in [
            (
                Filter::eq(
                    FieldPath::parse("meta.ttl").unwrap(),
                    DynamicValue::Duration(ttl_1),
                ),
                vec!["e_1"],
            ),
            (
                Filter::eq(
                    FieldPath::parse("meta.bin").unwrap(),
                    DynamicValue::Bytes(bin_2.clone()),
                ),
                vec!["e_2"],
            ),
            (
                Filter::in_set(
                    FieldPath::parse("meta.ttl").unwrap(),
                    vec![
                        DynamicValue::Duration(ttl_1),
                        DynamicValue::Duration(TimeDelta::seconds(99)),
                    ],
                ),
                vec!["e_1"],
            ),
            (
                Filter::in_set(
                    FieldPath::parse("meta.bin").unwrap(),
                    vec![DynamicValue::Bytes(bin_1), DynamicValue::Bytes(bin_2)],
                ),
                vec!["e_1", "e_2"],
            ),
        ] {
            let q = Query::new(schema.id.clone())
                .with_filter(filter)
                .with_sort(FieldPath::single("id"), SortOrder::Ascending);
            let compiled = query_to_sql(&q, "EdgeCases", Some(&schema)).unwrap();
            let rows: Vec<(String,)> = sqlx::query_as_with(
                &compiled.sql.replace("SELECT *", "SELECT \"id\""),
                bind_sql_values(&compiled.params).unwrap(),
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            let actual: Vec<&str> = rows.iter().map(|(id,)| id.as_str()).collect();
            assert_eq!(actual, expected);
        }

        // 3. Aggregate SUM over [i64::MAX, 1] uses TOTAL() and never overflows signed i64.
        let agg = AggregateQuery::new(schema.id.clone())
            .with_op(AggregateOp::Count)
            .with_op(AggregateOp::Sum {
                field: FieldPath::single("big"),
            });
        let compiled_agg = aggregate_to_sql(&agg, "EdgeCases", Some(&schema)).unwrap();
        let row = sqlx::query_with(
            &compiled_agg.sql,
            bind_sql_values(&compiled_agg.params).unwrap(),
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.try_get::<i64, _>("agg_0").unwrap(), 2);
        assert_eq!(
            row.try_get::<f64, _>("agg_1").unwrap(),
            (i64::MAX as f64) + 1.0
        );

        // Empty filter returns SQL NULL for SUM (coerced to 0.0 by backend::aggregate).
        let empty_agg = agg.with_filter(Filter::eq(
            FieldPath::single("id"),
            DynamicValue::Text("missing".into()),
        ));
        let compiled_empty = aggregate_to_sql(&empty_agg, "EdgeCases", Some(&schema)).unwrap();
        let empty_row = sqlx::query_with(
            &compiled_empty.sql,
            bind_sql_values(&compiled_empty.params).unwrap(),
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(empty_row.try_get::<Option<f64>, _>("agg_1").unwrap(), None);

        pool.close().await;
    }
}
