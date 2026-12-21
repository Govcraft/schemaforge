//! Pure and SQLx-bound conversions between [`DynamicValue`] and SQLite values.
//!
//! All SchemaForge SQLite entity tables use `STRICT` mode with canonical
//! encodings designed for exact comparisons, B-Tree index ordering, and
//! deterministic compare-and-swap (`update_field_if_matches`):
//!
//! - `DateTime` → fixed-width UTC RFC3339 with 9 fractional nanosecond digits
//!   (`YYYY-MM-DDTHH:MM:SS.FFFFFFFFFZ`), so binary `TEXT` comparisons (`=`, `<`,
//!   `>`, `ORDER BY`) and B-Tree index scans match chronological order exactly.
//! - `Boolean` → `INTEGER` (`0` or `1`).
//! - `Duration` → `INTEGER` (signed `i64` nanoseconds, matching PostgreSQL).
//! - `Integer` → `INTEGER` (`i64`).
//! - `Float` → `REAL` (`f64`); `NaN` fails closed rather than silently coercing
//!   to SQL `NULL`.
//! - `Bytes` → `BLOB` (`Vec<u8>`).
//! - `Text` / `Enum` / `Relation(One)` → `TEXT`.
//! - `Json` / `Array` / `Relation(Many)` / `Composite` / `Map` / `File` →
//!   canonical compact `TEXT` JSON with recursively sorted object keys so
//!   equality checks and `update_field_if_matches` are byte-for-byte stable
//!   even if `serde_json/preserve_order` is unified elsewhere in the graph.

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use schema_forge_backend::entity::Entity;
use schema_forge_backend::error::BackendError;
use schema_forge_core::types::{
    Cardinality, DynamicValue, EntityId, FieldDefinition, FieldType, SchemaDefinition, SchemaName,
    TextConstraints,
};
use sqlx::sqlite::{SqliteArguments, SqliteRow};
use sqlx::{Arguments, Column, Row, TypeInfo, ValueRef};

/// A concrete value belonging to one of SQLite's five storage classes.
///
/// Producing `SqlValue` keeps encoding and query compilation pure and
/// independently unit-testable without requiring a live SQLite connection.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

/// Format a UTC [`DateTime`] as fixed-width RFC3339 with nanosecond precision
/// (`YYYY-MM-DDTHH:MM:SS.FFFFFFFFFZ`).
///
/// Using a constant 9-digit fractional width avoids the ASCII `'.' < 'Z'`
/// ordering mismatch between whole-second and fractional timestamps so SQLite's
/// `BINARY` collation compares and indexes timestamps in exact chronological
/// order across `0000-01-01` through `9999-12-31`.
pub fn format_datetime(dt: &DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

/// Parse an RFC3339 timestamp string back into a UTC [`DateTime`].
///
/// Accepts both the canonical 9-digit nanosecond form produced by
/// [`format_datetime`] and any other valid RFC3339 string (such as migration
/// defaults written with whole seconds or an explicit numeric offset).
pub fn parse_datetime(raw: &str) -> Result<DateTime<Utc>, BackendError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| BackendError::Internal {
            message: format!("failed to parse datetime '{raw}': {e}"),
        })
}

/// Serialize a [`serde_json::Value`] as compact JSON with object keys sorted
/// lexicographically at every nesting depth.
///
/// Unlike bare `serde_json::to_string`, this output is deterministic even if
/// another crate in the Cargo workspace enables `serde_json/preserve_order`.
pub fn canonical_json_string(value: &serde_json::Value) -> Result<String, BackendError> {
    let mut out = String::new();
    write_canonical_json(&mut out, value)?;
    Ok(out)
}

