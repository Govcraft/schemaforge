//! Pure declarative SQLite `TableSpec` compiler and `MigrationStep` state folder.
//!
//! Every SQLite entity table is uniquely described by a canonical [`TableSpec`]
//! (`STRICT` table, `id TEXT PRIMARY KEY NOT NULL`, optional `_tenant TEXT`,
//! typed columns with named `CHECK` constraints, to-one `REFERENCES ... ON DELETE RESTRICT`
//! once target tables exist, and all `UNIQUE` constraints as named `CREATE UNIQUE INDEX`
//! objects). [`TableSpec::apply_steps`] folds an entire `&[MigrationStep]` slice into
//! either a direct create/drop/in-place plan or one coalesced 12-step shadow-table rebuild.

use std::collections::{BTreeMap, BTreeSet};

use schema_forge_backend::error::BackendError;
use schema_forge_core::migration::{DiffEngine, MigrationStep, ValueTransform};
use schema_forge_core::types::{
    BytesConstraints, Cardinality, DefaultValue, DynamicValue, FieldDefinition, FieldModifier,
    FieldName, FieldType, IntegerConstraints, SchemaDefinition, SchemaName, TextConstraints,
};

use crate::value::{format_datetime, parse_datetime};

/// Safely double-quote a SQLite identifier.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Escape single quotes for a SQLite string literal.
fn escape_sql_string(s: &str) -> String {
    s.replace('\'', "''")
}

/// Format an `i64` literal safely for SQLite DDL (`CHECK` / `DEFAULT`).
///
/// Older SQLite parsers can parse `-9223372036854775808` as a `REAL` negation
/// of `9223372036854775808`; emitting `(-9223372036854775807 - 1)` stays
/// unambiguously `INTEGER` across every SQLite build.
fn format_i64_literal(value: i64) -> String {
    if value == i64::MIN {
        "(-9223372036854775807 - 1)".to_owned()
    } else {
        value.to_string()
    }
}

/// Map a [`FieldType`] to its SQLite `STRICT` table column storage type.
pub(crate) fn field_type_to_sqlite(field_type: &FieldType) -> &'static str {
    match field_type {
        FieldType::Integer(_) | FieldType::Boolean | FieldType::Duration => "INTEGER",
        FieldType::Float(_) => "REAL",
        FieldType::Bytes(_) => "BLOB",
        _ => "TEXT",
    }
}

/// Canonical physical specification of one user column in a SQLite entity table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnSpec {
    pub name: FieldName,
    pub field_type: FieldType,
    pub required: bool,
    pub indexed: bool,
    pub unique: bool,
    pub default: Option<DefaultValue>,
}

impl ColumnSpec {
    pub fn from_field(field: &FieldDefinition) -> Self {
        let default = field.modifiers.iter().find_map(|m| match m {
            FieldModifier::Default { value } => Some(value.clone()),
            _ => None,
        });
        Self {
            name: field.name.clone(),
            field_type: field.field_type.clone(),
            required: field.is_required(),
            indexed: field.is_indexed(),
            unique: field.is_unique(),
            default,
        }
    }

    fn column_def_sql(
        &self,
        logical_table: &str,
        existing_tables: &BTreeSet<String>,
    ) -> Result<String, BackendError> {
        let col_q = quote_ident(self.name.as_str());
        let sql_type = field_type_to_sqlite(&self.field_type);
        let mut parts = vec![format!("{col_q} {sql_type}")];

        parts.extend(field_check_constraints(
            logical_table,
            self.name.as_str(),
            &self.field_type,
        ));

        if self.required {
            parts.push("NOT NULL".to_owned());
        }

        if let Some(default) = &self.default {
            parts.push(format!(
                "DEFAULT {}",
                default_value_to_sql(default, &self.field_type)?
            ));
        }

        if let FieldType::Relation {
            target,
            cardinality: Cardinality::One,
        } = &self.field_type
        {
            if existing_tables.contains(target.as_str()) {
                parts.push(format!(
                    "REFERENCES {}(\"id\") ON DELETE RESTRICT",
                    quote_ident(target.as_str())
                ));
            }
        }

        Ok(parts.join(" "))
    }
}

/// Canonical physical specification of an entire SQLite entity table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableSpec {
    pub name: SchemaName,
    pub tenanted: bool,
    pub unique_per_tenant: bool,
    pub columns: Vec<ColumnSpec>,
}

/// One column mapping in a coalesced 12-step shadow-table rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnProjection {
    pub target_column: String,
    pub source_sql: String,
}

