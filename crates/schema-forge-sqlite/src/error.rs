//! SQLite extended error-code classification into typed [`BackendError`] values.

use schema_forge_backend::error::BackendError;

/// SQLite extended result codes (`sqlite3.h`).
const SQLITE_CONSTRAINT_CHECK: &str = "275";
const SQLITE_CONSTRAINT_FOREIGNKEY: &str = "787";
const SQLITE_CONSTRAINT_NOTNULL: &str = "1299";
const SQLITE_CONSTRAINT_PRIMARYKEY: &str = "1555";
const SQLITE_CONSTRAINT_TRIGGER: &str = "1811";
const SQLITE_CONSTRAINT_UNIQUE: &str = "2067";
const SQLITE_CONSTRAINT_DATATYPE: &str = "3091";

fn fallback_fk_constraint(schema: &str) -> String {
    if schema.is_empty() {
        "foreign_key".to_owned()
    } else {
        format!("fk_{schema}")
    }
}

/// Convert a write-time `sqlx::Error` into the appropriate typed [`BackendError`].
///
/// - Unique / primary key violations (`2067`, `1555`) become [`BackendError::UniqueViolation`]
///   so the HTTP layer returns a structured 409 without exposing raw SQL.
/// - Foreign key violations (`787`, or `1811` with `"FOREIGN KEY constraint failed"`) become
///   [`BackendError::ForeignKeyViolation`] (409) with a non-empty fallback constraint name.
/// - `CHECK` (`275`), trigger `RAISE(...)` (`1811`), and `STRICT` datatype (`3091`)
///   violations become [`BackendError::ValidationFailed`] (422).
/// - `NOT NULL` violations (`1299`) become [`BackendError::RequiredFieldMissing`] (422).
/// - Transport, timeout, and other errors stay [`BackendError::QueryError`].
pub(crate) fn map_write_error(err: sqlx::Error, schema: &str, context: &str) -> BackendError {
    if let sqlx::Error::Database(ref db_err) = err {
        let code = db_err.code();
        let message = db_err.message();
        match code.as_deref() {
            Some(SQLITE_CONSTRAINT_FOREIGNKEY) => {
                return BackendError::ForeignKeyViolation {
                    schema: schema.to_owned(),
                    constraint: fallback_fk_constraint(schema),
                };
            }
            Some(SQLITE_CONSTRAINT_UNIQUE | SQLITE_CONSTRAINT_PRIMARYKEY) => {
                let field =
                    extract_unique_field(message, schema).unwrap_or_else(|| schema.to_owned());
                return BackendError::UniqueViolation {
                    schema: schema.to_owned(),
                    field,
                };
            }
            Some(SQLITE_CONSTRAINT_CHECK) => {
                let field =
                    extract_check_constraint_name(message).unwrap_or_else(|| schema.to_owned());
                return BackendError::ValidationFailed {
                    field,
                    reason: message.to_owned(),
                };
            }
            Some(SQLITE_CONSTRAINT_TRIGGER) => {
                // SQLite implements `ON DELETE RESTRICT` / `ON UPDATE RESTRICT`
                // internally as a synthetic RAISE(ABORT) trigger action, returning
                // SQLITE_CONSTRAINT_TRIGGER (1811) with message
                // `"FOREIGN KEY constraint failed"` instead of 787.
                if message == "FOREIGN KEY constraint failed" {
                    return BackendError::ForeignKeyViolation {
                        schema: schema.to_owned(),
                        constraint: fallback_fk_constraint(schema),
                    };
                }
                return BackendError::ValidationFailed {
                    field: schema.to_owned(),
                    reason: message.to_owned(),
                };
            }
            Some(SQLITE_CONSTRAINT_DATATYPE) => {
                let field =
                    extract_datatype_field(message, schema).unwrap_or_else(|| schema.to_owned());
                return BackendError::ValidationFailed {
                    field,
                    reason: message.to_owned(),
                };
            }
            Some(SQLITE_CONSTRAINT_NOTNULL) => {
                let field =
                    extract_notnull_field(message, schema).unwrap_or_else(|| schema.to_owned());
                return BackendError::RequiredFieldMissing { field };
            }
            _ => {}
        }
    }

    BackendError::QueryError {
        message: format!("{context}: {err}"),
    }
}

/// Map a read/query error into [`BackendError::QueryError`].
pub(crate) fn map_query_error(err: sqlx::Error, context: &str) -> BackendError {
    BackendError::QueryError {
        message: format!("{context}: {err}"),
    }
}

/// Map a migration/DDL error into [`BackendError::MigrationFailed`].
pub(crate) fn map_migration_error(err: sqlx::Error, step: impl Into<String>) -> BackendError {
    BackendError::MigrationFailed {
        step: step.into(),
        reason: err.to_string(),
    }
}