fn write_canonical_json(out: &mut String, value: &serde_json::Value) -> Result<(), BackendError> {
    match value {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(_) | serde_json::Value::String(_) => {
            let encoded = serde_json::to_string(value).map_err(|e| BackendError::Internal {
                message: format!("failed to serialize JSON scalar: {e}"),
            })?;
            out.push_str(&encoded);
        }
        serde_json::Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_json(out, item)?;
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&str, &serde_json::Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_unstable_by_key(|(a, _)| *a);
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                let key = serde_json::to_string(k).map_err(|e| BackendError::Internal {
                    message: format!("failed to serialize JSON object key: {e}"),
                })?;
                out.push_str(&key);
                out.push(':');
                write_canonical_json(out, v)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Encode a [`DynamicValue`] into its canonical SQLite [`SqlValue`].
///
/// When `field_type` is supplied:
/// - `DynamicValue::Integer` targeting `FieldType::Float` promotes to `REAL`.
/// - `DynamicValue::Array` targeting `FieldType::Array(inner)` validates that
///   primitive element types match the declared element type (matching
///   PostgreSQL's strict array binding contract).
pub fn dynamic_to_sql_value(
    value: &DynamicValue,
    field_type: Option<&FieldType>,
) -> Result<SqlValue, BackendError> {
    match value {
        DynamicValue::Null => Ok(SqlValue::Null),
        DynamicValue::Text(s) | DynamicValue::Enum(s) => {
            if let Some(FieldType::Text(TextConstraints {
                max_length: Some(max),
            })) = field_type
            {
                if s.contains('\0') {
                    return Err(BackendError::ValidationFailed {
                        field: "text".to_string(),
                        reason: "constrained text values cannot contain embedded NUL bytes"
                            .to_string(),
                    });
                }
                if s.chars().count() > *max as usize {
                    return Err(BackendError::ValidationFailed {
                        field: "text".to_string(),
                        reason: format!("text length exceeds maximum of {max} characters"),
                    });
                }
            }
            Ok(SqlValue::Text(s.clone()))
        }
        DynamicValue::Integer(i) => {
            if matches!(field_type, Some(FieldType::Float(_))) {
                Ok(SqlValue::Real(*i as f64))
            } else {
                Ok(SqlValue::Integer(*i))
            }
        }
        DynamicValue::Float(f) => {
            // SQLite's C API (`sqlite3_bind_double`) silently converts NaN to
            // SQL NULL. Fail closed so NaN never corrupts a float into NULL.
            if f.is_nan() {
                return Err(BackendError::ValidationFailed {
                    field: "float".to_string(),
                    reason: "SQLite cannot store NaN float values".to_string(),
                });
            }
            Ok(SqlValue::Real(*f))
        }
        DynamicValue::Boolean(b) => Ok(SqlValue::Integer(if *b { 1 } else { 0 })),
        DynamicValue::DateTime(dt) => Ok(SqlValue::Text(format_datetime(dt))),
        DynamicValue::Duration(d) => {
            let nanos = d.num_nanoseconds().ok_or_else(|| BackendError::Internal {
                message: "duration is out of the representable nanosecond range".to_string(),
            })?;
            Ok(SqlValue::Integer(nanos))
        }
        DynamicValue::Bytes(b) => Ok(SqlValue::Blob(b.clone())),
        DynamicValue::Json(v) => Ok(SqlValue::Text(canonical_json_string(v)?)),
        DynamicValue::Ref(id) => Ok(SqlValue::Text(id.as_str().to_string())),
        DynamicValue::Composite(_) | DynamicValue::Map(_) | DynamicValue::RefArray(_) => Ok(
            SqlValue::Text(canonical_json_string(&dynamic_to_json(value)?)?),
        ),
        DynamicValue::Array(arr) => {
            if let Some(FieldType::Array(inner)) = field_type {
                validate_array_elements(arr, inner)?;
            }
            Ok(SqlValue::Text(canonical_json_string(&dynamic_to_json(
                value,
            )?)?))
        }
        _ => Ok(SqlValue::Text(format!("{value:?}"))),
    }
}

/// Encode a [`DynamicValue`] for a query filter (`WHERE` / `IN`) parameter.
///
/// Unlike write-side [`dynamic_to_sql_value`], filter parameters:
/// - do not reject strings exceeding `Text(max_length)` (querying for an
///   out-of-range string simply matches zero rows, matching PostgreSQL);
/// - when `dotted` is `true` (targeting `json_extract(...)` on a `Composite`,
///   `Map`, or `Json` path), encode `Duration` as Go-duration text and `Bytes`
///   as standard Base64 text to match [`dynamic_to_json`], and reject
///   non-finite floats.
pub(crate) fn dynamic_to_filter_sql_value(
    value: &DynamicValue,
    dotted: bool,
    field_type: Option<&FieldType>,
) -> Result<SqlValue, BackendError> {
    if dotted {
        match value {
            DynamicValue::Duration(d) => {
                return Ok(SqlValue::Text(
                    schema_forge_core::types::format_go_duration(d),
                ));
            }
            DynamicValue::Bytes(b) => {
                return Ok(SqlValue::Text(schema_forge_core::types::encode_standard(b)));
            }
            DynamicValue::Float(f) if !f.is_finite() => {
                return Err(BackendError::ValidationFailed {
                    field: "float".to_string(),
                    reason: "non-finite float values cannot be compared in JSON".to_string(),
                });
            }
            _ => {}
        }
    }
    match value {
        DynamicValue::Text(s) | DynamicValue::Enum(s) => Ok(SqlValue::Text(s.clone())),
        _ => dynamic_to_sql_value(value, field_type),
    }
}

/// Bind a single [`SqlValue`] into an owned [`SqliteArguments`] buffer.
fn bind_sql_value(
    args: &mut SqliteArguments<'static>,
    value: &SqlValue,
) -> Result<(), BackendError> {
    let result = match value {
        // SQLite NULL is untyped; `Option::<String>::None` encodes as
        // `SqliteArgumentValue::Null`, accepted by every STRICT column type.
        SqlValue::Null => args.add(None::<String>),
        SqlValue::Integer(i) => args.add(*i),
        SqlValue::Real(f) => args.add(*f),
        SqlValue::Text(s) => args.add(s.clone()),
        SqlValue::Blob(b) => args.add(b.clone()),
    };
    result.map_err(|e| BackendError::Internal {
        message: format!("failed to bind SQLite argument: {e}"),
    })
}

/// Bind a slice of [`SqlValue`]s into a fresh [`SqliteArguments`] buffer.
pub fn bind_sql_values(values: &[SqlValue]) -> Result<SqliteArguments<'static>, BackendError> {
    let mut args = SqliteArguments::default();
    for value in values {
        bind_sql_value(&mut args, value)?;
    }
    Ok(args)
}

/// Encode and bind a [`DynamicValue`] into an owned [`SqliteArguments`] buffer.
pub fn bind_dynamic_value(
    args: &mut SqliteArguments<'static>,
    value: &DynamicValue,
    field_type: Option<&FieldType>,
) -> Result<(), BackendError> {
    let sql_value = dynamic_to_sql_value(value, field_type)?;
    bind_sql_value(args, &sql_value)
}

/// Validate element variants of a `DynamicValue::Array` against its declared
/// primitive inner `FieldType`, matching PostgreSQL's strict array binding.
fn validate_array_elements(arr: &[DynamicValue], inner: &FieldType) -> Result<(), BackendError> {
    let mismatch = |item: &DynamicValue| BackendError::Internal {
        message: format!("expected {inner}[] for column array, got {item:?}"),
    };
    for item in arr {
        match inner {
            FieldType::Text(_) | FieldType::Enum(_) | FieldType::RichText
                if !matches!(item, DynamicValue::Text(_) | DynamicValue::Enum(_)) =>
            {
                return Err(mismatch(item));
            }
            FieldType::Integer(_) if !matches!(item, DynamicValue::Integer(_)) => {
                return Err(mismatch(item));
            }
            FieldType::Float(_) => match item {
                DynamicValue::Float(f) if !f.is_finite() => {
                    return Err(BackendError::ValidationFailed {
                        field: "float".to_string(),
                        reason: "non-finite float values cannot be stored in JSON arrays"
                            .to_string(),
                    });
                }
                DynamicValue::Float(_) | DynamicValue::Integer(_) => {}
                other => return Err(mismatch(other)),
            },
            FieldType::Boolean if !matches!(item, DynamicValue::Boolean(_)) => {
                return Err(mismatch(item));
            }
            FieldType::DateTime if !matches!(item, DynamicValue::DateTime(_)) => {
                return Err(mismatch(item));
            }
            FieldType::Duration => match item {
                DynamicValue::Duration(d) if d.num_nanoseconds().is_none() => {
                    return Err(BackendError::Internal {
                        message: "duration is out of the representable nanosecond range"
                            .to_string(),
                    });
                }
                DynamicValue::Duration(_) => {}
                other => return Err(mismatch(other)),
            },
            FieldType::Bytes(_) if !matches!(item, DynamicValue::Bytes(_)) => {
                return Err(mismatch(item));
            }
            // Nested arrays, composites, maps, relations, json, file: allow
            // structured conversion via `dynamic_to_json`.
            _ => {}
        }
    }
    Ok(())
}

/// Convert a [`DynamicValue`] into a [`serde_json::Value`] for JSON storage.
///
/// Rejects non-finite floats (`NaN`, `±Inf`) fail-closed because RFC 8259 JSON
/// has no representation for them and `serde_json::json!` would silently turn
/// them into `null`.
pub fn dynamic_to_json(value: &DynamicValue) -> Result<serde_json::Value, BackendError> {
    match value {
        DynamicValue::Null => Ok(serde_json::Value::Null),
        DynamicValue::Text(s) | DynamicValue::Enum(s) => Ok(serde_json::Value::String(s.clone())),
        DynamicValue::Integer(i) => Ok(serde_json::Value::Number((*i).into())),
        DynamicValue::Float(f) => {
            let num =
                serde_json::Number::from_f64(*f).ok_or_else(|| BackendError::ValidationFailed {
                    field: "float".to_string(),
                    reason: "non-finite float values cannot be stored in JSON".to_string(),
                })?;
            Ok(serde_json::Value::Number(num))
        }
        DynamicValue::Boolean(b) => Ok(serde_json::Value::Bool(*b)),
        DynamicValue::DateTime(dt) => Ok(serde_json::Value::String(format_datetime(dt))),
        DynamicValue::Duration(d) => Ok(serde_json::Value::String(
            schema_forge_core::types::format_go_duration(d),
        )),
        DynamicValue::Bytes(b) => Ok(serde_json::Value::String(
            schema_forge_core::types::encode_standard(b),
        )),
        DynamicValue::Json(v) => Ok(v.clone()),
        DynamicValue::Array(arr) => {
            let items = arr
                .iter()
                .map(dynamic_to_json)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(serde_json::Value::Array(items))
        }
        DynamicValue::Composite(map) | DynamicValue::Map(map) => composite_to_json(map),
        DynamicValue::Ref(id) => Ok(serde_json::Value::String(id.as_str().to_string())),
        DynamicValue::RefArray(ids) => {
            let items = ids
                .iter()
                .map(|id| serde_json::Value::String(id.as_str().to_string()))
                .collect();
            Ok(serde_json::Value::Array(items))
        }
        _ => Ok(serde_json::Value::String(format!("{value:?}"))),
    }
}

fn composite_to_json(
    map: &BTreeMap<String, DynamicValue>,
) -> Result<serde_json::Value, BackendError> {
    let mut obj = serde_json::Map::with_capacity(map.len());
    for (k, v) in map {
        obj.insert(k.clone(), dynamic_to_json(v)?);
    }
    Ok(serde_json::Value::Object(obj))
}

/// Decode a SQLite row into an [`Entity`], guided by the schema definition.
///
/// Always reads `"id"` as a TypeID [`EntityId`], skips `"id"` from the
/// `fields` map, and decodes every other selected column (including `_tenant`
/// when present) using `schema_def` to disambiguate `TEXT`/`INTEGER` storage
/// classes (`DateTime`, `Duration`, `Boolean`, `Enum`, `Relation`, `Json`,
/// `Array`, `Composite`, `Map`, `File`).
pub fn row_to_entity(
    row: &SqliteRow,
    schema: &SchemaName,
    schema_def: Option<&SchemaDefinition>,
) -> Result<Entity, BackendError> {
    let id_str: String = row.try_get("id").map_err(|e| BackendError::Internal {
        message: format!("row missing 'id' column: {e}"),
    })?;
    let entity_id = EntityId::parse(&id_str).map_err(|e| BackendError::Internal {
        message: format!("failed to parse entity ID '{id_str}': {e}"),
    })?;

    let mut fields = BTreeMap::new();
    for column in row.columns() {
        let col_name = column.name();
        if col_name == "id" {
            continue;
        }
        let field_type = schema_def
            .and_then(|sd| sd.field(col_name))
            .map(|fd| &fd.field_type);
        let value = read_column(row, col_name, field_type)?;
        fields.insert(col_name.to_string(), value);
    }

    Ok(Entity::with_id(entity_id, schema.clone(), fields))
}

fn get_col<'r, T>(row: &'r SqliteRow, col_name: &str, kind: &str) -> Result<T, BackendError>
where
    T: sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite>,
{
    row.try_get(col_name).map_err(|e| BackendError::Internal {
        message: format!("failed to read {kind} column '{col_name}': {e}"),
    })
}