/// Compiled execution plan for a `&[MigrationStep]` slice on one SQLite table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TablePlan {
    NoOp,
    CreateTable(TableSpec),
    DropTable(SchemaName),
    InPlace(Vec<String>),
    RebuildTable {
        target: TableSpec,
        projections: Vec<ColumnProjection>,
    },
}

impl TableSpec {
    pub fn from_schema(def: &SchemaDefinition) -> Self {
        Self {
            name: def.name.clone(),
            tenanted: def.is_tenanted(),
            unique_per_tenant: def.unique_scoped_by_tenant(),
            columns: def
                .fields
                .iter()
                .filter(|f| !f.is_derived())
                .map(ColumnSpec::from_field)
                .collect(),
        }
    }

    pub fn desired_foreign_keys(&self) -> Vec<(String, String)> {
        self.columns
            .iter()
            .filter_map(|col| match &col.field_type {
                FieldType::Relation {
                    target,
                    cardinality: Cardinality::One,
                } => Some((col.name.to_string(), target.to_string())),
                _ => None,
            })
            .collect()
    }

    pub fn create_table_sql(
        &self,
        physical_table_name: &str,
        existing_tables: &BTreeSet<String>,
    ) -> Result<String, BackendError> {
        let logical = self.name.as_str();
        let mut available = existing_tables.clone();
        available.insert(logical.to_owned());

        let mut defs = vec!["\"id\" TEXT PRIMARY KEY NOT NULL".to_owned()];
        if self.tenanted {
            defs.push("\"_tenant\" TEXT".to_owned());
        }
        for col in &self.columns {
            defs.push(col.column_def_sql(logical, &available)?);
        }

        Ok(format!(
            "CREATE TABLE IF NOT EXISTS {} ({}) STRICT;",
            quote_ident(physical_table_name),
            defs.join(", ")
        ))
    }

    /// Compile all supporting `CREATE [UNIQUE] INDEX` statements for this table.
    pub fn index_sqls(&self) -> Vec<String> {
        let table = self.name.as_str();
        let mut stmts = Vec::new();
        if self.tenanted {
            // Double-underscore suffix matches the system `_tenant` column name so
            // a user-defined indexed field literally named `tenant` never collides.
            let idx = quote_ident(&format!("idx_{table}__tenant"));
            stmts.push(format!(
                "CREATE INDEX IF NOT EXISTS {idx} ON {} (\"_tenant\");",
                quote_ident(table)
            ));
        }
        for col in &self.columns {
            if col.indexed {
                stmts.push(create_index_sql(table, col.name.as_str()));
            }
            if col.unique {
                stmts.push(create_unique_index_sql(
                    table,
                    col.name.as_str(),
                    self.unique_per_tenant,
                ));
            }
        }
        stmts
    }

    fn require_col_mut(
        &mut self,
        field: &FieldName,
        step: &MigrationStep,
    ) -> Result<&mut ColumnSpec, BackendError> {
        let table = self.name.as_str().to_owned();
        self.columns
            .iter_mut()
            .find(|c| c.name == *field)
            .ok_or_else(|| BackendError::MigrationFailed {
                step: step.to_string(),
                reason: format!("field '{field}' missing from schema '{table}'"),
            })
    }