/// Parse the offending field name out of a SQLite `UNIQUE` or `PRIMARY KEY`
/// constraint failure message.
///
/// Examples:
/// - `"UNIQUE constraint failed: Contact.email"` -> `Some("email")`
/// - `"UNIQUE constraint failed: Contact._tenant, Contact.email"` -> `Some("email")`
/// - `"UNIQUE constraint failed: Contact.id"` -> `Some("id")`
/// - `"UNIQUE constraint failed: index 'uq_Contact_email'"` -> `Some("email")`
pub(crate) fn extract_unique_field(message: &str, table: &str) -> Option<String> {
    let rest = message
        .strip_prefix("UNIQUE constraint failed:")
        .or_else(|| message.strip_prefix("PRIMARY KEY constraint failed:"))?
        .trim();

    if let Some(idx_rest) = rest.strip_prefix("index ") {
        let name = idx_rest.trim().trim_matches('\'').trim_matches('"');
        let prefix = format!("uq_{table}_");
        if let Some(field) = name.strip_prefix(&prefix) {
            if !field.is_empty() {
                return Some(field.to_owned());
            }
        }
        return (!name.is_empty()).then(|| name.to_owned());
    }

    let table_prefix = format!("{table}.");
    let mut matched: Vec<String> = Vec::new();
    for segment in rest.split(',') {
        let cleaned = segment.trim().trim_matches('"');
        if let Some(col) = cleaned.strip_prefix(&table_prefix) {
            let col = col.trim_matches('"');
            if !col.is_empty() {
                matched.push(col.to_owned());
            }
        } else if let Some((_, col)) = cleaned.rsplit_once('.') {
            let col = col.trim_matches('"');
            if !col.is_empty() {
                matched.push(col.to_owned());
            }
        }
    }

    // For per-tenant composite unique indexes `(_tenant, field)`, prefer the user field.
    matched
        .iter()
        .find(|col| col.as_str() != "_tenant")
        .cloned()
        .or_else(|| matched.into_iter().next())
}

/// Extract a named `chk_*` constraint identifier from SQLite's `CHECK` error message.
fn extract_check_constraint_name(message: &str) -> Option<String> {
    let rest = message.strip_prefix("CHECK constraint failed:")?.trim();
    if !rest.is_empty() && !rest.contains(char::is_whitespace) {
        Some(rest.to_owned())
    } else {
        None
    }
}

/// Extract the offending column name from SQLite's `NOT NULL` error message.
///
/// Example: `"NOT NULL constraint failed: Contact.email"` -> `Some("email")`.
fn extract_notnull_field(message: &str, table: &str) -> Option<String> {
    let rest = message.strip_prefix("NOT NULL constraint failed:")?.trim();
    let table_prefix = format!("{table}.");
    let col = rest
        .strip_prefix(&table_prefix)
        .or_else(|| rest.rsplit_once('.').map(|(_, c)| c))
        .unwrap_or(rest)
        .trim_matches('"');
    (!col.is_empty()).then(|| col.to_owned())
}

/// Extract the offending column name from a `STRICT` table datatype violation message.
///
/// Example: `"cannot store TEXT value in INTEGER column Contact.age"` -> `Some("age")`.
fn extract_datatype_field(message: &str, table: &str) -> Option<String> {
    let (_, after) = message.rsplit_once(" column ")?;
    let cleaned = after.trim().trim_matches('"');
    let table_prefix = format!("{table}.");
    let col = cleaned
        .strip_prefix(&table_prefix)
        .or_else(|| cleaned.rsplit_once('.').map(|(_, c)| c))
        .unwrap_or(cleaned)
        .trim_matches('"');
    (!col.is_empty()).then(|| col.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_global_and_per_tenant_unique_fields() {
        assert_eq!(
            extract_unique_field("UNIQUE constraint failed: Contact.email", "Contact"),
            Some("email".into())
        );
        assert_eq!(
            extract_unique_field(
                "UNIQUE constraint failed: Contact._tenant, Contact.email",
                "Contact"
            ),
            Some("email".into())
        );
        assert_eq!(
            extract_unique_field(
                "UNIQUE constraint failed: index 'uq_Contact_code'",
                "Contact"
            ),
            Some("code".into())
        );
        assert_eq!(
            extract_unique_field("PRIMARY KEY constraint failed: Contact.id", "Contact"),
            Some("id".into())
        );
    }

    #[test]
    fn extracts_check_notnull_and_datatype_fields() {
        assert_eq!(
            extract_check_constraint_name("CHECK constraint failed: chk_Deal_status_enum"),
            Some("chk_Deal_status_enum".into())
        );
        assert_eq!(
            extract_check_constraint_name("CHECK constraint failed: age >= 0"),
            None
        );
        assert_eq!(
            extract_notnull_field("NOT NULL constraint failed: Contact.email", "Contact"),
            Some("email".into())
        );
        assert_eq!(
            extract_datatype_field(
                "cannot store TEXT value in INTEGER column Contact.age",
                "Contact"
            ),
            Some("age".into())
        );
    }

    #[test]
    fn transport_errors_remain_query_errors() {
        assert!(matches!(
            map_write_error(sqlx::Error::PoolTimedOut, "Contact", "save"),
            BackendError::QueryError { .. }
        ));
    }
}