fn read_column(
    row: &SqliteRow,
    col_name: &str,
    field_type: Option<&FieldType>,
) -> Result<DynamicValue, BackendError> {
    let raw = row
        .try_get_raw(col_name)
        .map_err(|e| BackendError::Internal {
            message: format!("failed to read column '{col_name}': {e}"),
        })?;
    if raw.is_null() {
        return Ok(DynamicValue::Null);
    }
    let raw_type_name = raw.type_info().name().to_string();
    drop(raw);

    match field_type {
        Some(FieldType::Integer(_)) => {
            Ok(DynamicValue::Integer(get_col(row, col_name, "integer")?))
        }
        Some(FieldType::Float(_)) => Ok(DynamicValue::Float(get_col(row, col_name, "float")?)),
        Some(FieldType::Boolean) => Ok(DynamicValue::Boolean(
            get_col::<i64>(row, col_name, "boolean")? != 0,
        )),
        Some(FieldType::DateTime) => {
            let raw: String = get_col(row, col_name, "datetime")?;
            Ok(DynamicValue::DateTime(parse_datetime(&raw)?))
        }
        Some(FieldType::Duration) => Ok(DynamicValue::Duration(TimeDelta::nanoseconds(get_col(
            row, col_name, "duration",
        )?))),
        Some(FieldType::Bytes(_)) => Ok(DynamicValue::Bytes(get_col(row, col_name, "bytes")?)),
        Some(FieldType::Json) => Ok(DynamicValue::Json(parse_json_column(
            row, col_name, "json",
        )?)),
        Some(FieldType::Composite(fields)) => Ok(json_to_composite(
            Some(fields),
            &parse_json_column(row, col_name, "composite")?,
        )),
        Some(FieldType::File(_)) => Ok(json_to_composite(
            None,
            &parse_json_column(row, col_name, "file")?,
        )),
        Some(FieldType::Map { value, .. }) => Ok(json_to_map(
            value,
            &parse_json_column(row, col_name, "map")?,
        )),
        Some(FieldType::Enum(_)) => Ok(DynamicValue::Enum(get_col(row, col_name, "enum")?)),
        Some(FieldType::Relation {
            cardinality: Cardinality::Many,
            ..
        }) => {
            let raw: String = get_col(row, col_name, "ref array")?;
            let strs: Vec<String> =
                serde_json::from_str(&raw).map_err(|e| BackendError::Internal {
                    message: format!("failed to decode ref array column '{col_name}': {e}"),
                })?;
            match strs
                .iter()
                .map(|s| EntityId::parse(s))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(ids) => Ok(DynamicValue::RefArray(ids)),
                Err(_) => Ok(DynamicValue::Array(
                    strs.into_iter().map(DynamicValue::Text).collect(),
                )),
            }
        }
        Some(FieldType::Relation { .. }) => {
            let v: String = get_col(row, col_name, "ref")?;
            Ok(EntityId::parse(&v).map_or(DynamicValue::Text(v), DynamicValue::Ref))
        }
        Some(FieldType::Array(inner)) => Ok(read_json_array(
            inner,
            &parse_json_column(row, col_name, "array")?,
        )),
        Some(FieldType::Text(_) | FieldType::RichText) => {
            Ok(DynamicValue::Text(get_col(row, col_name, "text")?))
        }
        // System columns (e.g. `_tenant`) or schema-less reads: inspect the
        // live SQLite storage class rather than assuming TEXT.
        _ => match raw_type_name.as_str() {
            "INTEGER" => Ok(DynamicValue::Integer(get_col(row, col_name, "integer")?)),
            "REAL" => Ok(DynamicValue::Float(get_col(row, col_name, "real")?)),
            "BLOB" => Ok(DynamicValue::Bytes(get_col(row, col_name, "blob")?)),
            _ => Ok(DynamicValue::Text(get_col(row, col_name, "text")?)),
        },
    }
}