    /// Fold an entire `&[MigrationStep]` slice onto an optional baseline [`TableSpec`]
    /// into a single [`TablePlan`].
    pub fn apply_steps(
        table: &SchemaName,
        base: Option<TableSpec>,
        steps: &[MigrationStep],
    ) -> Result<TablePlan, BackendError> {
        if steps.is_empty() {
            return Ok(TablePlan::NoOp);
        }

        let mut creating = false;
        let mut dropped = false;
        let mut needs_rebuild = false;
        let mut in_place_stmts: Vec<String> = Vec::new();
        let mut had_physical_step = false;

        let mut spec = base.unwrap_or_else(|| TableSpec {
            name: table.clone(),
            tenanted: false,
            unique_per_tenant: false,
            columns: Vec::new(),
        });
        let mut lineage: BTreeMap<String, String> = spec
            .columns
            .iter()
            .map(|c| (c.name.to_string(), quote_ident(c.name.as_str())))
            .collect();
        // Track each column's original pre-migration column identifier so
        // `BackfillRequired` only backfills rows that were originally `NULL`
        // rather than silently overwriting values nulled by `NullRemovedEnumVariants`.
        let mut orig_source: BTreeMap<String, Option<String>> = spec
            .columns
            .iter()
            .map(|c| (c.name.to_string(), Some(quote_ident(c.name.as_str()))))
            .collect();

        let table_str = table.as_str();
        let table_q = quote_ident(table_str);

        for step in steps {
            match step {
                MigrationStep::CreateSchema {
                    name,
                    fields,
                    tenanted,
                } => {
                    creating = true;
                    dropped = false;
                    needs_rebuild = false;
                    in_place_stmts.clear();
                    had_physical_step = true;

                    spec = TableSpec {
                        name: name.clone(),
                        tenanted: *tenanted,
                        unique_per_tenant: false,
                        columns: fields
                            .iter()
                            .filter(|f| !f.is_derived())
                            .map(ColumnSpec::from_field)
                            .collect(),
                    };
                    lineage = spec
                        .columns
                        .iter()
                        .map(|c| (c.name.to_string(), quote_ident(c.name.as_str())))
                        .collect();
                    orig_source = spec
                        .columns
                        .iter()
                        .map(|c| (c.name.to_string(), Some(quote_ident(c.name.as_str()))))
                        .collect();
                }
                MigrationStep::DropSchema { name } => {
                    creating = false;
                    dropped = true;
                    needs_rebuild = false;
                    in_place_stmts.clear();
                    had_physical_step = true;
                    spec = TableSpec {
                        name: name.clone(),
                        tenanted: false,
                        unique_per_tenant: false,
                        columns: Vec::new(),
                    };
                    lineage.clear();
                    orig_source.clear();
                }
                MigrationStep::AddField { field } => {
                    if field.is_derived() {
                        continue;
                    }
                    had_physical_step = true;
                    let has_default = field
                        .modifiers
                        .iter()
                        .any(|m| matches!(m, FieldModifier::Default { .. }));
                    let backfill = DiffEngine::backfill_value(field);
                    if has_default && backfill.is_none() {
                        return Err(BackendError::MigrationFailed {
                            step: step.to_string(),
                            reason: "literal default is incompatible with the field type".into(),
                        });
                    }

                    let col = ColumnSpec::from_field(field);
                    if let Some(def_val) = &col.default {
                        let _ = default_value_to_sql(def_val, &col.field_type)?;
                    }

                    let proj_expr = match &backfill {
                        Some(val) => dynamic_value_to_sql_literal(val)?,
                        None => "NULL".to_owned(),
                    };

                    // SQLite `ALTER TABLE ADD COLUMN` works in-place when not creating/rebuilding,
                    // not a relation, not using the compound `(-9223372036854775807 - 1)` i64::MIN
                    // default expression (rejected by ADD COLUMN on populated tables as non-constant),
                    // and (if NOT NULL) a literal DEFAULT is present.
                    let has_expr_default =
                        matches!(col.default, Some(DefaultValue::Integer(i64::MIN)));
                    let can_in_place = !creating
                        && !needs_rebuild
                        && !has_expr_default
                        && !matches!(col.field_type, FieldType::Relation { .. })
                        && (!col.required || col.default.is_some());

                    if can_in_place {
                        let col_def = col.column_def_sql(table_str, &BTreeSet::new())?;
                        in_place_stmts.push(format!("ALTER TABLE {table_q} ADD COLUMN {col_def};"));
                        if col.indexed {
                            in_place_stmts.push(create_index_sql(table_str, col.name.as_str()));
                        }
                    } else if !creating {
                        needs_rebuild = true;
                    }

                    lineage.insert(col.name.to_string(), proj_expr);
                    orig_source.insert(col.name.to_string(), None);
                    spec.columns.push(col);
                }
                MigrationStep::RemoveField { name } | MigrationStep::RemoveRelation { name } => {
                    had_physical_step = true;
                    spec.columns.retain(|c| c.name != *name);
                    lineage.remove(name.as_str());
                    orig_source.remove(name.as_str());
                    needs_rebuild |= !creating;
                }
                MigrationStep::RenameField { old_name, new_name } => {
                    had_physical_step = true;
                    spec.require_col_mut(old_name, step)?.name = new_name.clone();
                    let src = lineage
                        .remove(old_name.as_str())
                        .unwrap_or_else(|| quote_ident(old_name.as_str()));
                    lineage.insert(new_name.to_string(), src);
                    let orig = orig_source
                        .remove(old_name.as_str())
                        .unwrap_or_else(|| Some(quote_ident(old_name.as_str())));
                    orig_source.insert(new_name.to_string(), orig);
                    needs_rebuild |= !creating;
                }
                MigrationStep::ChangeType {
                    name,
                    old_type,
                    new_type,
                    transform,
                } => {
                    had_physical_step = true;
                    spec.require_col_mut(name, step)?.field_type = new_type.clone();
                    let current_src = lineage
                        .get(name.as_str())
                        .cloned()
                        .unwrap_or_else(|| quote_ident(name.as_str()));
                    let next_src =
                        transform_projection_sql(&current_src, old_type, new_type, transform)?;
                    lineage.insert(name.to_string(), next_src);
                    needs_rebuild |= !creating;
                }
                MigrationStep::AddIndex { field } => {
                    had_physical_step = true;
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.indexed = true;
                    }
                    if !creating && !needs_rebuild {
                        in_place_stmts.push(create_index_sql(table_str, field.as_str()));
                    }
                }
                MigrationStep::RemoveIndex { field } => {
                    had_physical_step = true;
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.indexed = false;
                    }
                    if !creating && !needs_rebuild {
                        in_place_stmts.push(format!(
                            "DROP INDEX IF EXISTS {};",
                            quote_ident(&format!("idx_{table_str}_{field}"))
                        ));
                    }
                }
                MigrationStep::AddUnique { field, per_tenant } => {
                    had_physical_step = true;
                    spec.unique_per_tenant = *per_tenant;
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.unique = true;
                    }
                    if !creating && !needs_rebuild {
                        in_place_stmts.push(create_unique_index_sql(
                            table_str,
                            field.as_str(),
                            *per_tenant,
                        ));
                    }
                }
                MigrationStep::RemoveUnique { field, .. } => {
                    had_physical_step = true;
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.unique = false;
                    }
                    if !creating && !needs_rebuild {
                        in_place_stmts.push(format!(
                            "DROP INDEX IF EXISTS {};",
                            quote_ident(&format!("uq_{table_str}_{field}"))
                        ));
                    }
                }
                MigrationStep::AddRelation {
                    name,
                    target,
                    cardinality,
                } => {
                    had_physical_step = true;
                    // Freshly added (or re-added after RemoveRelation) columns always
                    // project NULL so discarded stored relation IDs are never resurrected.
                    lineage.insert(name.to_string(), "NULL".to_owned());
                    orig_source.insert(name.to_string(), None);
                    spec.columns.push(ColumnSpec {
                        name: name.clone(),
                        field_type: FieldType::Relation {
                            target: target.clone(),
                            cardinality: *cardinality,
                        },
                        required: false,
                        indexed: false,
                        unique: false,
                        default: None,
                    });
                    needs_rebuild |= !creating;
                }
                MigrationStep::BackfillRequired {
                    field,
                    default_value,
                } => {
                    had_physical_step = true;
                    if matches!(default_value, DynamicValue::Null) {
                        return Err(BackendError::MigrationFailed {
                            step: step.to_string(),
                            reason: "required backfill must have a non-null value".into(),
                        });
                    }
                    let literal = dynamic_value_to_sql_literal(default_value)?;
                    let current_src = lineage
                        .get(field.as_str())
                        .cloned()
                        .unwrap_or_else(|| quote_ident(field.as_str()));
                    // Only backfill rows whose original column was `NULL`; if a prior
                    // `ChangeType(NullRemovedEnumVariants)` nulled removed variants,
                    // leave them `NULL` so `NOT NULL` rejects the migration instead of
                    // silently rewriting removed variants to the new default.
                    let next_src = match orig_source.get(field.as_str()).and_then(|o| o.as_deref())
                    {
                        Some(orig_col) if orig_col != current_src => {
                            format!("CASE WHEN {orig_col} IS NULL THEN {literal} ELSE {current_src} END")
                        }
                        _ => format!("COALESCE({current_src}, {literal})"),
                    };
                    lineage.insert(field.to_string(), next_src);
                    if !creating && !needs_rebuild {
                        let col_q = quote_ident(field.as_str());
                        in_place_stmts.push(format!(
                            "UPDATE {table_q} SET {col_q} = {literal} WHERE {col_q} IS NULL;"
                        ));
                    }
                }
                MigrationStep::AddRequired { field } | MigrationStep::RemoveRequired { field } => {
                    had_physical_step = true;
                    let required = matches!(step, MigrationStep::AddRequired { .. });
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.required = required;
                    }
                    needs_rebuild |= !creating;
                }
                MigrationStep::SetDefault { field, value } => {
                    had_physical_step = true;
                    let col = spec.require_col_mut(field, step)?;
                    let _ = default_value_to_sql(value, &col.field_type)?;
                    col.default = Some(value.clone());
                    needs_rebuild |= !creating;
                }
                MigrationStep::RemoveDefault { field } => {
                    had_physical_step = true;
                    if let Some(col) = spec.columns.iter_mut().find(|c| c.name == *field) {
                        col.default = None;
                    }
                    needs_rebuild |= !creating;
                }
                MigrationStep::AddHook { .. }
                | MigrationStep::RemoveHook { .. }
                | MigrationStep::ChangeHookIntent { .. }
                | _ => {}
            }
        }

        if !had_physical_step {
            return Ok(TablePlan::NoOp);
        }
        if dropped {
            return Ok(TablePlan::DropTable(spec.name));
        }
        if creating {
            return Ok(TablePlan::CreateTable(spec));
        }
        if needs_rebuild {
            let projections = spec
                .columns
                .iter()
                .map(|col| ColumnProjection {
                    target_column: col.name.to_string(),
                    source_sql: lineage
                        .get(col.name.as_str())
                        .cloned()
                        .unwrap_or_else(|| quote_ident(col.name.as_str())),
                })
                .collect();
            return Ok(TablePlan::RebuildTable {
                target: spec,
                projections,
            });
        }
        if in_place_stmts.is_empty() {
            Ok(TablePlan::NoOp)
        } else {
            Ok(TablePlan::InPlace(in_place_stmts))
        }
    }
}