fn parse_json_column(
    row: &SqliteRow,
    col_name: &str,
    kind: &str,
) -> Result<serde_json::Value, BackendError> {
    let raw: String = get_col(row, col_name, kind)?;
    serde_json::from_str(&raw).map_err(|e| BackendError::Internal {
        message: format!("failed to decode {kind} column '{col_name}': {e}"),
    })
}

fn read_json_array(inner: &FieldType, json: &serde_json::Value) -> DynamicValue {
    match json {
        serde_json::Value::Array(items) => DynamicValue::Array(
            items
                .iter()
                .map(|item| json_value_to_dynamic_typed(inner, item))
                .collect(),
        ),
        other => DynamicValue::Json(other.clone()),
    }
}

fn json_object_to_btree(
    map: &serde_json::Map<String, serde_json::Value>,
    decode: impl Fn(&str, &serde_json::Value) -> DynamicValue,
) -> BTreeMap<String, DynamicValue> {
    map.iter().map(|(k, v)| (k.clone(), decode(k, v))).collect()
}

fn json_number_to_dynamic(n: &serde_json::Number) -> DynamicValue {
    if let Some(i) = n.as_i64() {
        DynamicValue::Integer(i)
    } else if let Some(f) = n.as_f64() {
        DynamicValue::Float(f)
    } else {
        DynamicValue::Text(n.to_string())
    }
}

fn json_to_composite(fields: Option<&[FieldDefinition]>, json: &serde_json::Value) -> DynamicValue {
    match json {
        serde_json::Value::Object(map) => {
            DynamicValue::Composite(json_object_to_btree(map, |k, v| {
                if let Some(fd) = fields.and_then(|fs| fs.iter().find(|f| f.name.as_str() == k)) {
                    json_value_to_dynamic_typed(&fd.field_type, v)
                } else {
                    json_value_to_dynamic(v)
                }
            }))
        }
        other => DynamicValue::Json(other.clone()),
    }
}

fn json_to_map(value_type: &FieldType, json: &serde_json::Value) -> DynamicValue {
    match json {
        serde_json::Value::Object(map) => DynamicValue::Map(json_object_to_btree(map, |_, v| {
            json_value_to_dynamic_typed(value_type, v)
        })),
        other => DynamicValue::Json(other.clone()),
    }
}

fn json_value_to_dynamic_typed(field_type: &FieldType, json: &serde_json::Value) -> DynamicValue {
    match (field_type, json) {
        (_, serde_json::Value::Null) => DynamicValue::Null,
        (FieldType::Text(_) | FieldType::RichText, serde_json::Value::String(s)) => {
            DynamicValue::Text(s.clone())
        }
        (FieldType::Integer(_), serde_json::Value::Number(n)) => json_number_to_dynamic(n),
        (FieldType::Float(_), serde_json::Value::Number(n)) => n
            .as_f64()
            .map_or_else(|| DynamicValue::Text(n.to_string()), DynamicValue::Float),
        (FieldType::Boolean, serde_json::Value::Bool(b)) => DynamicValue::Boolean(*b),
        (FieldType::DateTime, serde_json::Value::String(s)) => parse_datetime(s)
            .map(DynamicValue::DateTime)
            .unwrap_or_else(|_| DynamicValue::Text(s.clone())),
        (FieldType::Duration, serde_json::Value::String(s)) => {
            schema_forge_core::types::parse_go_duration(s)
                .map(DynamicValue::Duration)
                .unwrap_or_else(|_| DynamicValue::Text(s.clone()))
        }
        (FieldType::Bytes(_), serde_json::Value::String(s)) => {
            schema_forge_core::types::decode_standard(s)
                .map(DynamicValue::Bytes)
                .unwrap_or_else(|_| DynamicValue::Text(s.clone()))
        }
        (FieldType::Enum(_), serde_json::Value::String(s)) => DynamicValue::Enum(s.clone()),
        (
            FieldType::Relation {
                cardinality: Cardinality::One,
                ..
            },
            serde_json::Value::String(s),
        ) => EntityId::parse(s).map_or_else(|_| DynamicValue::Text(s.clone()), DynamicValue::Ref),
        (
            FieldType::Relation {
                cardinality: Cardinality::Many,
                ..
            },
            serde_json::Value::Array(items),
        ) => {
            if let Some(Ok(ids)) = items
                .iter()
                .map(|v| v.as_str())
                .collect::<Option<Vec<_>>>()
                .map(|strs| {
                    strs.into_iter()
                        .map(EntityId::parse)
                        .collect::<Result<Vec<_>, _>>()
                })
            {
                return DynamicValue::RefArray(ids);
            }
            DynamicValue::Array(items.iter().map(json_value_to_dynamic).collect())
        }
        (FieldType::Array(inner), serde_json::Value::Array(items)) => DynamicValue::Array(
            items
                .iter()
                .map(|item| json_value_to_dynamic_typed(inner, item))
                .collect(),
        ),
        (FieldType::Map { value, .. }, serde_json::Value::Object(_)) => json_to_map(value, json),
        (FieldType::Composite(fields), serde_json::Value::Object(_)) => {
            json_to_composite(Some(fields), json)
        }
        (FieldType::File(_), serde_json::Value::Object(_)) => json_to_composite(None, json),
        (FieldType::Json, _) => DynamicValue::Json(json.clone()),
        _ => json_value_to_dynamic(json),
    }
}