fn create_index_sql(table: &str, field: &str) -> String {
    format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} ({});",
        quote_ident(&format!("idx_{table}_{field}")),
        quote_ident(table),
        quote_ident(field),
    )
}

fn create_unique_index_sql(table: &str, field: &str, per_tenant: bool) -> String {
    let idx = quote_ident(&format!("uq_{table}_{field}"));
    let table_q = quote_ident(table);
    let field_q = quote_ident(field);
    if per_tenant {
        format!("CREATE UNIQUE INDEX IF NOT EXISTS {idx} ON {table_q} (\"_tenant\", {field_q});")
    } else {
        format!("CREATE UNIQUE INDEX IF NOT EXISTS {idx} ON {table_q} ({field_q});")
    }
}

/// Build named `CHECK` constraints enforcing all DSL field-type invariants at the SQLite level.
fn field_check_constraints(table: &str, field_name: &str, field_type: &FieldType) -> Vec<String> {
    let col_q = quote_ident(field_name);
    match field_type {
        FieldType::Text(TextConstraints {
            max_length: Some(max),
        }) => {
            // SQLite `length(TEXT)` counts Unicode codepoints (matching `chars().count()`),
            // but truncates at embedded NUL (`\x00`). Guard with `instr(CAST(... AS BLOB), X'00') = 0`
            // so strings like `"ab\0long"` can never bypass `max_length`.
            let cname = quote_ident(&format!("chk_{table}_{field_name}_maxlen"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR \
                 (instr(CAST({col_q} AS BLOB), X'00') = 0 AND length({col_q}) <= {max}))"
            )]
        }
        FieldType::Integer(IntegerConstraints { min, max }) => {
            let mut parts = Vec::new();
            if let Some(min_val) = min {
                parts.push(format!("{col_q} >= {}", format_i64_literal(*min_val)));
            }
            if let Some(max_val) = max {
                parts.push(format!("{col_q} <= {}", format_i64_literal(*max_val)));
            }
            if parts.is_empty() {
                Vec::new()
            } else {
                let cname = quote_ident(&format!("chk_{table}_{field_name}_range"));
                vec![format!(
                    "CONSTRAINT {cname} CHECK ({})",
                    parts.join(" AND ")
                )]
            }
        }
        FieldType::Boolean => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_bool"));
            vec![format!("CONSTRAINT {cname} CHECK ({col_q} IN (0, 1))")]
        }
        FieldType::Bytes(BytesConstraints {
            max_size: Some(max),
        }) => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_size"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR length({col_q}) <= {max})"
            )]
        }
        FieldType::Enum(variants) => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_enum"));
            let values: Vec<String> = variants
                .iter()
                .map(|v| format!("'{}'", escape_sql_string(v)))
                .collect();
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IN ({}))",
                values.join(", ")
            )]
        }
        FieldType::Json => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_json"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR json_valid({col_q}))"
            )]
        }
        FieldType::Array(_)
        | FieldType::Relation {
            cardinality: Cardinality::Many,
            ..
        } => {
            // Guard `json_type` behind `CASE WHEN json_valid(...)` so malformed
            // text raises `SQLITE_CONSTRAINT_CHECK` (275 -> 422 ValidationFailed)
            // instead of `SQLITE_ERROR` (1 -> 500 QueryError).
            let cname = quote_ident(&format!("chk_{table}_{field_name}_array"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR \
                 (CASE WHEN json_valid({col_q}) THEN json_type({col_q}) = 'array' ELSE 0 END))"
            )]
        }
        FieldType::Composite(_) | FieldType::Map { .. } => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_object"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR \
                 (CASE WHEN json_valid({col_q}) THEN json_type({col_q}) = 'object' ELSE 0 END))"
            )]
        }
        FieldType::File(_) => {
            let cname = quote_ident(&format!("chk_{table}_{field_name}_file"));
            vec![format!(
                "CONSTRAINT {cname} CHECK ({col_q} IS NULL OR \
                 (CASE WHEN json_valid({col_q}) THEN \
                  (json_type({col_q}) = 'object' \
                   AND json_type({col_q}, '$.status') IS NOT NULL \
                   AND json_type({col_q}, '$.key') IS NOT NULL) \
                  ELSE 0 END))"
            )]
        }
        _ => Vec::new(),
    }
}

fn transform_projection_sql(
    src: &str,
    old_type: &FieldType,
    new_type: &FieldType,
    transform: &ValueTransform,
) -> Result<String, BackendError> {
    match transform {
        ValueTransform::Identity => Ok(src.to_owned()),
        ValueTransform::IntegerToFloat => Ok(format!("CAST({src} AS REAL)")),
        ValueTransform::FloatToInteger => Ok(format!("CAST({src} AS INTEGER)")),
        ValueTransform::ToString => match old_type {
            FieldType::Boolean => Ok(format!(
                "CASE WHEN {src} = 1 THEN 'true' WHEN {src} = 0 THEN 'false' ELSE NULL END"
            )),
            // Match PostgreSQL `bytea::text` hex output (`\x...`) so arbitrary binary
            // blobs always become valid UTF-8 strings instead of invalid UTF-8 from `CAST(BLOB AS TEXT)`.
            FieldType::Bytes(_) => Ok(format!(
                "CASE WHEN {src} IS NULL THEN NULL ELSE '\\x' || lower(hex({src})) END"
            )),
            _ => Ok(format!("CAST({src} AS TEXT)")),
        },
        ValueTransform::SetDefault { value } => default_value_to_sql(value, new_type),
        ValueTransform::NullRemovedEnumVariants { variants } if !variants.is_empty() => {
            let literals = variants
                .iter()
                .map(|v| format!("'{}'", escape_sql_string(v)))
                .collect::<Vec<_>>()
                .join(", ");
            Ok(format!(
                "CASE WHEN {src} IN ({literals}) THEN NULL ELSE {src} END"
            ))
        }
        ValueTransform::NullRemovedEnumVariants { .. } => Ok(src.to_owned()),
        ValueTransform::SetNull | _ => Ok("NULL".to_owned()),
    }
}