fn json_value_to_dynamic(json: &serde_json::Value) -> DynamicValue {
    match json {
        serde_json::Value::Null => DynamicValue::Null,
        serde_json::Value::Bool(b) => DynamicValue::Boolean(*b),
        serde_json::Value::Number(n) => json_number_to_dynamic(n),
        serde_json::Value::String(s) => DynamicValue::Text(s.clone()),
        serde_json::Value::Array(arr) => {
            DynamicValue::Array(arr.iter().map(json_value_to_dynamic).collect())
        }
        serde_json::Value::Object(map) => {
            DynamicValue::Composite(json_object_to_btree(map, |_, v| json_value_to_dynamic(v)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_core::types::{
        BytesConstraints, EnumVariants, FieldName, FileAccess, FileConstraints, FloatConstraints,
        IntegerConstraints, MimePattern, SchemaId,
    };

    #[test]
    fn canonical_datetime_preserves_lexicographic_order_across_fractions_and_zones() {
        let samples = [
            "0001-01-01T00:00:00Z",
            "1970-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00.000000001Z",
            "2026-01-01T00:00:00.5Z",
            "2026-01-01T02:00:00+02:00", // equals 2026-01-01T00:00:00Z!
            "2026-01-01T00:00:01Z",
            "9999-12-31T23:59:59.999999999Z",
        ];
        let parsed: Vec<DateTime<Utc>> = samples
            .iter()
            .map(|s| DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc))
            .collect();
        let formatted: Vec<String> = parsed.iter().map(format_datetime).collect();

        // Every formatted string has exact fixed length 30.
        for f in &formatted {
            assert_eq!(f.len(), 30, "unexpected canonical width: {f}");
            assert!(f.ends_with('Z'));
        }

        // Offset-equivalent timestamps serialize identically.
        assert_eq!(formatted[2], formatted[5]);

        // Lexicographic string order matches DateTime<Utc> order for all pairs.
        for i in 0..parsed.len() {
            for j in 0..parsed.len() {
                assert_eq!(
                    formatted[i].cmp(&formatted[j]),
                    parsed[i].cmp(&parsed[j]),
                    "mismatch for {} vs {}",
                    formatted[i],
                    formatted[j]
                );
            }
        }

        // Round-trips losslessly through parse_datetime.
        for (orig, text) in parsed.iter().zip(&formatted) {
            assert_eq!(parse_datetime(text).unwrap(), *orig);
        }
    }

    #[test]
    fn canonical_json_sorts_keys_recursively_and_strips_whitespace() {
        let a: serde_json::Value =
            serde_json::from_str(r#"{ "z": 1, "a": { "d": true, "b": [ { "y": 2, "x": 1 } ] } }"#)
                .unwrap();
        let b: serde_json::Value =
            serde_json::from_str(r#"{"a":{"b":[{"x":1,"y":2}],"d":true},"z":1}"#).unwrap();
        let ca = canonical_json_string(&a).unwrap();
        let cb = canonical_json_string(&b).unwrap();
        assert_eq!(ca, cb);
        assert_eq!(ca, r#"{"a":{"b":[{"x":1,"y":2}],"d":true},"z":1}"#);
    }

    #[test]
    fn json_and_composite_file_attachment_encode_identically() {
        let as_json = DynamicValue::Json(serde_json::json!({
            "key": "object-a",
            "mime": "text/plain",
            "size": 1,
            "status": "available",
            "created_at": "2026-01-01T00:00:00Z",
            "uploaded_at": "2026-01-01T00:00:00Z",
            "checksum": null
        }));
        let SqlValue::Text(encoded_json) = dynamic_to_sql_value(&as_json, None).unwrap() else {
            panic!("expected Text");
        };
        let parsed: serde_json::Value = serde_json::from_str(&encoded_json).unwrap();
        let as_composite = json_to_composite(None, &parsed);
        let SqlValue::Text(encoded_composite) = dynamic_to_sql_value(&as_composite, None).unwrap()
        else {
            panic!("expected Text");
        };
        assert_eq!(encoded_json, encoded_composite);
    }

    #[test]
    fn scalar_dynamic_to_sql_value_conversions() {
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Null, None).unwrap(),
            SqlValue::Null
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Text("hi".into()), None).unwrap(),
            SqlValue::Text("hi".into())
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Enum("active".into()), None).unwrap(),
            SqlValue::Text("active".into())
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Integer(42), None).unwrap(),
            SqlValue::Integer(42)
        );
        assert_eq!(
            dynamic_to_sql_value(
                &DynamicValue::Integer(42),
                Some(&FieldType::Float(FloatConstraints::unconstrained()))
            )
            .unwrap(),
            SqlValue::Real(42.0)
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Float(2.5), None).unwrap(),
            SqlValue::Real(2.5)
        );
        assert!(matches!(
            dynamic_to_sql_value(&DynamicValue::Float(f64::NAN), None),
            Err(BackendError::ValidationFailed { .. })
        ));
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Boolean(true), None).unwrap(),
            SqlValue::Integer(1)
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Boolean(false), None).unwrap(),
            SqlValue::Integer(0)
        );
        let d = TimeDelta::seconds(-5) + TimeDelta::nanoseconds(-123);
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Duration(d), Some(&FieldType::Duration)).unwrap(),
            SqlValue::Integer(d.num_nanoseconds().unwrap())
        );
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Bytes(vec![0, 255]), None).unwrap(),
            SqlValue::Blob(vec![0, 255])
        );
    }

    #[test]
    fn array_type_mismatch_fails_closed() {
        let arr = DynamicValue::Array(vec![DynamicValue::Integer(1)]);
        let ft = FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained())));
        let err = dynamic_to_sql_value(&arr, Some(&ft)).unwrap_err();
        assert!(err.to_string().contains("expected"));
    }

    #[test]
    fn constrained_text_enforces_char_length_and_rejects_embedded_nul() {
        let max3 = FieldType::Text(TextConstraints::with_max_length(3));
        assert_eq!(
            dynamic_to_sql_value(&DynamicValue::Text("日本語".into()), Some(&max3)).unwrap(),
            SqlValue::Text("日本語".into())
        );
        for bad in ["ab\0long", "a\0", "日本語a"] {
            assert!(
                matches!(
                    dynamic_to_sql_value(&DynamicValue::Text(bad.into()), Some(&max3)),
                    Err(BackendError::ValidationFailed { .. })
                ),
                "expected ValidationFailed for {bad:?}"
            );
        }
        // Unconstrained text and read-side filter bindings allow arbitrary lengths.
        let unconstrained = FieldType::Text(TextConstraints::unconstrained());
        assert!(
            dynamic_to_sql_value(&DynamicValue::Text("ab\0long".into()), Some(&unconstrained))
                .is_ok()
        );
        assert_eq!(
            dynamic_to_filter_sql_value(
                &DynamicValue::Text("longer_than_3".into()),
                false,
                Some(&max3)
            )
            .unwrap(),
            SqlValue::Text("longer_than_3".into())
        );
    }

    #[test]
    fn json_rejects_non_finite_floats() {
        assert!(dynamic_to_json(&DynamicValue::Float(f64::NAN)).is_err());
        assert!(dynamic_to_json(&DynamicValue::Float(f64::INFINITY)).is_err());
        assert!(dynamic_to_json(&DynamicValue::Float(f64::NEG_INFINITY)).is_err());
    }

    #[tokio::test]
    async fn composite_members_roundtrip_with_declared_field_types() {
        use sqlx::sqlite::SqlitePoolOptions;

        let f = |name, ft| FieldDefinition::new(FieldName::new(name).unwrap(), ft);
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("CompositeTyped").unwrap(),
            vec![f(
                "details",
                FieldType::Composite(vec![
                    f("at", FieldType::DateTime),
                    f("ttl", FieldType::Duration),
                    f(
                        "blob",
                        FieldType::Bytes(BytesConstraints::with_max_size(16)),
                    ),
                    f(
                        "state",
                        FieldType::Enum(
                            EnumVariants::new(vec!["open".into(), "closed".into()]).unwrap(),
                        ),
                    ),
                    f("active", FieldType::Boolean),
                    f(
                        "count",
                        FieldType::Integer(IntegerConstraints::unconstrained()),
                    ),
                    f(
                        "nested",
                        FieldType::Composite(vec![f("recorded_at", FieldType::DateTime)]),
                    ),
                ]),
            )],
            vec![],
        )
        .unwrap();

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            r#"CREATE TABLE "CompositeTyped" ("id" TEXT PRIMARY KEY NOT NULL, "details" TEXT) STRICT"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let id = EntityId::new("compositetyped");
        let at = parse_datetime("2026-07-08T09:10:11.123456789Z").unwrap();
        let ttl = TimeDelta::minutes(5) + TimeDelta::seconds(30);
        let details = DynamicValue::Composite(BTreeMap::from([
            ("at".into(), DynamicValue::DateTime(at)),
            ("ttl".into(), DynamicValue::Duration(ttl)),
            ("blob".into(), DynamicValue::Bytes(vec![1, 2, 255])),
            ("state".into(), DynamicValue::Enum("open".into())),
            ("active".into(), DynamicValue::Boolean(true)),
            ("count".into(), DynamicValue::Integer(42)),
            (
                "nested".into(),
                DynamicValue::Composite(BTreeMap::from([(
                    "recorded_at".into(),
                    DynamicValue::DateTime(at),
                )])),
            ),
            ("extra_untyped".into(), DynamicValue::Text("kept".into())),
        ]));

        let mut args = SqliteArguments::default();
        args.add(id.as_str().to_string()).unwrap();
        bind_dynamic_value(&mut args, &details, Some(&schema.fields[0].field_type)).unwrap();
        let row = sqlx::query_with(
            r#"INSERT INTO "CompositeTyped" ("id", "details") VALUES (?1, ?2) RETURNING *"#,
            args,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let entity = row_to_entity(&row, &schema.name, Some(&schema)).unwrap();
        assert_eq!(entity.field("details"), Some(&details));
        pool.close().await;
    }

    #[tokio::test]
    async fn sqlite_strict_roundtrip_all_field_types() {
        use sqlx::sqlite::SqlitePoolOptions;

        let f = |name, ft| FieldDefinition::new(FieldName::new(name).unwrap(), ft);
        let text = || FieldType::Text(TextConstraints::unconstrained());
        let int = || FieldType::Integer(IntegerConstraints::unconstrained());
        let target = SchemaName::new("Target").unwrap();
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Everything").unwrap(),
            vec![
                f("txt", FieldType::Text(TextConstraints::with_max_length(64))),
                f("rich", FieldType::RichText),
                f("num", int()),
                f("flt", FieldType::Float(FloatConstraints::unconstrained())),
                f("flag", FieldType::Boolean),
                f("ts", FieldType::DateTime),
                f("dur", FieldType::Duration),
                f("bin", FieldType::Bytes(BytesConstraints::with_max_size(16))),
                f(
                    "kind",
                    FieldType::Enum(EnumVariants::new(vec!["a".into(), "b".into()]).unwrap()),
                ),
                f("raw", FieldType::Json),
                f(
                    "rel_one",
                    FieldType::Relation {
                        target: target.clone(),
                        cardinality: Cardinality::One,
                    },
                ),
                f(
                    "rel_many",
                    FieldType::Relation {
                        target,
                        cardinality: Cardinality::Many,
                    },
                ),
                f("tags", FieldType::Array(Box::new(text()))),
                f("nums", FieldType::Array(Box::new(int()))),
                f("comp", FieldType::Composite(vec![f("k", text())])),
                f(
                    "typed_map",
                    FieldType::Map {
                        key: Box::new(text()),
                        value: Box::new(FieldType::DateTime),
                    },
                ),
                f(
                    "doc",
                    FieldType::File(FileConstraints {
                        bucket: "docs".into(),
                        max_size_bytes: 1024,
                        mime_allowlist: vec![MimePattern::Exact("text/plain".into())],
                        access: FileAccess::Presigned,
                    }),
                ),
                f("opt", int()),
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
            r#"CREATE TABLE "Everything" (
                "id" TEXT PRIMARY KEY NOT NULL, "_tenant" TEXT, "txt" TEXT, "rich" TEXT,
                "num" INTEGER, "flt" REAL, "flag" INTEGER, "ts" TEXT, "dur" INTEGER,
                "bin" BLOB, "kind" TEXT, "raw" TEXT, "rel_one" TEXT, "rel_many" TEXT,
                "tags" TEXT, "nums" TEXT, "comp" TEXT, "typed_map" TEXT, "doc" TEXT, "opt" INTEGER
            ) STRICT"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let (id, ref1, ref2) = (
            EntityId::new("everything"),
            EntityId::new("target"),
            EntityId::new("target"),
        );
        let ts = parse_datetime("2026-04-05T06:07:08.123456789Z").unwrap();
        let dur = TimeDelta::seconds(-42) + TimeDelta::nanoseconds(-999);
        let expected_fields = vec![
            ("_tenant", DynamicValue::Text("org_123".into())),
            ("txt", DynamicValue::Text("hello".into())),
            ("rich", DynamicValue::Text("**bold**".into())),
            ("num", DynamicValue::Integer(-9_000_000_000_000)),
            ("flt", DynamicValue::Float(3.25)),
            ("flag", DynamicValue::Boolean(true)),
            ("ts", DynamicValue::DateTime(ts)),
            ("dur", DynamicValue::Duration(dur)),
            ("bin", DynamicValue::Bytes(vec![0, 1, 254, 255])),
            ("kind", DynamicValue::Enum("b".into())),
            (
                "raw",
                DynamicValue::Json(serde_json::json!({"b": 1, "a": [true, null]})),
            ),
            ("rel_one", DynamicValue::Ref(ref1.clone())),
            ("rel_many", DynamicValue::RefArray(vec![ref1, ref2])),
            (
                "tags",
                DynamicValue::Array(vec![
                    DynamicValue::Text("rust".into()),
                    DynamicValue::Text("sqlite".into()),
                ]),
            ),
            (
                "nums",
                DynamicValue::Array(vec![DynamicValue::Integer(1), DynamicValue::Integer(-2)]),
            ),
            (
                "comp",
                DynamicValue::Composite(BTreeMap::from([(
                    "k".into(),
                    DynamicValue::Text("v".into()),
                )])),
            ),
            (
                "typed_map",
                DynamicValue::Map(BTreeMap::from([("at".into(), DynamicValue::DateTime(ts))])),
            ),
            (
                "doc",
                DynamicValue::Composite(BTreeMap::from([
                    ("key".into(), DynamicValue::Text("docs/a.txt".into())),
                    ("status".into(), DynamicValue::Text("available".into())),
                ])),
            ),
            ("opt", DynamicValue::Null),
        ];

        let mut args = SqliteArguments::default();
        args.add(id.as_str().to_string()).unwrap();
        let mut cols = vec!["\"id\"".to_string()];
        let mut placeholders = vec!["?1".to_string()];
        for (idx, (name, val)) in expected_fields.iter().enumerate() {
            cols.push(format!("\"{name}\""));
            placeholders.push(format!("?{}", idx + 2));
            bind_dynamic_value(&mut args, val, schema.field(name).map(|f| &f.field_type)).unwrap();
        }
        let sql = format!(
            "INSERT INTO \"Everything\" ({}) VALUES ({}) RETURNING *",
            cols.join(", "),
            placeholders.join(", ")
        );
        let row = sqlx::query_with(&sql, args).fetch_one(&pool).await.unwrap();
        let entity = row_to_entity(&row, &schema.name, Some(&schema)).unwrap();
        assert_eq!(entity.id, id);
        for (name, expected) in &expected_fields {
            assert_eq!(
                entity.field(name),
                Some(expected),
                "round-trip mismatch for '{name}'"
            );
        }
        pool.close().await;
    }
}