/// Convert a DSL [`DefaultValue`] into its canonical SQLite literal for `DEFAULT` clauses.
fn default_value_to_sql(
    value: &DefaultValue,
    field_type: &FieldType,
) -> Result<String, BackendError> {
    match (field_type, value) {
        (FieldType::DateTime, DefaultValue::String(s)) => {
            let dt = parse_datetime(s).map_err(|err| BackendError::MigrationFailed {
                step: "default datetime literal".into(),
                reason: format!("invalid RFC3339 datetime default: {err}"),
            })?;
            Ok(format!("'{}'", escape_sql_string(&format_datetime(&dt))))
        }
        (_, DefaultValue::String(s)) => Ok(format!("'{}'", escape_sql_string(s))),
        (_, DefaultValue::Integer(i)) => Ok(format_i64_literal(*i)),
        (_, DefaultValue::Float(s)) => {
            let parsed = s
                .parse::<f64>()
                .map_err(|_| BackendError::MigrationFailed {
                    step: "default float literal".into(),
                    reason: "float default is not a valid number".into(),
                })?;
            if !parsed.is_finite() {
                return Err(BackendError::MigrationFailed {
                    step: "default float literal".into(),
                    reason: "float default must be finite".into(),
                });
            }
            Ok(s.clone())
        }
        (_, DefaultValue::Boolean(b)) => Ok(if *b { "1" } else { "0" }.to_owned()),
    }
}

/// Convert a [`DynamicValue`] into a SQLite literal for migration backfill/projection SQL.
fn dynamic_value_to_sql_literal(value: &DynamicValue) -> Result<String, BackendError> {
    match value {
        DynamicValue::Null => Ok("NULL".to_owned()),
        DynamicValue::Text(s) | DynamicValue::Enum(s) => Ok(format!("'{}'", escape_sql_string(s))),
        DynamicValue::Integer(i) => Ok(format_i64_literal(*i)),
        DynamicValue::Float(f) => {
            if !f.is_finite() {
                return Err(BackendError::MigrationFailed {
                    step: "float literal".into(),
                    reason: "float backfill value must be finite".into(),
                });
            }
            Ok(format!("{f}"))
        }
        DynamicValue::Boolean(b) => Ok(if *b { "1" } else { "0" }.to_owned()),
        DynamicValue::DateTime(dt) => Ok(format!("'{}'", escape_sql_string(&format_datetime(dt)))),
        DynamicValue::Duration(d) => d.num_nanoseconds().map(format_i64_literal).ok_or_else(|| {
            BackendError::MigrationFailed {
                step: "duration literal".into(),
                reason: "duration exceeds representable i64 nanosecond range".into(),
            }
        }),
        DynamicValue::Bytes(bytes) => {
            use std::fmt::Write as _;
            let mut hex = String::with_capacity(bytes.len() * 2 + 3);
            hex.push_str("X'");
            for b in bytes {
                let _ = write!(hex, "{b:02x}");
            }
            hex.push('\'');
            Ok(hex)
        }
        DynamicValue::Ref(id) => Ok(format!("'{}'", escape_sql_string(id.as_str()))),
        _ => Ok("NULL".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_core::types::{
        EnumVariants, FileAccess, FileConstraints, FloatConstraints, MimePattern, SchemaId,
    };

    fn text_field(name: &str) -> FieldDefinition {
        FieldDefinition::new(
            FieldName::new(name).unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )
    }

    #[test]
    fn create_table_sql_emits_strict_and_all_constraints() {
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Deal").unwrap(),
            vec![
                FieldDefinition::with_modifiers(
                    FieldName::new("title").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(120)),
                    vec![FieldModifier::Required, FieldModifier::Unique],
                ),
                FieldDefinition::with_modifiers(
                    FieldName::new("score").unwrap(),
                    FieldType::Integer(IntegerConstraints::with_range(i64::MIN, 100).unwrap()),
                    vec![FieldModifier::Indexed],
                ),
                FieldDefinition::with_modifiers(
                    FieldName::new("active").unwrap(),
                    FieldType::Boolean,
                    vec![FieldModifier::Default {
                        value: DefaultValue::Boolean(true),
                    }],
                ),
                FieldDefinition::new(
                    FieldName::new("status").unwrap(),
                    FieldType::Enum(
                        EnumVariants::new(vec!["open".into(), "closed".into()]).unwrap(),
                    ),
                ),
                FieldDefinition::new(
                    FieldName::new("blob").unwrap(),
                    FieldType::Bytes(BytesConstraints::with_max_size(1024)),
                ),
                FieldDefinition::new(
                    FieldName::new("contract").unwrap(),
                    FieldType::File(FileConstraints {
                        bucket: "docs".into(),
                        max_size_bytes: 1024,
                        mime_allowlist: vec![MimePattern::Exact("application/pdf".into())],
                        access: FileAccess::Presigned,
                    }),
                ),
                FieldDefinition::new(
                    FieldName::new("owner").unwrap(),
                    FieldType::Relation {
                        target: SchemaName::new("Owner").unwrap(),
                        cardinality: Cardinality::One,
                    },
                ),
            ],
            vec![],
        )
        .unwrap();

        let spec = TableSpec::from_schema(&schema);
        let sql = spec
            .create_table_sql("Deal", &BTreeSet::from(["Owner".to_owned()]))
            .unwrap();

        assert!(sql.ends_with(") STRICT;"), "expected STRICT: {sql}");
        for expected in [
            "\"id\" TEXT PRIMARY KEY NOT NULL",
            "chk_Deal_title_maxlen",
            "length(\"title\") <= 120",
            "(-9223372036854775807 - 1)",
            "chk_Deal_active_bool",
            "DEFAULT 1",
            "chk_Deal_status_enum",
            "chk_Deal_blob_size",
            "chk_Deal_contract_file",
            "json_valid(\"contract\")",
            "json_type(\"contract\", '$.status') IS NOT NULL",
            "REFERENCES \"Owner\"(\"id\") ON DELETE RESTRICT",
        ] {
            assert!(sql.contains(expected), "missing `{expected}` in {sql}");
        }
        assert!(!sql.contains("UNIQUE"));

        let indexes = spec.index_sqls();
        assert!(indexes
            .iter()
            .any(|s| s.contains("CREATE UNIQUE INDEX IF NOT EXISTS \"uq_Deal_title\"")));
        assert!(indexes
            .iter()
            .any(|s| s.contains("CREATE INDEX IF NOT EXISTS \"idx_Deal_score\"")));
    }

    #[test]
    fn coalesces_rename_enum_narrowing_and_default_change_into_single_rebuild() {
        let old = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Item").unwrap(),
            vec![FieldDefinition::with_modifiers(
                FieldName::new("label").unwrap(),
                FieldType::Enum(EnumVariants::new(vec!["pending".into(), "live".into()]).unwrap()),
                vec![FieldModifier::Default {
                    value: DefaultValue::String("pending".into()),
                }],
            )],
            vec![],
        )
        .unwrap();
        let steps = vec![
            MigrationStep::RenameField {
                old_name: FieldName::new("label").unwrap(),
                new_name: FieldName::new("status").unwrap(),
            },
            MigrationStep::ChangeType {
                name: FieldName::new("status").unwrap(),
                old_type: FieldType::Enum(
                    EnumVariants::new(vec!["pending".into(), "live".into()]).unwrap(),
                ),
                new_type: FieldType::Enum(
                    EnumVariants::new(vec!["live".into(), "blocked".into()]).unwrap(),
                ),
                transform: ValueTransform::NullRemovedEnumVariants {
                    variants: vec!["pending".into()],
                },
            },
            MigrationStep::SetDefault {
                field: FieldName::new("status").unwrap(),
                value: DefaultValue::String("live".into()),
            },
        ];

        let TablePlan::RebuildTable {
            target,
            projections,
        } = TableSpec::apply_steps(&old.name, Some(TableSpec::from_schema(&old)), &steps).unwrap()
        else {
            panic!("expected coalesced rebuild plan");
        };
        assert_eq!(target.columns.len(), 1);
        assert_eq!(target.columns[0].name.as_str(), "status");
        assert_eq!(
            target.columns[0].default,
            Some(DefaultValue::String("live".into()))
        );
        assert_eq!(projections[0].target_column, "status");
        assert_eq!(
            projections[0].source_sql,
            "CASE WHEN \"label\" IN ('pending') THEN NULL ELSE \"label\" END"
        );
    }

    #[test]
    fn remove_then_readd_relation_projects_null_instead_of_resurrecting_ids() {
        let base_schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Team").unwrap(),
            vec![
                text_field("name"),
                FieldDefinition::new(
                    FieldName::new("members").unwrap(),
                    FieldType::Relation {
                        target: SchemaName::new("Person").unwrap(),
                        cardinality: Cardinality::Many,
                    },
                ),
            ],
            vec![],
        )
        .unwrap();
        let steps = vec![
            MigrationStep::RemoveRelation {
                name: FieldName::new("members").unwrap(),
            },
            MigrationStep::AddRelation {
                name: FieldName::new("members").unwrap(),
                target: SchemaName::new("Person").unwrap(),
                cardinality: Cardinality::Many,
            },
        ];
        let TablePlan::RebuildTable { projections, .. } = TableSpec::apply_steps(
            &base_schema.name,
            Some(TableSpec::from_schema(&base_schema)),
            &steps,
        )
        .unwrap() else {
            panic!("expected rebuild plan");
        };
        assert_eq!(
            projections
                .iter()
                .find(|p| p.target_column == "members")
                .unwrap()
                .source_sql,
            "NULL"
        );
    }

    #[test]
    fn pure_index_and_unique_steps_stay_in_place() {
        let base_schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Contact").unwrap(),
            vec![text_field("email")],
            vec![],
        )
        .unwrap();
        let steps = vec![
            MigrationStep::AddIndex {
                field: FieldName::new("email").unwrap(),
            },
            MigrationStep::AddUnique {
                field: FieldName::new("email").unwrap(),
                per_tenant: true,
            },
        ];
        let TablePlan::InPlace(stmts) = TableSpec::apply_steps(
            &base_schema.name,
            Some(TableSpec::from_schema(&base_schema)),
            &steps,
        )
        .unwrap() else {
            panic!("expected in-place plan");
        };
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("CREATE INDEX IF NOT EXISTS \"idx_Contact_email\""));
        assert!(stmts[1].contains("CREATE UNIQUE INDEX IF NOT EXISTS \"uq_Contact_email\""));
        assert!(stmts[1].contains("\"_tenant\", \"email\""));
    }

    #[test]
    fn datetime_default_and_field_type_mapping() {
        assert_eq!(
            default_value_to_sql(
                &DefaultValue::String("2026-01-01T02:00:00+02:00".into()),
                &FieldType::DateTime,
            )
            .unwrap(),
            "'2026-01-01T00:00:00.000000000Z'"
        );
        for (ft, expected) in [
            (FieldType::Text(TextConstraints::unconstrained()), "TEXT"),
            (FieldType::RichText, "TEXT"),
            (
                FieldType::Integer(IntegerConstraints::unconstrained()),
                "INTEGER",
            ),
            (FieldType::Float(FloatConstraints::unconstrained()), "REAL"),
            (FieldType::Boolean, "INTEGER"),
            (FieldType::DateTime, "TEXT"),
            (FieldType::Duration, "INTEGER"),
            (FieldType::Bytes(BytesConstraints::unconstrained()), "BLOB"),
            (FieldType::Json, "TEXT"),
        ] {
            assert_eq!(field_type_to_sqlite(&ft), expected);
        }
    }
}
