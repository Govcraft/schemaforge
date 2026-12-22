use std::fmt;
use std::str::FromStr;

use tracing::instrument;

use mti::prelude::{MagicTypeId, MagicTypeIdExt, V7};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::types::{
    Annotation, Cardinality, DefaultValue, DynamicValue, FieldDefinition, FieldModifier, FieldName,
    FieldType, SchemaId, SchemaName,
};

// ---------------------------------------------------------------------------
// MigrationId
// ---------------------------------------------------------------------------

const MIGRATION_PREFIX: &str = "migration";

/// A TypeID-based identifier with prefix "migration".
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MigrationId(MagicTypeId);

impl MigrationId {
    /// Generates a new random `MigrationId` using UUIDv7.
    pub fn new() -> Self {
        Self(MIGRATION_PREFIX.create_type_id::<V7>())
    }

    /// Parses a `MigrationId` from its string representation, validating the "migration" prefix.
    pub fn parse(s: &str) -> Result<Self, MigrationError> {
        let id = MagicTypeId::from_str(s)
            .map_err(|e| MigrationError::InvalidMigrationId(format!("{e}")))?;
        if id.prefix().as_str() != MIGRATION_PREFIX {
            return Err(MigrationError::InvalidMigrationId(format!(
                "expected prefix '{MIGRATION_PREFIX}', got '{}'",
                id.prefix().as_str()
            )));
        }
        Ok(Self(id))
    }

    /// Returns the string representation of this id.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Default for MigrationId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for MigrationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Serialize for MigrationId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for MigrationId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// MigrationSafety
// ---------------------------------------------------------------------------

/// Classification of how safe a migration step is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MigrationSafety {
    /// The step is safe and can be applied automatically.
    Safe,
    /// Informational review warning (e.g. a new constraint on existing data).
    /// Does not require approval; only destructive changes are gated.
    /// The Rust variant name is retained for source compatibility.
    #[serde(rename = "Review", alias = "RequiresConfirmation")]
    RequiresConfirmation,
    /// The step is destructive and may cause data loss (e.g. dropping a field or schema).
    Destructive,
}

impl fmt::Display for MigrationSafety {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Safe => write!(f, "safe"),
            Self::RequiresConfirmation => write!(f, "review"),
            Self::Destructive => write!(f, "destructive"),
        }
    }
}

// ---------------------------------------------------------------------------
// ValueTransform
// ---------------------------------------------------------------------------

/// Describes how to convert existing field values when a field type changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transform")]
#[non_exhaustive]
pub enum ValueTransform {
    /// No conversion needed (compatible types).
    Identity,
    /// Convert integer to float.
    IntegerToFloat,
    /// Convert float to integer (truncation).
    FloatToInteger,
    /// Convert any scalar to its text representation.
    ToString,
    /// Set all existing values to a specific default.
    SetDefault { value: DefaultValue },
    /// Set only the listed removed enum variants to null.
    NullRemovedEnumVariants { variants: Vec<String> },
    /// Set all existing values to null.
    SetNull,
}

impl fmt::Display for ValueTransform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Identity => write!(f, "identity"),
            Self::IntegerToFloat => write!(f, "integer_to_float"),
            Self::FloatToInteger => write!(f, "float_to_integer"),
            Self::ToString => write!(f, "to_string"),
            Self::SetDefault { value } => write!(f, "set_default({value})"),
            Self::NullRemovedEnumVariants { variants } => {
                write!(f, "null_removed_enum_variants({})", variants.join(", "))
            }
            Self::SetNull => write!(f, "set_null"),
        }
    }
}

// ---------------------------------------------------------------------------
// MigrationStep
// ---------------------------------------------------------------------------

/// A single, atomic migration operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "step")]
#[non_exhaustive]
pub enum MigrationStep {
    /// Create a new schema table.
    ///
    /// `tenanted` is `true` when the schema carries a `@tenant(...)`
    /// annotation. Backends use this flag to emit the per-table `_tenant`
    /// column and supporting index as part of the `CreateSchema` step so
    /// any follow-on `AddUnique { per_tenant: true }` step in the same
    /// plan has the column it needs to reference. Without this flag the
    /// `_tenant` column would be missing on first apply and any
    /// `per_tenant` unique constraint would fail with
    /// `column "_tenant" does not exist`.
    CreateSchema {
        name: SchemaName,
        fields: Vec<FieldDefinition>,
        tenanted: bool,
    },
    /// Drop an entire schema table.
    DropSchema { name: SchemaName },
    /// Add a new field to an existing schema.
    AddField { field: FieldDefinition },
    /// Remove a field from an existing schema.
    RemoveField { name: FieldName },
    /// Rename a field.
    RenameField {
        old_name: FieldName,
        new_name: FieldName,
    },
    /// Change a field's type, with an optional value transform.
    ChangeType {
        name: FieldName,
        old_type: FieldType,
        new_type: FieldType,
        transform: ValueTransform,
    },
    /// Add an index on a field.
    AddIndex { field: FieldName },
    /// Remove an index from a field.
    RemoveIndex { field: FieldName },
    /// Add a unique constraint on a field. When `per_tenant` is true the
    /// constraint is scoped to `(_tenant, field)`; otherwise it is a global
    /// per-table uniqueness constraint on `(field)`.
    AddUnique { field: FieldName, per_tenant: bool },
    /// Remove a unique constraint from a field. The `per_tenant` flag
    /// must match the one used when the constraint was added so backends
    /// can target the right object (different DDL names/shapes are used
    /// for per-tenant vs global constraints).
    RemoveUnique { field: FieldName, per_tenant: bool },
    /// Add a relation field.
    AddRelation {
        name: FieldName,
        target: SchemaName,
        cardinality: Cardinality,
    },
    /// Remove a relation field.
    RemoveRelation { name: FieldName },
    /// Backfill a newly required field with a default value.
    BackfillRequired {
        field: FieldName,
        default_value: DynamicValue,
    },
    /// Add a required modifier to an existing field.
    AddRequired { field: FieldName },
    /// Remove a required modifier from an existing field.
    RemoveRequired { field: FieldName },
    /// Set or change a default value for a field.
    SetDefault {
        field: FieldName,
        value: DefaultValue,
    },
    /// Remove a default value from a field.
    RemoveDefault { field: FieldName },
    /// Declare a new `@hook(event)` annotation on this schema. Hook
    /// changes are metadata-only — no on-disk migration is required;
    /// the operator must regenerate any hook service scaffold so the
    /// proto interface picks up the new event.
    AddHook {
        event: crate::types::HookEvent,
        intent: String,
    },
    /// Remove a previously-declared `@hook(event)` annotation. Same
    /// metadata-only semantics as `AddHook`.
    RemoveHook { event: crate::types::HookEvent },
    /// Change the intent string of an existing `@hook(event)`. The wire
    /// signature is unchanged, but the scaffolded prompt files (and any
    /// auto-generated documentation) need refreshing.
    ChangeHookIntent {
        event: crate::types::HookEvent,
        old_intent: String,
        new_intent: String,
    },
}

impl MigrationStep {
    /// Classify the safety level of this migration step.
    pub fn safety(&self) -> MigrationSafety {
        match self {
            Self::ChangeType {
                transform:
                    ValueTransform::SetNull
                    | ValueTransform::SetDefault { .. }
                    | ValueTransform::NullRemovedEnumVariants { .. }
                    | ValueTransform::FloatToInteger
                    | ValueTransform::IntegerToFloat,
                ..
            } => MigrationSafety::Destructive,
            Self::ChangeType {
                old_type,
                new_type,
                transform: ValueTransform::Identity,
                ..
            } => {
                if is_constraint_non_tightening(old_type, new_type) {
                    MigrationSafety::Safe
                } else if matches!(
                    (old_type, new_type),
                    (FieldType::Integer(_), FieldType::Integer(_))
                        | (FieldType::Float(_), FieldType::Float(_))
                        | (FieldType::Bytes(_), FieldType::Bytes(_))
                ) || matches!(
                    (old_type, new_type),
                    (FieldType::File(old_c), FieldType::File(new_c))
                        if old_c.bucket == new_c.bucket
                ) {
                    MigrationSafety::RequiresConfirmation
                } else {
                    // Narrowing text max_length silently truncates on PostgreSQL
                    // (`USING col::VARCHAR(N)`), changing File buckets breaks
                    // existing storage references, and tightening JSON container
                    // inner constraints is not DB-enforced on existing rows.
                    MigrationSafety::Destructive
                }
            }
            Self::ChangeType {
                new_type:
                    FieldType::Text(crate::types::TextConstraints {
                        max_length: Some(_),
                    }),
                transform: ValueTransform::ToString,
                ..
            } => MigrationSafety::Destructive,
            Self::CreateSchema { .. }
            | Self::AddField { .. }
            | Self::AddIndex { .. }
            | Self::AddRelation { .. }
            | Self::RemoveIndex { .. }
            | Self::RemoveRequired { .. }
            | Self::RemoveUnique { .. }
            | Self::SetDefault { .. }
            | Self::RemoveDefault { .. }
            | Self::AddHook { .. }
            | Self::RemoveHook { .. }
            | Self::ChangeHookIntent { .. } => MigrationSafety::Safe,

            Self::RenameField { .. }
            | Self::ChangeType { .. }
            | Self::BackfillRequired { .. }
            | Self::AddRequired { .. }
            | Self::AddUnique { .. } => MigrationSafety::RequiresConfirmation,

            Self::DropSchema { .. } | Self::RemoveField { .. } | Self::RemoveRelation { .. } => {
                MigrationSafety::Destructive
            }
        }
    }
}

impl fmt::Display for MigrationStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateSchema {
                name,
                fields,
                tenanted,
            } => {
                write!(
                    f,
                    "CREATE schema '{name}' with {} fields{}",
                    fields.len(),
                    if *tenanted { " (tenanted)" } else { "" }
                )
            }
            Self::DropSchema { name } => write!(f, "DROP schema '{name}'"),
            Self::AddField { field } => {
                write!(f, "ADD field '{}'", field.name)
            }
            Self::RemoveField { name } => write!(f, "REMOVE field '{name}'"),
            Self::RenameField { old_name, new_name } => {
                write!(f, "RENAME field '{old_name}' to '{new_name}'")
            }
            Self::ChangeType {
                name,
                old_type,
                new_type,
                transform,
            } => {
                write!(
                    f,
                    "CHANGE TYPE of '{name}' from {old_type} to {new_type} via {transform}"
                )
            }
            Self::AddIndex { field } => write!(f, "ADD INDEX on '{field}'"),
            Self::RemoveIndex { field } => write!(f, "REMOVE INDEX on '{field}'"),
            Self::AddUnique { field, per_tenant } => write!(
                f,
                "ADD UNIQUE on '{field}'{}",
                if *per_tenant { " (per-tenant)" } else { "" }
            ),
            Self::RemoveUnique { field, per_tenant } => write!(
                f,
                "REMOVE UNIQUE on '{field}'{}",
                if *per_tenant { " (per-tenant)" } else { "" }
            ),
            Self::AddRelation {
                name,
                target,
                cardinality,
            } => {
                write!(f, "ADD RELATION '{name}' -> {target} ({cardinality})")
            }
            Self::RemoveRelation { name } => write!(f, "REMOVE RELATION '{name}'"),
            Self::BackfillRequired {
                field,
                default_value,
            } => {
                write!(f, "BACKFILL '{field}' with {default_value}")
            }
            Self::AddRequired { field } => write!(f, "ADD REQUIRED on '{field}'"),
            Self::RemoveRequired { field } => write!(f, "REMOVE REQUIRED on '{field}'"),
            Self::SetDefault { field, value } => {
                write!(f, "SET DEFAULT on '{field}' to {value}")
            }
            Self::RemoveDefault { field } => write!(f, "REMOVE DEFAULT on '{field}'"),
            Self::AddHook { event, intent } => {
                write!(f, "ADD HOOK {} \"{intent}\"", event.as_str())
            }
            Self::RemoveHook { event } => {
                write!(f, "REMOVE HOOK {}", event.as_str())
            }
            Self::ChangeHookIntent {
                event, new_intent, ..
            } => {
                write!(
                    f,
                    "CHANGE HOOK INTENT {} -> \"{new_intent}\"",
                    event.as_str()
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// MigrationPlan
// ---------------------------------------------------------------------------

/// A complete migration plan: an ordered list of steps with metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationPlan {
    /// Unique identifier for this migration.
    pub id: MigrationId,
    /// The schema this migration applies to.
    pub schema_id: SchemaId,
    /// The target schema name.
    pub schema_name: SchemaName,
    /// Ordered list of migration steps.
    pub steps: Vec<MigrationStep>,
}

impl MigrationPlan {
    /// Creates a new migration plan.
    pub fn new(schema_id: SchemaId, schema_name: SchemaName, steps: Vec<MigrationStep>) -> Self {
        Self {
            id: MigrationId::new(),
            schema_id,
            schema_name,
            steps,
        }
    }

    /// Returns the overall safety classification of the entire plan.
    /// The plan is as safe as its least safe step.
    pub fn overall_safety(&self) -> MigrationSafety {
        let mut worst = MigrationSafety::Safe;
        for step in &self.steps {
            let s = self.step_safety(step);
            worst = match (worst, s) {
                (MigrationSafety::Destructive, _) | (_, MigrationSafety::Destructive) => {
                    MigrationSafety::Destructive
                }
                (MigrationSafety::RequiresConfirmation, _)
                | (_, MigrationSafety::RequiresConfirmation) => {
                    MigrationSafety::RequiresConfirmation
                }
                _ => MigrationSafety::Safe,
            };
        }
        worst
    }

    /// Classify a step in its plan context. Constraints on a newly created
    /// table cannot conflict with existing data and are safe.
    pub fn step_safety(&self, step: &MigrationStep) -> MigrationSafety {
        if matches!(self.steps.first(), Some(MigrationStep::CreateSchema { .. }))
            && matches!(step, MigrationStep::AddUnique { .. })
        {
            MigrationSafety::Safe
        } else {
            step.safety()
        }
    }

    /// Returns true if the plan has no steps.
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// Returns the number of steps.
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    /// Returns true if all steps are safe.
    pub fn is_safe(&self) -> bool {
        self.overall_safety() == MigrationSafety::Safe
    }

    /// Returns true if any step is destructive.
    pub fn has_destructive_steps(&self) -> bool {
        self.steps
            .iter()
            .any(|s| s.safety() == MigrationSafety::Destructive)
    }
}

impl fmt::Display for MigrationPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Migration plan for '{}' ({} steps, {})",
            self.schema_name,
            self.steps.len(),
            self.overall_safety()
        )?;
        for (i, step) in self.steps.iter().enumerate() {
            writeln!(f, "  {}. {} [{}]", i + 1, step, self.step_safety(step))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// DiffEngine
// ---------------------------------------------------------------------------

/// Pure function module for computing schema diffs.
pub struct DiffEngine;

impl DiffEngine {
    /// Plan an existing schema update, rejecting transitions that need manual migration.
    /// Production callers should use this checked entry point before any DDL or metadata write.
    pub fn plan_update(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
    ) -> Result<MigrationPlan, MigrationError> {
        Self::validate_transition(old, new)?;
        Ok(Self::diff(old, new))
    }

    /// Validate transitions that cannot safely be inferred from field differences.
    /// Tenant changes require a manual data backfill and constraint migration.
    pub fn validate_transition(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
    ) -> Result<(), MigrationError> {
        let tenancy = |schema: &crate::types::SchemaDefinition| {
            schema.annotations.iter().find_map(|annotation| {
                if let Annotation::Tenant(kind) = annotation {
                    Some(kind.clone())
                } else {
                    None
                }
            })
        };
        if tenancy(old) != tenancy(new) {
            return Err(MigrationError::ManualMigrationRequired { reason: format!("schema '{}': changing @tenant requires a manual migration of _tenant, tenant backfill, unique constraints, and stored schema metadata; automatic migration refused", new.name) });
        }
        let mut sources = std::collections::HashSet::new();
        for field in &new.fields {
            for annotation in &field.annotations {
                if let crate::types::FieldAnnotation::RenamedFrom { name } = annotation {
                    let source_exists = old.field(name.as_str()).is_some();
                    let target_exists = old.field(field.name.as_str()).is_some();
                    if name == &field.name
                        || !sources.insert(name)
                        || new.field(name.as_str()).is_some()
                        || (source_exists && target_exists)
                        || (!source_exists && !target_exists)
                    {
                        return Err(MigrationError::ManualMigrationRequired { reason: format!("invalid @renamed_from(\"{name}\") on '{}': source must identify one removed field and target one new field (or an already completed rename)", field.name) });
                    }
                }
            }
        }
        Self::validate_required_backfills(old, new)?;
        Ok(())
    }

    // Existing rows need a deterministic, type-compatible value before a new
    // NOT NULL constraint can be installed. CEL defaults run during writes,
    // not DDL; even constant CEL expressions require explicit manual backfill.
    fn validate_required_backfills(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
    ) -> Result<(), MigrationError> {
        for field in &new.fields {
            if !field.is_required() || field.is_derived() {
                continue;
            }
            let old_field = old.field(field.name.as_str()).or_else(|| {
                field.annotations.iter().find_map(|annotation| {
                    if let crate::types::FieldAnnotation::RenamedFrom { name } = annotation {
                        old.field(name.as_str())
                    } else {
                        None
                    }
                })
            });
            let needs_backfill =
                old_field.is_none_or(|previous| !previous.is_required() || previous.is_derived());
            if needs_backfill && Self::backfill_value(field).is_none() {
                return Err(MigrationError::RequiredFieldWithoutDefault {
                    field_name: field.name.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Resolve a type-compatible literal migration default, checking its constraints.
    ///
    /// Returns `None` when no supported literal is available. CEL default rules
    /// are deliberately not evaluated: they belong to the entity-write pipeline.
    /// Backends use this same conversion when backfilling newly added fields.
    pub fn backfill_value(field: &FieldDefinition) -> Option<DynamicValue> {
        let default = Self::extract_default(&field.modifiers)?;
        let value = match (&field.field_type, default) {
            (FieldType::Text(_) | FieldType::RichText, DefaultValue::String(value)) => {
                DynamicValue::Text(value.clone())
            }
            (FieldType::Enum(_), DefaultValue::String(value)) => DynamicValue::Enum(value.clone()),
            (FieldType::Integer(_), DefaultValue::Integer(value)) => DynamicValue::Integer(*value),
            (FieldType::Float(_), DefaultValue::Float(value)) => {
                let number = value.parse::<f64>().ok()?;
                if !number.is_finite() {
                    return None;
                }
                DynamicValue::Float(number)
            }
            (FieldType::Float(_), DefaultValue::Integer(value)) => {
                DynamicValue::Float(value.to_string().parse().ok()?)
            }
            (FieldType::DateTime, DefaultValue::String(value)) => {
                DynamicValue::DateTime(chrono::DateTime::parse_from_rfc3339(value).ok()?.to_utc())
            }
            (FieldType::Boolean, DefaultValue::Boolean(value)) => DynamicValue::Boolean(*value),
            _ => return None,
        };
        field.field_type.check_value(&value).ok()?;
        Some(value)
    }

    /// Compute an unchecked structural diff of two schema definitions.
    ///
    /// This compatibility API does not validate tenancy transitions or rename hints.
    /// Use [`Self::plan_update`] for executable migration plans.
    /// This is a pure function: no I/O, no side effects.
    #[instrument(skip(old, new), fields(old_schema = %old.name.as_str(), new_schema = %new.name.as_str()))]
    pub fn diff(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
    ) -> MigrationPlan {
        let renames: Vec<_> = new
            .fields
            .iter()
            .flat_map(|field| {
                field
                    .annotations
                    .iter()
                    .filter_map(|annotation| match annotation {
                        crate::types::FieldAnnotation::RenamedFrom { name }
                            if old.field(name.as_str()).is_some()
                                && old.field(field.name.as_str()).is_none() =>
                        {
                            Some((name.clone(), field.name.clone()))
                        }
                        _ => None,
                    })
            })
            .collect();
        Self::diff_with_renames(old, new, &renames)
    }

    /// Compare two schema definitions with explicit rename hints.
    ///
    /// Rename hints are `(old_name, new_name)` pairs. When a rename hint is
    /// provided and the old field exists, a `RenameField` step is emitted
    /// instead of `RemoveField` + `AddField`. If the type also changed,
    /// a `ChangeType` step is emitted for the new name.
    pub fn diff_with_renames(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
        renames: &[(FieldName, FieldName)],
    ) -> MigrationPlan {
        let mut steps = Vec::new();

        Self::diff_fields_with_renames(old, new, renames, &mut steps);
        Self::diff_modifiers_with_renames(old, new, renames, &mut steps);
        Self::diff_hooks(old, new, &mut steps);

        MigrationPlan::new(new.id.clone(), new.name.clone(), steps)
    }

    /// Compare the `@hook(...)` annotations between two schema versions
    /// and emit `AddHook` / `RemoveHook` / `ChangeHookIntent` steps. Hook
    /// changes are metadata-only — no on-disk migration is needed — but
    /// the operator must regenerate the hook scaffold to pick up the new
    /// proto interface.
    fn diff_hooks(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
        steps: &mut Vec<MigrationStep>,
    ) {
        use std::collections::BTreeMap;
        let mut old_map: BTreeMap<crate::types::HookEvent, &str> = BTreeMap::new();
        let mut new_map: BTreeMap<crate::types::HookEvent, &str> = BTreeMap::new();
        for a in &old.annotations {
            if let Annotation::Hook { event, intent } = a {
                old_map.insert(*event, intent);
            }
        }
        for a in &new.annotations {
            if let Annotation::Hook { event, intent } = a {
                new_map.insert(*event, intent);
            }
        }
        for (event, new_intent) in &new_map {
            match old_map.get(event) {
                None => steps.push(MigrationStep::AddHook {
                    event: *event,
                    intent: (*new_intent).to_string(),
                }),
                Some(old_intent) if old_intent != new_intent => {
                    steps.push(MigrationStep::ChangeHookIntent {
                        event: *event,
                        old_intent: (*old_intent).to_string(),
                        new_intent: (*new_intent).to_string(),
                    });
                }
                _ => {}
            }
        }
        for event in old_map.keys() {
            if !new_map.contains_key(event) {
                steps.push(MigrationStep::RemoveHook { event: *event });
            }
        }
    }

    /// Create a migration plan for a brand new schema (no old version).
    ///
    /// Derived fields (paired inverse collections) are excluded from the
    /// emitted `CreateSchema` step — they have no physical column.
    ///
    /// Unique constraints are emitted as follow-on `AddUnique` steps so
    /// backends can choose between a per-tenant composite index and a
    /// plain table-wide unique constraint based on the schema's tenancy.
    #[instrument(skip(schema), fields(schema = %schema.name.as_str()))]
    pub fn create_new(schema: &crate::types::SchemaDefinition) -> MigrationPlan {
        let fields: Vec<FieldDefinition> = schema
            .fields
            .iter()
            .filter(|f| !f.is_derived())
            .cloned()
            .collect();
        // Two different questions, deliberately answered by two different
        // predicates. `is_tenanted` decides whether the table gets a
        // `_tenant` column at all; `unique_scoped_by_tenant` decides whether
        // a unique constraint is keyed by that column. A `@tenant(root)`
        // schema answers yes to the first and no to the second: its rows are
        // the tenants, so uniqueness has to hold table-wide (#134).
        let tenanted = schema.is_tenanted();
        let per_tenant = schema.unique_scoped_by_tenant();
        let unique_fields: Vec<FieldName> = fields
            .iter()
            .filter(|f| f.is_unique())
            .map(|f| f.name.clone())
            .collect();
        let mut steps = vec![MigrationStep::CreateSchema {
            name: schema.name.clone(),
            fields,
            tenanted,
        }];
        for field in unique_fields {
            steps.push(MigrationStep::AddUnique { field, per_tenant });
        }
        MigrationPlan::new(schema.id.clone(), schema.name.clone(), steps)
    }

    /// Returns true if the schema has the `@system` annotation.
    pub fn is_system_schema(schema: &crate::types::SchemaDefinition) -> bool {
        schema
            .annotations
            .iter()
            .any(|a| matches!(a, Annotation::System))
    }

    /// Validates that a migration plan does not contain destructive operations on system schemas.
    ///
    /// Returns an error if any step would drop a system schema.
    pub fn validate_system_schema_protection(
        old: &crate::types::SchemaDefinition,
        plan: &MigrationPlan,
    ) -> Result<(), MigrationError> {
        if !Self::is_system_schema(old) {
            return Ok(());
        }
        for step in &plan.steps {
            if matches!(step, MigrationStep::DropSchema { .. }) {
                return Err(MigrationError::SystemSchemaProtected {
                    name: old.name.as_str().to_string(),
                });
            }
        }
        Ok(())
    }

    fn diff_fields_with_renames(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
        renames: &[(FieldName, FieldName)],
        steps: &mut Vec<MigrationStep>,
    ) {
        use std::collections::HashMap;

        // Build rename maps: old_name → new_name, new_name → old_name
        let rename_old_to_new: HashMap<&str, &FieldName> = renames
            .iter()
            .map(|(old_n, new_n)| (old_n.as_str(), new_n))
            .collect();
        let rename_new_to_old: HashMap<&str, &FieldName> = renames
            .iter()
            .map(|(old_n, new_n)| (new_n.as_str(), old_n))
            .collect();

        // Emit RenameField for valid rename pairs
        for (old_name, new_name) in renames {
            if let Some(old_field) = old.field(old_name.as_str()) {
                if let Some(new_field) = new.field(new_name.as_str()) {
                    if Self::diff_storage(
                        old_field,
                        new_field,
                        new.unique_scoped_by_tenant(),
                        steps,
                    ) {
                        continue;
                    }
                    // Neither version has a physical column to rename.
                    if old_field.is_derived() && new_field.is_derived() {
                        continue;
                    }
                }
                steps.push(MigrationStep::RenameField {
                    old_name: old_name.clone(),
                    new_name: new_name.clone(),
                });

                // If the type also changed, emit ChangeType using the new name
                if let Some(new_field) = new.field(new_name.as_str()) {
                    if old_field.field_type != new_field.field_type {
                        Self::emit_change_type_with_name(
                            new_name.clone(),
                            old_field,
                            new_field,
                            steps,
                        );
                    }
                }
            }
        }

        // Detect removed fields — skip rename sources
        for old_field in &old.fields {
            if rename_old_to_new.contains_key(old_field.name.as_str()) {
                continue;
            }
            if new.field(old_field.name.as_str()).is_none() {
                Self::emit_remove_field(old_field, steps);
            }
        }

        // Detect added fields — skip rename targets
        let per_tenant = new.unique_scoped_by_tenant();
        for new_field in &new.fields {
            if rename_new_to_old.contains_key(new_field.name.as_str()) {
                continue;
            }
            if old.field(new_field.name.as_str()).is_none() {
                Self::emit_add_field(new_field, per_tenant, steps);
            }
        }

        // Detect changed fields (same name, different type) — skip renamed fields
        for new_field in &new.fields {
            if rename_new_to_old.contains_key(new_field.name.as_str()) {
                continue; // already handled above
            }
            if let Some(old_field) = old.field(new_field.name.as_str()) {
                if Self::diff_storage(old_field, new_field, per_tenant, steps) {
                    continue;
                }
                if old_field.is_derived() && new_field.is_derived() {
                    continue;
                }
                if old_field.field_type != new_field.field_type {
                    Self::emit_change_type(old_field, new_field, steps);
                }
            }
        }
    }

    // Pairing can change because another schema changed, even when this
    // field's DSL type is identical. Explicitly remove the old storage so
    // every transition is destructive, visible and gated by all callers.
    fn diff_storage(
        old: &FieldDefinition,
        new: &FieldDefinition,
        per_tenant: bool,
        steps: &mut Vec<MigrationStep>,
    ) -> bool {
        if old.derived_from == new.derived_from
            && (!old.is_derived() || old.field_type == new.field_type)
        {
            return false;
        }
        steps.push(MigrationStep::RemoveRelation {
            name: old.name.clone(),
        });
        Self::emit_add_field(new, per_tenant, steps);
        true
    }

    fn diff_modifiers_with_renames(
        old: &crate::types::SchemaDefinition,
        new: &crate::types::SchemaDefinition,
        renames: &[(FieldName, FieldName)],
        steps: &mut Vec<MigrationStep>,
    ) {
        use std::collections::HashMap;

        let rename_new_to_old: HashMap<&str, &FieldName> = renames
            .iter()
            .map(|(old_n, new_n)| (new_n.as_str(), old_n))
            .collect();

        for new_field in &new.fields {
            // Derived inverse collections have no physical column, so
            // none of the modifier changes (required/indexed/default)
            // apply at the DDL layer.
            if new_field.is_derived() {
                continue;
            }
            // Find the corresponding old field: either by same name, or via rename
            let old_field = if let Some(old_name) = rename_new_to_old.get(new_field.name.as_str()) {
                old.field(old_name.as_str())
            } else {
                old.field(new_field.name.as_str())
            };

            if let Some(old_field) = old_field {
                if old_field.is_derived() {
                    continue; // newly created storage already carries its modifiers
                }
                // For renamed fields, we compare old type with new type
                // (type changes are handled in diff_fields_with_renames)
                // Modifier diffing uses the new field's name for step output
                Self::diff_field_modifiers(
                    old_field,
                    new_field,
                    new.unique_scoped_by_tenant(),
                    steps,
                );
            }
        }
    }

    fn diff_field_modifiers(
        old_field: &FieldDefinition,
        new_field: &FieldDefinition,
        per_tenant: bool,
        steps: &mut Vec<MigrationStep>,
    ) {
        let old_required = old_field.is_required();
        let new_required = new_field.is_required();
        let old_indexed = old_field.is_indexed();
        let new_indexed = new_field.is_indexed();
        let old_unique = old_field.is_unique();
        let new_unique = new_field.is_unique();
        let old_default = Self::extract_default(&old_field.modifiers);
        let new_default = Self::extract_default(&new_field.modifiers);

        // Required changes
        if !old_required && new_required {
            if let Some(default_value) = Self::backfill_value(new_field) {
                steps.push(MigrationStep::BackfillRequired {
                    field: new_field.name.clone(),
                    default_value,
                });
            }
            steps.push(MigrationStep::AddRequired {
                field: new_field.name.clone(),
            });
        } else if old_required && !new_required {
            steps.push(MigrationStep::RemoveRequired {
                field: new_field.name.clone(),
            });
        }

        // Index changes
        if !old_indexed && new_indexed {
            steps.push(MigrationStep::AddIndex {
                field: new_field.name.clone(),
            });
        } else if old_indexed && !new_indexed {
            steps.push(MigrationStep::RemoveIndex {
                field: new_field.name.clone(),
            });
        }

        // Unique changes
        if !old_unique && new_unique {
            steps.push(MigrationStep::AddUnique {
                field: new_field.name.clone(),
                per_tenant,
            });
        } else if old_unique && !new_unique {
            steps.push(MigrationStep::RemoveUnique {
                field: new_field.name.clone(),
                per_tenant,
            });
        }

        // Default value changes
        match (old_default, new_default) {
            (None, Some(val)) => {
                steps.push(MigrationStep::SetDefault {
                    field: new_field.name.clone(),
                    value: val.clone(),
                });
            }
            (Some(_), None) => {
                steps.push(MigrationStep::RemoveDefault {
                    field: new_field.name.clone(),
                });
            }
            (Some(old_val), Some(new_val)) if old_val != new_val => {
                steps.push(MigrationStep::SetDefault {
                    field: new_field.name.clone(),
                    value: new_val.clone(),
                });
            }
            _ => {}
        }
    }

    fn extract_default(modifiers: &[FieldModifier]) -> Option<&DefaultValue> {
        modifiers.iter().find_map(|m| {
            if let FieldModifier::Default { value } = m {
                Some(value)
            } else {
                None
            }
        })
    }

    fn emit_remove_field(field: &FieldDefinition, steps: &mut Vec<MigrationStep>) {
        // Derived inverse collections never had a physical column, so
        // removing them from the schema is a no-op at the DDL layer.
        if field.is_derived() {
            return;
        }
        if matches!(field.field_type, FieldType::Relation { .. }) {
            steps.push(MigrationStep::RemoveRelation {
                name: field.name.clone(),
            });
        } else {
            steps.push(MigrationStep::RemoveField {
                name: field.name.clone(),
            });
        }
    }

    fn emit_add_field(field: &FieldDefinition, per_tenant: bool, steps: &mut Vec<MigrationStep>) {
        // Derived inverse collections are resolved at read time — no
        // column is created, so we emit no migration step.
        if field.is_derived() {
            return;
        }
        if let FieldType::Relation {
            target,
            cardinality,
        } = &field.field_type
        {
            steps.push(MigrationStep::AddRelation {
                name: field.name.clone(),
                target: target.clone(),
                cardinality: *cardinality,
            });
        } else {
            steps.push(MigrationStep::AddField {
                field: field.clone(),
            });
        }
        // Unique constraint is emitted as a follow-on step so the backend
        // can pick the right per-tenant vs global DDL shape.
        if field.is_unique() {
            steps.push(MigrationStep::AddUnique {
                field: field.name.clone(),
                per_tenant,
            });
        }
    }

    fn emit_change_type(
        old_field: &FieldDefinition,
        new_field: &FieldDefinition,
        steps: &mut Vec<MigrationStep>,
    ) {
        Self::emit_change_type_with_name(new_field.name.clone(), old_field, new_field, steps);
    }

    fn emit_change_type_with_name(
        name: FieldName,
        old_field: &FieldDefinition,
        new_field: &FieldDefinition,
        steps: &mut Vec<MigrationStep>,
    ) {
        let transform = Self::infer_transform(&old_field.field_type, &new_field.field_type);
        steps.push(MigrationStep::ChangeType {
            name,
            old_type: old_field.field_type.clone(),
            new_type: new_field.field_type.clone(),
            transform,
        });
    }

    fn infer_transform(old: &FieldType, new: &FieldType) -> ValueTransform {
        match (old, new) {
            (FieldType::Enum(old), FieldType::Enum(new)) => {
                let removed: Vec<String> = old
                    .iter()
                    .filter(|variant| !new.as_slice().contains(variant))
                    .cloned()
                    .collect();
                if removed.is_empty() {
                    ValueTransform::Identity
                } else {
                    ValueTransform::NullRemovedEnumVariants { variants: removed }
                }
            }
            (FieldType::Integer(_), FieldType::Integer(_))
            | (FieldType::Float(_), FieldType::Float(_))
            | (FieldType::Bytes(_), FieldType::Bytes(_))
            | (
                FieldType::Text(_) | FieldType::RichText,
                FieldType::Text(_) | FieldType::RichText,
            )
            | (FieldType::Boolean, FieldType::Boolean)
            | (FieldType::DateTime, FieldType::DateTime)
            | (FieldType::Duration, FieldType::Duration)
            | (FieldType::Json, FieldType::Json) => ValueTransform::Identity,
            // FileAttachment does not persist the bucket name; switching buckets
            // invalidates existing file references and requires a destructive migration.
            (FieldType::File(old_c), FieldType::File(new_c)) if old_c.bucket == new_c.bucket => {
                ValueTransform::Identity
            }
            // JSON containers (Array, Map, Composite) only preserve existing values
            // as Identity when constraints are non-tightening; inner-constraint
            // tightening is not DB-validated on existing rows and stays destructive.
            (FieldType::Array(_), FieldType::Array(_))
            | (FieldType::Map { .. }, FieldType::Map { .. })
            | (FieldType::Composite(_), FieldType::Composite(_))
                if is_constraint_non_tightening(old, new) =>
            {
                ValueTransform::Identity
            }
            (FieldType::Integer(_), FieldType::Float(_)) => ValueTransform::IntegerToFloat,
            (FieldType::Float(_), FieldType::Integer(_)) => ValueTransform::FloatToInteger,
            (_, FieldType::Text(_)) => ValueTransform::ToString,
            _ => ValueTransform::SetNull,
        }
    }
}

/// Returns `true` when an `Identity` type/constraint transition never tightens
/// any constraint relative to `old` (every value valid under `old` remains
/// valid under `new`).
fn is_constraint_non_tightening(old: &FieldType, new: &FieldType) -> bool {
    if old == new {
        return true;
    }
    match (old, new) {
        (FieldType::Integer(old_c), FieldType::Integer(new_c)) => {
            let min_ok = match (old_c.min, new_c.min) {
                (_, None) => true,
                (Some(o), Some(n)) => n <= o,
                (None, Some(_)) => false,
            };
            let max_ok = match (old_c.max, new_c.max) {
                (_, None) => true,
                (Some(o), Some(n)) => n >= o,
                (None, Some(_)) => false,
            };
            min_ok && max_ok
        }
        (FieldType::Float(old_c), FieldType::Float(new_c)) => {
            match (old_c.precision, new_c.precision) {
                (_, None) => true,
                (Some(o), Some(n)) => n >= o,
                (None, Some(_)) => false,
            }
        }
        (FieldType::Text(_) | FieldType::RichText, FieldType::Text(_) | FieldType::RichText) => {
            let old_max = match old {
                FieldType::Text(c) => c.max_length,
                _ => None,
            };
            let new_max = match new {
                FieldType::Text(c) => c.max_length,
                _ => None,
            };
            match (old_max, new_max) {
                (_, None) => true,
                (Some(o), Some(n)) => n >= o,
                (None, Some(_)) => false,
            }
        }
        (FieldType::Bytes(old_c), FieldType::Bytes(new_c)) => {
            match (old_c.max_size, new_c.max_size) {
                (_, None) => true,
                (Some(o), Some(n)) => n >= o,
                (None, Some(_)) => false,
            }
        }
        (FieldType::File(old_c), FieldType::File(new_c)) => {
            let mime_ok = if new_c.mime_allowlist.is_empty() {
                true
            } else if old_c.mime_allowlist.is_empty() {
                false
            } else {
                old_c.mime_allowlist.iter().all(|old_pat| {
                    new_c
                        .mime_allowlist
                        .iter()
                        .any(|new_pat| mime_covers(new_pat, old_pat))
                })
            };
            old_c.bucket == new_c.bucket
                && old_c.access == new_c.access
                && new_c.max_size_bytes >= old_c.max_size_bytes
                && mime_ok
        }
        (FieldType::Enum(old_v), FieldType::Enum(new_v)) => {
            old_v.iter().all(|v| new_v.as_slice().contains(v))
        }
        (FieldType::Array(old_inner), FieldType::Array(new_inner)) => {
            is_constraint_non_tightening(old_inner, new_inner)
        }
        (
            FieldType::Map {
                key: old_k,
                value: old_v,
            },
            FieldType::Map {
                key: new_k,
                value: new_v,
            },
        ) => {
            is_constraint_non_tightening(old_k, new_k) && is_constraint_non_tightening(old_v, new_v)
        }
        (FieldType::Composite(old_fields), FieldType::Composite(new_fields)) => {
            let existing_ok = old_fields.iter().all(|old_f| {
                new_fields
                    .iter()
                    .find(|new_f| new_f.name == old_f.name)
                    .is_some_and(|new_f| {
                        is_constraint_non_tightening(&old_f.field_type, &new_f.field_type)
                            && (old_f.is_required() || !new_f.is_required())
                    })
            });
            let added_optional = new_fields.iter().all(|new_f| {
                old_fields.iter().any(|old_f| old_f.name == new_f.name) || !new_f.is_required()
            });
            existing_ok && added_optional
        }
        (FieldType::Boolean, FieldType::Boolean)
        | (FieldType::DateTime, FieldType::DateTime)
        | (FieldType::Duration, FieldType::Duration)
        | (FieldType::Json, FieldType::Json) => true,
        _ => false,
    }
}

fn mime_covers(wider: &crate::types::MimePattern, narrower: &crate::types::MimePattern) -> bool {
    use crate::types::MimePattern;
    match (wider, narrower) {
        (MimePattern::Exact(w), MimePattern::Exact(n)) => w.eq_ignore_ascii_case(n),
        (MimePattern::Family(wf), MimePattern::Family(nf)) => wf.eq_ignore_ascii_case(nf),
        (MimePattern::Family(wf), MimePattern::Exact(n)) => n
            .split_once('/')
            .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(wf)),
        (MimePattern::Exact(_), MimePattern::Family(_)) => false,
    }
}

// ---------------------------------------------------------------------------
// MigrationError
// ---------------------------------------------------------------------------

/// Errors that occur during migration planning or execution.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrationError {
    /// This transition requires an explicit manual migration.
    ManualMigrationRequired { reason: String },
    /// The migration ID string could not be parsed.
    InvalidMigrationId(String),
    /// Attempted to apply a destructive migration without confirmation.
    DestructiveWithoutConfirmation { step_description: String },
    /// A required field was added without a default value for backfill.
    RequiredFieldWithoutDefault { field_name: String },
    /// Type conversion is not supported between the given types.
    UnsupportedTypeConversion {
        field_name: String,
        from_type: String,
        to_type: String,
    },
    /// The migration plan is empty (no steps to apply).
    EmptyMigrationPlan,
    /// Cannot drop a system schema.
    SystemSchemaProtected { name: String },
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManualMigrationRequired { reason } => write!(f, "{reason}"),
            Self::InvalidMigrationId(s) => {
                write!(f, "invalid migration id: {s}")
            }
            Self::DestructiveWithoutConfirmation { step_description } => {
                write!(
                    f,
                    "destructive migration step requires confirmation: {step_description}"
                )
            }
            Self::RequiredFieldWithoutDefault { field_name } => {
                write!(
                    f,
                    "required field '{field_name}' needs a usable literal default(...) for existing-row backfill; CEL @default expressions are not evaluated during migration. Add the field as optional, backfill existing rows manually, then install the required constraint and schema metadata manually"
                )
            }
            Self::UnsupportedTypeConversion {
                field_name,
                from_type,
                to_type,
            } => {
                write!(
                    f,
                    "unsupported type conversion for field '{field_name}': {from_type} -> {to_type}"
                )
            }
            Self::EmptyMigrationPlan => {
                write!(f, "migration plan has no steps to apply")
            }
            Self::SystemSchemaProtected { name } => {
                write!(
                    f,
                    "cannot drop system schema '{name}': system schemas are protected from destructive operations"
                )
            }
        }
    }
}

impl std::error::Error for MigrationError {}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        EnumVariants, FloatConstraints, IntegerConstraints, SchemaDefinition, TextConstraints,
    };

    // -- MigrationId tests --

    #[test]
    fn unique_constraints_are_safe_only_when_creating_a_new_table() {
        let step = MigrationStep::AddUnique {
            field: FieldName::new("code").unwrap(),
            per_tenant: false,
        };
        let mut plan = MigrationPlan::new(
            SchemaId::new(),
            SchemaName::new("Note").unwrap(),
            vec![step.clone()],
        );
        assert_eq!(plan.overall_safety(), MigrationSafety::RequiresConfirmation);
        assert_eq!(plan.overall_safety().to_string(), "review");
        plan.steps.insert(
            0,
            MigrationStep::CreateSchema {
                name: plan.schema_name.clone(),
                fields: vec![],
                tenanted: false,
            },
        );
        assert_eq!(plan.overall_safety(), MigrationSafety::Safe);
        assert_eq!(plan.step_safety(&step), MigrationSafety::Safe);
        assert_eq!(
            serde_json::from_str::<MigrationSafety>("\"RequiresConfirmation\"").unwrap(),
            MigrationSafety::RequiresConfirmation
        );
        assert_eq!(
            serde_json::to_string(&MigrationSafety::RequiresConfirmation).unwrap(),
            "\"Review\""
        );
    }

    #[test]
    fn migration_id_has_correct_prefix() {
        let id = MigrationId::new();
        assert!(
            id.as_str().starts_with("migration_"),
            "expected 'migration_' prefix, got: {}",
            id
        );
    }

    #[test]
    fn migration_id_parse_roundtrip() {
        let id = MigrationId::new();
        let parsed = MigrationId::parse(id.as_str()).unwrap();
        assert_eq!(id, parsed);
    }

    #[test]
    fn migration_id_parse_wrong_prefix() {
        let wrong = "entity_01h455vb4pex5vsknk084sn02q";
        assert!(MigrationId::parse(wrong).is_err());
    }

    #[test]
    fn migration_id_display_matches_as_str() {
        let id = MigrationId::new();
        assert_eq!(id.to_string(), id.as_str());
    }

    #[test]
    fn migration_id_serde_roundtrip() {
        let id = MigrationId::new();
        let json = serde_json::to_string(&id).unwrap();
        let back: MigrationId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
    }

    // -- MigrationSafety tests --

    #[test]
    fn safety_display() {
        assert_eq!(MigrationSafety::Safe.to_string(), "safe");
        assert_eq!(MigrationSafety::RequiresConfirmation.to_string(), "review");
        assert_eq!(MigrationSafety::Destructive.to_string(), "destructive");
    }

    #[test]
    fn safety_serde_roundtrip() {
        for s in [
            MigrationSafety::Safe,
            MigrationSafety::RequiresConfirmation,
            MigrationSafety::Destructive,
        ] {
            let json = serde_json::to_string(&s).unwrap();
            let back: MigrationSafety = serde_json::from_str(&json).unwrap();
            assert_eq!(s, back);
        }
    }

    // -- ValueTransform tests --

    #[test]
    fn enum_changes_preserve_valid_variants() {
        let variants = |values: &[&str]| {
            FieldType::Enum(
                crate::types::EnumVariants::new(values.iter().map(|s| (*s).to_owned()).collect())
                    .unwrap(),
            )
        };
        let old = variants(&["pending", "live"]);
        for new in [
            variants(&["pending", "live", "blocked"]),
            variants(&["live", "pending"]),
        ] {
            assert_eq!(
                DiffEngine::infer_transform(&old, &new),
                ValueTransform::Identity
            );
        }
        let transform = DiffEngine::infer_transform(&old, &variants(&["live", "blocked"]));
        assert_eq!(
            transform,
            ValueTransform::NullRemovedEnumVariants {
                variants: vec!["pending".into()]
            }
        );
        assert_eq!(
            serde_json::from_str::<ValueTransform>(&serde_json::to_string(&transform).unwrap())
                .unwrap(),
            transform
        );
    }

    #[test]
    fn constraint_widening_and_tightening_use_identity_and_accurate_safety() {
        use crate::types::{BytesConstraints, FileAccess, FileConstraints, MimePattern};

        let check = |old: FieldType, new: FieldType, expected_safety: MigrationSafety| {
            let transform = DiffEngine::infer_transform(&old, &new);
            assert_eq!(
                transform,
                ValueTransform::Identity,
                "expected Identity for {old:?} -> {new:?}"
            );
            let step = MigrationStep::ChangeType {
                name: FieldName::new("col").unwrap(),
                old_type: old.clone(),
                new_type: new.clone(),
                transform,
            };
            assert_eq!(
                step.safety(),
                expected_safety,
                "unexpected safety for {old:?} -> {new:?}"
            );
        };

        // Integer range widening (Safe) vs tightening (RequiresConfirmation)
        check(
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            FieldType::Integer(IntegerConstraints::with_range(0, 1000).unwrap()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            FieldType::Integer(IntegerConstraints::with_range(-50, 100).unwrap()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            FieldType::Integer(IntegerConstraints::unconstrained()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Integer(IntegerConstraints::with_range(0, 1000).unwrap()),
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            MigrationSafety::RequiresConfirmation,
        );
        check(
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            FieldType::Integer(IntegerConstraints::with_range(10, 100).unwrap()),
            MigrationSafety::RequiresConfirmation,
        );
        check(
            FieldType::Integer(IntegerConstraints::unconstrained()),
            FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            MigrationSafety::RequiresConfirmation,
        );

        // Text / RichText widening vs tightening
        check(
            FieldType::Text(TextConstraints::with_max_length(50)),
            FieldType::Text(TextConstraints::with_max_length(255)),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Text(TextConstraints::with_max_length(50)),
            FieldType::Text(TextConstraints::unconstrained()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Text(TextConstraints::with_max_length(50)),
            FieldType::RichText,
            MigrationSafety::Safe,
        );
        check(
            FieldType::RichText,
            FieldType::Text(TextConstraints::unconstrained()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Text(TextConstraints::with_max_length(255)),
            FieldType::Text(TextConstraints::with_max_length(50)),
            MigrationSafety::Destructive,
        );
        check(
            FieldType::Text(TextConstraints::unconstrained()),
            FieldType::Text(TextConstraints::with_max_length(50)),
            MigrationSafety::Destructive,
        );
        check(
            FieldType::RichText,
            FieldType::Text(TextConstraints::with_max_length(50)),
            MigrationSafety::Destructive,
        );
        // ToString into bounded Text also risks PostgreSQL VARCHAR(N) truncation
        let bounded_to_string = DiffEngine::diff(
            &make_schema(
                "T",
                vec![FieldDefinition::new(
                    FieldName::new("v").unwrap(),
                    FieldType::Integer(IntegerConstraints::unconstrained()),
                )],
            ),
            &make_schema(
                "T",
                vec![FieldDefinition::new(
                    FieldName::new("v").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(8)),
                )],
            ),
        );
        assert!(matches!(
            bounded_to_string.steps.as_slice(),
            [MigrationStep::ChangeType {
                transform: ValueTransform::ToString,
                ..
            }]
        ));
        assert_eq!(
            bounded_to_string.overall_safety(),
            MigrationSafety::Destructive
        );

        // Bytes max_size widening vs tightening
        check(
            FieldType::Bytes(BytesConstraints::with_max_size(100)),
            FieldType::Bytes(BytesConstraints::with_max_size(1000)),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Bytes(BytesConstraints::with_max_size(100)),
            FieldType::Bytes(BytesConstraints::unconstrained()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Bytes(BytesConstraints::with_max_size(1000)),
            FieldType::Bytes(BytesConstraints::with_max_size(100)),
            MigrationSafety::RequiresConfirmation,
        );
        check(
            FieldType::Bytes(BytesConstraints::unconstrained()),
            FieldType::Bytes(BytesConstraints::with_max_size(100)),
            MigrationSafety::RequiresConfirmation,
        );

        // File constraints: same-bucket size/MIME widening (Safe) vs same-bucket tightening
        // (RequiresConfirmation) vs bucket change (SetNull + Destructive)
        let pdf_file = FileConstraints {
            bucket: "docs".into(),
            max_size_bytes: 5 * 1024 * 1024,
            mime_allowlist: vec![MimePattern::Exact("image/png".into())],
            access: FileAccess::Presigned,
        };
        let wider_file = FileConstraints {
            bucket: "docs".into(),
            max_size_bytes: 25 * 1024 * 1024,
            mime_allowlist: vec![MimePattern::Family("image".into())],
            access: FileAccess::Presigned,
        };
        let smaller_file = FileConstraints {
            bucket: "docs".into(),
            max_size_bytes: 1024,
            mime_allowlist: vec![MimePattern::Exact("image/png".into())],
            access: FileAccess::Presigned,
        };
        let other_bucket = FileConstraints {
            bucket: "archive".into(),
            ..pdf_file.clone()
        };
        let check_destructive_set_null = |old_ft: FieldType, new_ft: FieldType| {
            let old = make_schema(
                "T",
                vec![FieldDefinition::new(FieldName::new("v").unwrap(), old_ft)],
            );
            let new = make_schema(
                "T",
                vec![FieldDefinition::new(FieldName::new("v").unwrap(), new_ft)],
            );
            let plan = DiffEngine::diff(&old, &new);
            assert_eq!(plan.steps.len(), 1);
            assert!(matches!(
                &plan.steps[0],
                MigrationStep::ChangeType {
                    transform: ValueTransform::SetNull,
                    ..
                }
            ));
            assert_eq!(plan.overall_safety(), MigrationSafety::Destructive);
        };
        check(
            FieldType::File(pdf_file.clone()),
            FieldType::File(wider_file.clone()),
            MigrationSafety::Safe,
        );
        check(
            FieldType::File(wider_file),
            FieldType::File(pdf_file.clone()),
            MigrationSafety::RequiresConfirmation,
        );
        check(
            FieldType::File(pdf_file.clone()),
            FieldType::File(smaller_file),
            MigrationSafety::RequiresConfirmation,
        );
        check_destructive_set_null(
            FieldType::File(pdf_file.clone()),
            FieldType::File(other_bucket.clone()),
        );
        // Even a hand-constructed Identity step changing bucket must stay Destructive
        assert_eq!(
            MigrationStep::ChangeType {
                name: FieldName::new("v").unwrap(),
                old_type: FieldType::File(pdf_file),
                new_type: FieldType::File(other_bucket),
                transform: ValueTransform::Identity,
            }
            .safety(),
            MigrationSafety::Destructive
        );

        // Array & Map recursive constraint transitions: widening is Identity + Safe,
        // tightening inner constraints (including Array<Text>) stays SetNull + Destructive
        check(
            FieldType::Array(Box::new(FieldType::Integer(
                IntegerConstraints::with_range(0, 100).unwrap(),
            ))),
            FieldType::Array(Box::new(FieldType::Integer(
                IntegerConstraints::with_range(0, 1000).unwrap(),
            ))),
            MigrationSafety::Safe,
        );
        check(
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::with_max_length(
                32,
            )))),
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::with_max_length(
                128,
            )))),
            MigrationSafety::Safe,
        );
        check_destructive_set_null(
            FieldType::Array(Box::new(FieldType::Integer(
                IntegerConstraints::with_range(0, 1000).unwrap(),
            ))),
            FieldType::Array(Box::new(FieldType::Integer(
                IntegerConstraints::with_range(0, 100).unwrap(),
            ))),
        );
        check_destructive_set_null(
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::with_max_length(
                128,
            )))),
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::with_max_length(
                32,
            )))),
        );
        check(
            FieldType::Map {
                key: Box::new(FieldType::Text(TextConstraints::with_max_length(32))),
                value: Box::new(FieldType::Integer(
                    IntegerConstraints::with_range(0, 10).unwrap(),
                )),
            },
            FieldType::Map {
                key: Box::new(FieldType::Text(TextConstraints::unconstrained())),
                value: Box::new(FieldType::Integer(IntegerConstraints::unconstrained())),
            },
            MigrationSafety::Safe,
        );
        check_destructive_set_null(
            FieldType::Map {
                key: Box::new(FieldType::Text(TextConstraints::unconstrained())),
                value: Box::new(FieldType::Integer(
                    IntegerConstraints::with_range(0, 100).unwrap(),
                )),
            },
            FieldType::Map {
                key: Box::new(FieldType::Text(TextConstraints::unconstrained())),
                value: Box::new(FieldType::Integer(
                    IntegerConstraints::with_range(0, 10).unwrap(),
                )),
            },
        );

        // Composite constraint widening + optional field addition (Safe) vs tightening / dropped field (Destructive)
        let comp_v1 = FieldType::Composite(vec![
            FieldDefinition::new(
                FieldName::new("age").unwrap(),
                FieldType::Integer(IntegerConstraints::with_range(0, 100).unwrap()),
            ),
            FieldDefinition::new(
                FieldName::new("owner").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("User").unwrap(),
                    cardinality: Cardinality::One,
                },
            ),
        ]);
        let comp_v2_wider = FieldType::Composite(vec![
            FieldDefinition::new(
                FieldName::new("age").unwrap(),
                FieldType::Integer(IntegerConstraints::with_range(0, 200).unwrap()),
            ),
            FieldDefinition::new(
                FieldName::new("owner").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("User").unwrap(),
                    cardinality: Cardinality::One,
                },
            ),
            FieldDefinition::new(
                FieldName::new("note").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            ),
        ]);
        let comp_v2_tighter = FieldType::Composite(vec![
            FieldDefinition::new(
                FieldName::new("age").unwrap(),
                FieldType::Integer(IntegerConstraints::with_range(0, 50).unwrap()),
            ),
            FieldDefinition::new(
                FieldName::new("owner").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("User").unwrap(),
                    cardinality: Cardinality::One,
                },
            ),
        ]);
        let comp_v2_dropped = FieldType::Composite(vec![FieldDefinition::new(
            FieldName::new("other").unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )]);
        check(comp_v1.clone(), comp_v2_wider, MigrationSafety::Safe);
        check_destructive_set_null(comp_v1.clone(), comp_v2_tighter);
        check_destructive_set_null(comp_v1, comp_v2_dropped);
    }

    #[test]
    fn value_transform_display() {
        assert_eq!(ValueTransform::Identity.to_string(), "identity");
        assert_eq!(
            ValueTransform::IntegerToFloat.to_string(),
            "integer_to_float"
        );
        assert_eq!(
            ValueTransform::FloatToInteger.to_string(),
            "float_to_integer"
        );
        assert_eq!(ValueTransform::ToString.to_string(), "to_string");
        assert_eq!(ValueTransform::SetNull.to_string(), "set_null");
        assert_eq!(
            ValueTransform::SetDefault {
                value: DefaultValue::Integer(0)
            }
            .to_string(),
            "set_default(0)"
        );
    }

    #[test]
    fn value_transform_serde_roundtrip() {
        let transforms = vec![
            ValueTransform::Identity,
            ValueTransform::IntegerToFloat,
            ValueTransform::FloatToInteger,
            ValueTransform::ToString,
            ValueTransform::SetNull,
            ValueTransform::SetDefault {
                value: DefaultValue::Boolean(true),
            },
        ];
        for t in transforms {
            let json = serde_json::to_string(&t).unwrap();
            let back: ValueTransform = serde_json::from_str(&json).unwrap();
            assert_eq!(t, back);
        }
    }

    // -- MigrationStep tests --

    #[test]
    fn step_safety_classification() {
        let safe_steps = vec![
            MigrationStep::CreateSchema {
                name: SchemaName::new("Test").unwrap(),
                fields: vec![make_field("name")],
                tenanted: false,
            },
            MigrationStep::AddField {
                field: make_field("email"),
            },
            MigrationStep::AddIndex {
                field: FieldName::new("email").unwrap(),
            },
            MigrationStep::RemoveIndex {
                field: FieldName::new("email").unwrap(),
            },
            MigrationStep::RemoveRequired {
                field: FieldName::new("email").unwrap(),
            },
            MigrationStep::SetDefault {
                field: FieldName::new("status").unwrap(),
                value: DefaultValue::String("active".into()),
            },
            MigrationStep::RemoveDefault {
                field: FieldName::new("status").unwrap(),
            },
        ];

        for step in &safe_steps {
            assert_eq!(
                step.safety(),
                MigrationSafety::Safe,
                "Expected safe: {step}"
            );
        }

        let confirm_steps = vec![
            MigrationStep::RenameField {
                old_name: FieldName::new("name").unwrap(),
                new_name: FieldName::new("full_name").unwrap(),
            },
            MigrationStep::ChangeType {
                name: FieldName::new("score").unwrap(),
                old_type: FieldType::Integer(IntegerConstraints::unconstrained()),
                new_type: FieldType::Text(TextConstraints::unconstrained()),
                transform: ValueTransform::ToString,
            },
            MigrationStep::AddRequired {
                field: FieldName::new("email").unwrap(),
            },
        ];

        for step in &confirm_steps {
            assert_eq!(
                step.safety(),
                MigrationSafety::RequiresConfirmation,
                "Expected requires_confirmation: {step}"
            );
        }

        let destructive_steps = vec![
            MigrationStep::DropSchema {
                name: SchemaName::new("Old").unwrap(),
            },
            MigrationStep::RemoveField {
                name: FieldName::new("old_field").unwrap(),
            },
            MigrationStep::RemoveRelation {
                name: FieldName::new("company").unwrap(),
            },
        ];

        for step in &destructive_steps {
            assert_eq!(
                step.safety(),
                MigrationSafety::Destructive,
                "Expected destructive: {step}"
            );
        }
    }

    #[test]
    fn step_display() {
        let step = MigrationStep::AddField {
            field: make_field("email"),
        };
        assert_eq!(step.to_string(), "ADD field 'email'");

        let step = MigrationStep::RemoveField {
            name: FieldName::new("old_field").unwrap(),
        };
        assert_eq!(step.to_string(), "REMOVE field 'old_field'");

        let step = MigrationStep::RenameField {
            old_name: FieldName::new("name").unwrap(),
            new_name: FieldName::new("full_name").unwrap(),
        };
        assert_eq!(step.to_string(), "RENAME field 'name' to 'full_name'");
    }

    #[test]
    fn step_serde_roundtrip() {
        let steps = vec![
            MigrationStep::CreateSchema {
                name: SchemaName::new("Contact").unwrap(),
                fields: vec![make_field("name")],
                tenanted: false,
            },
            MigrationStep::AddField {
                field: make_field("email"),
            },
            MigrationStep::RemoveField {
                name: FieldName::new("old_field").unwrap(),
            },
            MigrationStep::AddIndex {
                field: FieldName::new("email").unwrap(),
            },
        ];
        for step in steps {
            let json = serde_json::to_string(&step).unwrap();
            let back: MigrationStep = serde_json::from_str(&json).unwrap();
            assert_eq!(step, back);
        }
    }

    // -- MigrationPlan tests --

    #[test]
    fn plan_overall_safety_empty() {
        let plan = MigrationPlan::new(SchemaId::new(), SchemaName::new("Test").unwrap(), vec![]);
        assert!(plan.is_empty());
        assert_eq!(plan.overall_safety(), MigrationSafety::Safe);
        assert!(plan.is_safe());
        assert!(!plan.has_destructive_steps());
    }

    #[test]
    fn plan_overall_safety_safe() {
        let plan = MigrationPlan::new(
            SchemaId::new(),
            SchemaName::new("Test").unwrap(),
            vec![
                MigrationStep::AddField {
                    field: make_field("email"),
                },
                MigrationStep::AddIndex {
                    field: FieldName::new("email").unwrap(),
                },
            ],
        );
        assert_eq!(plan.len(), 2);
        assert!(plan.is_safe());
    }

    #[test]
    fn plan_overall_safety_destructive() {
        let plan = MigrationPlan::new(
            SchemaId::new(),
            SchemaName::new("Test").unwrap(),
            vec![
                MigrationStep::AddField {
                    field: make_field("email"),
                },
                MigrationStep::RemoveField {
                    name: FieldName::new("old_field").unwrap(),
                },
            ],
        );
        assert_eq!(plan.overall_safety(), MigrationSafety::Destructive);
        assert!(plan.has_destructive_steps());
        assert!(!plan.is_safe());
    }

    #[test]
    fn plan_display() {
        let plan = MigrationPlan::new(
            SchemaId::new(),
            SchemaName::new("Contact").unwrap(),
            vec![MigrationStep::AddField {
                field: make_field("phone"),
            }],
        );
        let display = plan.to_string();
        assert!(display.contains("Migration plan for 'Contact'"));
        assert!(display.contains("1 steps"));
        assert!(display.contains("ADD field 'phone'"));
    }

    #[test]
    fn plan_serde_roundtrip() {
        let plan = MigrationPlan::new(
            SchemaId::new(),
            SchemaName::new("Contact").unwrap(),
            vec![
                MigrationStep::AddField {
                    field: make_field("phone"),
                },
                MigrationStep::AddIndex {
                    field: FieldName::new("phone").unwrap(),
                },
            ],
        );
        let json = serde_json::to_string(&plan).unwrap();
        let back: MigrationPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan, back);
    }

    // -- DiffEngine tests --

    #[test]
    fn diff_identical_schemas_produces_empty_plan() {
        let schema = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let plan = DiffEngine::diff(&schema, &schema);
        assert!(plan.is_empty());
    }

    #[test]
    fn diff_detects_added_field() {
        let old = make_schema("Contact", vec![make_field("name")]);
        let new = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(
            matches!(&plan.steps[0], MigrationStep::AddField { field } if field.name.as_str() == "email")
        );
    }

    #[test]
    fn diff_detects_removed_field() {
        let old = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let new = make_schema("Contact", vec![make_field("name")]);
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(
            matches!(&plan.steps[0], MigrationStep::RemoveField { name } if name.as_str() == "email")
        );
    }

    #[test]
    fn diff_detects_type_change() {
        let old = make_schema(
            "Stats",
            vec![FieldDefinition::new(
                FieldName::new("score").unwrap(),
                FieldType::Integer(IntegerConstraints::unconstrained()),
            )],
        );
        let new = make_schema(
            "Stats",
            vec![FieldDefinition::new(
                FieldName::new("score").unwrap(),
                FieldType::Float(FloatConstraints::unconstrained()),
            )],
        );
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::ChangeType { name, transform: ValueTransform::IntegerToFloat, .. }
            if name.as_str() == "score"
        ));
    }

    #[test]
    fn diff_detects_modifier_changes() {
        let old = make_schema(
            "Contact",
            vec![FieldDefinition::new(
                FieldName::new("email").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            )],
        );
        let new = make_schema(
            "Contact",
            vec![FieldDefinition::with_modifiers(
                FieldName::new("email").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Required, FieldModifier::Indexed],
            )],
        );
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 2);
        assert!(plan.steps.iter().any(
            |s| matches!(s, MigrationStep::AddRequired { field } if field.as_str() == "email")
        ));
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, MigrationStep::AddIndex { field } if field.as_str() == "email")));
    }

    #[test]
    fn diff_detects_added_relation() {
        let old = make_schema("Contact", vec![make_field("name")]);
        let new = make_schema(
            "Contact",
            vec![
                make_field("name"),
                FieldDefinition::new(
                    FieldName::new("company").unwrap(),
                    FieldType::Relation {
                        target: SchemaName::new("Company").unwrap(),
                        cardinality: Cardinality::One,
                    },
                ),
            ],
        );
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::AddRelation { name, target, cardinality: Cardinality::One }
            if name.as_str() == "company" && target.as_str() == "Company"
        ));
    }

    #[test]
    fn diff_detects_removed_relation() {
        let old = make_schema(
            "Contact",
            vec![
                make_field("name"),
                FieldDefinition::new(
                    FieldName::new("company").unwrap(),
                    FieldType::Relation {
                        target: SchemaName::new("Company").unwrap(),
                        cardinality: Cardinality::One,
                    },
                ),
            ],
        );
        let new = make_schema("Contact", vec![make_field("name")]);
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::RemoveRelation { name } if name.as_str() == "company"
        ));
    }

    #[test]
    fn diff_detects_default_value_changes() {
        let old = make_schema(
            "Contact",
            vec![FieldDefinition::with_modifiers(
                FieldName::new("status").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Default {
                    value: DefaultValue::String("active".into()),
                }],
            )],
        );
        let new = make_schema(
            "Contact",
            vec![FieldDefinition::with_modifiers(
                FieldName::new("status").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Default {
                    value: DefaultValue::String("pending".into()),
                }],
            )],
        );
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::SetDefault { field, value: DefaultValue::String(s) }
            if field.as_str() == "status" && s == "pending"
        ));
    }

    #[test]
    fn diff_detects_default_value_removed() {
        let old = make_schema(
            "Contact",
            vec![FieldDefinition::with_modifiers(
                FieldName::new("status").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Default {
                    value: DefaultValue::String("active".into()),
                }],
            )],
        );
        let new = make_schema(
            "Contact",
            vec![FieldDefinition::new(
                FieldName::new("status").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            )],
        );
        let plan = DiffEngine::diff(&old, &new);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::RemoveDefault { field } if field.as_str() == "status"
        ));
    }

    #[test]
    fn create_new_produces_single_create_step() {
        let schema = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let plan = DiffEngine::create_new(&schema);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::CreateSchema { name, fields, tenanted }
            if name.as_str() == "Contact" && fields.len() == 2 && !tenanted
        ));
        assert!(plan.is_safe());
    }

    /// Regression for GH #56: `create_new` against a tenanted schema must
    /// mark the `CreateSchema` step as `tenanted: true` so backends emit
    /// `_tenant` column DDL before any follow-on per-tenant unique index.
    #[test]
    fn create_new_marks_tenanted_schema_in_create_step() {
        use crate::types::{Annotation, FieldModifier, TenantKind};

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Account").unwrap(),
            vec![FieldDefinition::with_modifiers(
                FieldName::new("slug").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Unique],
            )],
            vec![Annotation::Tenant(TenantKind::Root)],
        )
        .unwrap();

        let plan = DiffEngine::create_new(&schema);

        match &plan.steps[0] {
            MigrationStep::CreateSchema { tenanted, .. } => {
                assert!(
                    *tenanted,
                    "CreateSchema for a @tenant(root) schema must be tenanted"
                );
            }
            other => panic!("expected CreateSchema, got {other:?}"),
        }

        // Sanity: the unique step still follows. Its scope is *not* what
        // this test pins — see `create_new_scopes_unique_globally_on_a_root`
        // for that — but a root schema's uniqueness is table-wide, so the
        // step that follows is the global one.
        assert!(matches!(
            plan.steps.get(1),
            Some(MigrationStep::AddUnique {
                per_tenant: false,
                ..
            })
        ));
    }

    /// A `@tenant(root)` schema's rows *are* the tenants, so a `unique`
    /// field on it must be unique table-wide. Scoping it to `_tenant`
    /// silently removes the constraint: the column is NULL on a
    /// platform-level create and PostgreSQL treats NULLs as distinct, so
    /// every duplicate is accepted. Regression for GH #134.
    #[test]
    fn create_new_scopes_unique_globally_on_a_root() {
        use crate::types::{Annotation, FieldModifier, TenantKind};

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Organization").unwrap(),
            vec![FieldDefinition::with_modifiers(
                FieldName::new("short_code").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Unique],
            )],
            vec![Annotation::Tenant(TenantKind::Root)],
        )
        .unwrap();

        let plan = DiffEngine::create_new(&schema);

        // The `_tenant` column is still emitted — a root row created by a
        // tenant-scoped caller carries one, and the two decisions are
        // independent.
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::CreateSchema { tenanted: true, .. }
        ));
        assert!(
            matches!(
                plan.steps.get(1),
                Some(MigrationStep::AddUnique {
                    per_tenant: false,
                    ..
                })
            ),
            "a @tenant(root) unique must be table-wide, got {:?}",
            plan.steps.get(1)
        );
    }

    /// The mirror of the above: a `@tenant(parent:)` schema's rows live
    /// inside a tenant and carry its id, so `(_tenant, field)` is the
    /// honest key — two tenants may each have their own "Main Office".
    #[test]
    fn create_new_scopes_unique_per_tenant_on_a_child() {
        use crate::types::{Annotation, FieldModifier, TenantKind};

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Building").unwrap(),
            vec![FieldDefinition::with_modifiers(
                FieldName::new("short_code").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Unique],
            )],
            vec![Annotation::Tenant(TenantKind::Child {
                parent: SchemaName::new("Organization").unwrap(),
            })],
        )
        .unwrap();

        let plan = DiffEngine::create_new(&schema);

        assert!(matches!(
            &plan.steps[0],
            MigrationStep::CreateSchema { tenanted: true, .. }
        ));
        assert!(
            matches!(
                plan.steps.get(1),
                Some(MigrationStep::AddUnique {
                    per_tenant: true,
                    ..
                })
            ),
            "a @tenant(parent:) unique must be tenant-scoped, got {:?}",
            plan.steps.get(1)
        );
    }

    /// A schema with no `@tenant` annotation gets neither the `_tenant`
    /// column nor a tenant-scoped constraint.
    #[test]
    fn create_new_scopes_unique_globally_when_untenanted() {
        use crate::types::FieldModifier;

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Setting").unwrap(),
            vec![FieldDefinition::with_modifiers(
                FieldName::new("key").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
                vec![FieldModifier::Unique],
            )],
            vec![],
        )
        .unwrap();

        let plan = DiffEngine::create_new(&schema);

        assert!(matches!(
            &plan.steps[0],
            MigrationStep::CreateSchema {
                tenanted: false,
                ..
            }
        ));
        assert!(matches!(
            plan.steps.get(1),
            Some(MigrationStep::AddUnique {
                per_tenant: false,
                ..
            })
        ));
    }

    #[test]
    fn diff_complex_schema_evolution() {
        // Simulate evolving a CRM Contact schema:
        // Old: name (text), email (text, required)
        // New: name (text), email (text, required, indexed), phone (text), status (enum)
        let old = make_schema(
            "Contact",
            vec![
                make_field("name"),
                FieldDefinition::with_modifiers(
                    FieldName::new("email").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(255)),
                    vec![FieldModifier::Required],
                ),
            ],
        );
        let new = make_schema(
            "Contact",
            vec![
                make_field("name"),
                FieldDefinition::with_modifiers(
                    FieldName::new("email").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(255)),
                    vec![FieldModifier::Required, FieldModifier::Indexed],
                ),
                make_field("phone"),
                FieldDefinition::new(
                    FieldName::new("status").unwrap(),
                    FieldType::Enum(
                        EnumVariants::new(vec!["Active".into(), "Inactive".into()]).unwrap(),
                    ),
                ),
            ],
        );
        let plan = DiffEngine::diff(&old, &new);
        // Should detect: add phone, add status, add index on email
        assert_eq!(plan.len(), 3);
        assert!(plan.steps.iter().any(
            |s| matches!(s, MigrationStep::AddField { field } if field.name.as_str() == "phone")
        ));
        assert!(plan.steps.iter().any(
            |s| matches!(s, MigrationStep::AddField { field } if field.name.as_str() == "status")
        ));
        assert!(plan
            .steps
            .iter()
            .any(|s| matches!(s, MigrationStep::AddIndex { field } if field.as_str() == "email")));
    }

    // -- DiffEngine rename tests --

    #[test]
    fn diff_with_renames_detects_rename() {
        let old = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let new = make_schema(
            "Contact",
            vec![make_field("full_name"), make_field("email")],
        );
        let renames = vec![(
            FieldName::new("name").unwrap(),
            FieldName::new("full_name").unwrap(),
        )];
        let plan = DiffEngine::diff_with_renames(&old, &new, &renames);
        assert_eq!(plan.len(), 1);
        assert!(matches!(
            &plan.steps[0],
            MigrationStep::RenameField { old_name, new_name }
            if old_name.as_str() == "name" && new_name.as_str() == "full_name"
        ));
        // Should NOT contain RemoveField or AddField
        assert!(!plan
            .steps
            .iter()
            .any(|s| matches!(s, MigrationStep::RemoveField { .. })));
        assert!(!plan
            .steps
            .iter()
            .any(|s| matches!(s, MigrationStep::AddField { .. })));
    }

    #[test]
    fn diff_with_renames_rename_with_type_change() {
        let old = make_schema(
            "Stats",
            vec![FieldDefinition::new(
                FieldName::new("score").unwrap(),
                FieldType::Integer(IntegerConstraints::unconstrained()),
            )],
        );
        let new = make_schema(
            "Stats",
            vec![FieldDefinition::new(
                FieldName::new("rating").unwrap(),
                FieldType::Float(FloatConstraints::unconstrained()),
            )],
        );
        let renames = vec![(
            FieldName::new("score").unwrap(),
            FieldName::new("rating").unwrap(),
        )];
        let plan = DiffEngine::diff_with_renames(&old, &new, &renames);
        assert_eq!(plan.len(), 2);
        assert!(plan.steps.iter().any(|s| matches!(
            s,
            MigrationStep::RenameField { old_name, new_name }
            if old_name.as_str() == "score" && new_name.as_str() == "rating"
        )));
        assert!(plan.steps.iter().any(|s| matches!(
            s,
            MigrationStep::ChangeType { name, transform: ValueTransform::IntegerToFloat, .. }
            if name.as_str() == "rating"
        )));
    }

    #[test]
    fn diff_with_renames_no_hint_still_deletes() {
        let old = make_schema("Contact", vec![make_field("name"), make_field("email")]);
        let new = make_schema(
            "Contact",
            vec![make_field("full_name"), make_field("email")],
        );
        // No rename hints — should produce RemoveField + AddField
        let plan = DiffEngine::diff_with_renames(&old, &new, &[]);
        assert!(plan.steps.iter().any(|s| matches!(
            s, MigrationStep::RemoveField { name } if name.as_str() == "name"
        )));
        assert!(plan.steps.iter().any(|s| matches!(
            s, MigrationStep::AddField { field } if field.name.as_str() == "full_name"
        )));
        assert!(!plan
            .steps
            .iter()
            .any(|s| matches!(s, MigrationStep::RenameField { .. })));
    }

    #[test]
    fn lossy_transforms_are_destructive() {
        for transform in [
            ValueTransform::SetNull,
            ValueTransform::SetDefault {
                value: DefaultValue::String("replacement".into()),
            },
            ValueTransform::NullRemovedEnumVariants {
                variants: vec!["old".into()],
            },
            ValueTransform::FloatToInteger,
            ValueTransform::IntegerToFloat,
        ] {
            let step = MigrationStep::ChangeType {
                name: FieldName::new("value").unwrap(),
                old_type: FieldType::Float(FloatConstraints::unconstrained()),
                new_type: FieldType::Integer(IntegerConstraints::unconstrained()),
                transform,
            };
            assert_eq!(step.safety(), MigrationSafety::Destructive);
            let plan = MigrationPlan::new(
                SchemaId::new(),
                SchemaName::new("Sample").unwrap(),
                vec![step],
            );
            assert!(plan.has_destructive_steps());
        }
    }

    // -- MigrationError tests --

    #[test]
    fn migration_error_display() {
        let cases = vec![
            (
                MigrationError::InvalidMigrationId("bad".into()),
                "invalid migration id: bad",
            ),
            (
                MigrationError::DestructiveWithoutConfirmation {
                    step_description: "DROP schema 'Contact'".into(),
                },
                "destructive migration step requires confirmation: DROP schema 'Contact'",
            ),
            (
                MigrationError::RequiredFieldWithoutDefault {
                    field_name: "email".into(),
                },
                "required field 'email' needs a usable literal default(...) for existing-row backfill; CEL @default expressions are not evaluated during migration. Add the field as optional, backfill existing rows manually, then install the required constraint and schema metadata manually",
            ),
            (
                MigrationError::UnsupportedTypeConversion {
                    field_name: "score".into(),
                    from_type: "Boolean".into(),
                    to_type: "Integer".into(),
                },
                "unsupported type conversion for field 'score': Boolean -> Integer",
            ),
            (
                MigrationError::EmptyMigrationPlan,
                "migration plan has no steps to apply",
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn migration_error_is_std_error() {
        let err: Box<dyn std::error::Error> = Box::new(MigrationError::EmptyMigrationPlan);
        assert!(err.to_string().contains("no steps"));
    }

    // -- System schema protection tests --

    #[test]
    fn is_system_schema_detects_system_annotation() {
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("User").unwrap(),
            vec![make_field("email")],
            vec![Annotation::System],
        )
        .unwrap();
        assert!(DiffEngine::is_system_schema(&schema));
    }

    #[test]
    fn is_system_schema_returns_false_without_annotation() {
        let schema = make_schema("Contact", vec![make_field("name")]);
        assert!(!DiffEngine::is_system_schema(&schema));
    }

    #[test]
    fn validate_system_schema_protection_rejects_drop() {
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("User").unwrap(),
            vec![make_field("email")],
            vec![Annotation::System],
        )
        .unwrap();
        let plan = MigrationPlan::new(
            schema.id.clone(),
            schema.name.clone(),
            vec![MigrationStep::DropSchema {
                name: schema.name.clone(),
            }],
        );
        let result = DiffEngine::validate_system_schema_protection(&schema, &plan);
        assert!(matches!(
            result,
            Err(MigrationError::SystemSchemaProtected { name }) if name == "User"
        ));
    }

    #[test]
    fn validate_system_schema_protection_allows_add_field() {
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("User").unwrap(),
            vec![make_field("email")],
            vec![Annotation::System],
        )
        .unwrap();
        let plan = MigrationPlan::new(
            schema.id.clone(),
            schema.name.clone(),
            vec![MigrationStep::AddField {
                field: make_field("phone"),
            }],
        );
        let result = DiffEngine::validate_system_schema_protection(&schema, &plan);
        assert!(result.is_ok());
    }

    #[test]
    fn derived_fields_are_excluded_from_create_new() {
        use crate::types::Cardinality;

        let mut parent_field = FieldDefinition::new(
            FieldName::new("documents").unwrap(),
            FieldType::Relation {
                target: SchemaName::new("Document").unwrap(),
                cardinality: Cardinality::Many,
            },
        );
        // Simulate pair_inverse_relations having marked this as derived.
        parent_field.derived_from = Some(FieldName::new("opportunity").unwrap());

        let schema = make_schema("Opportunity", vec![make_field("title"), parent_field]);
        let plan = DiffEngine::create_new(&schema);
        match &plan.steps[..] {
            [MigrationStep::CreateSchema { fields, .. }] => {
                assert_eq!(fields.len(), 1, "only the non-derived field should remain");
                assert_eq!(fields[0].name.as_str(), "title");
            }
            other => panic!("expected CreateSchema step, got {other:?}"),
        }
    }

    #[test]
    fn derived_fields_are_excluded_from_diff_add() {
        use crate::types::Cardinality;

        let old = make_schema("Opportunity", vec![make_field("title")]);

        let mut parent_field = FieldDefinition::new(
            FieldName::new("documents").unwrap(),
            FieldType::Relation {
                target: SchemaName::new("Document").unwrap(),
                cardinality: Cardinality::Many,
            },
        );
        parent_field.derived_from = Some(FieldName::new("opportunity").unwrap());

        let new = make_schema("Opportunity", vec![make_field("title"), parent_field]);
        let plan = DiffEngine::diff(&old, &new);
        assert!(
            plan.steps.is_empty(),
            "adding a derived field should produce no migration steps, got {:?}",
            plan.steps
        );
    }

    #[test]
    fn validate_system_schema_protection_allows_drop_on_non_system() {
        let schema = make_schema("Contact", vec![make_field("name")]);
        let plan = MigrationPlan::new(
            schema.id.clone(),
            schema.name.clone(),
            vec![MigrationStep::DropSchema {
                name: schema.name.clone(),
            }],
        );
        let result = DiffEngine::validate_system_schema_protection(&schema, &plan);
        assert!(result.is_ok());
    }

    #[test]
    fn system_schema_protected_display() {
        let err = MigrationError::SystemSchemaProtected {
            name: "User".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("User"));
        assert!(msg.contains("system schema"));
        assert!(msg.contains("protected"));
    }

    // -- Test helpers --

    fn make_field(name: &str) -> FieldDefinition {
        FieldDefinition::new(
            FieldName::new(name).unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )
    }

    fn make_schema(name: &str, fields: Vec<FieldDefinition>) -> SchemaDefinition {
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new(name).unwrap(),
            fields,
            vec![],
        )
        .unwrap()
    }

    // -----------------------------------------------------------------
    // Hook diff tests (Phase 5)
    // -----------------------------------------------------------------

    fn schema_with_hooks(
        name: &str,
        hooks: Vec<(crate::types::HookEvent, &str)>,
    ) -> SchemaDefinition {
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new(name).unwrap(),
            vec![FieldDefinition::new(
                FieldName::new("name").unwrap(),
                FieldType::Text(crate::types::TextConstraints::unconstrained()),
            )],
            hooks
                .into_iter()
                .map(|(event, intent)| Annotation::Hook {
                    event,
                    intent: intent.to_string(),
                })
                .collect(),
        )
        .unwrap()
    }

    #[test]
    fn diff_detects_added_hook() {
        let old = schema_with_hooks("S", vec![]);
        let new = schema_with_hooks("S", vec![(crate::types::HookEvent::BeforeChange, "patch")]);
        let plan = DiffEngine::diff(&old, &new);
        assert!(matches!(
            plan.steps.as_slice(),
            [MigrationStep::AddHook { intent, .. }] if intent == "patch"
        ));
    }

    #[test]
    fn diff_detects_removed_hook() {
        let old = schema_with_hooks("S", vec![(crate::types::HookEvent::AfterChange, "publish")]);
        let new = schema_with_hooks("S", vec![]);
        let plan = DiffEngine::diff(&old, &new);
        assert!(matches!(
            plan.steps.as_slice(),
            [MigrationStep::RemoveHook { .. }]
        ));
    }

    #[test]
    fn diff_detects_changed_hook_intent() {
        let old = schema_with_hooks("S", vec![(crate::types::HookEvent::BeforeChange, "old")]);
        let new = schema_with_hooks("S", vec![(crate::types::HookEvent::BeforeChange, "new")]);
        let plan = DiffEngine::diff(&old, &new);
        assert!(matches!(
            plan.steps.as_slice(),
            [MigrationStep::ChangeHookIntent { old_intent, new_intent, .. }]
                if old_intent == "old" && new_intent == "new"
        ));
    }

    #[test]
    fn hook_diff_steps_are_safe() {
        let step = MigrationStep::AddHook {
            event: crate::types::HookEvent::BeforeChange,
            intent: "x".into(),
        };
        assert_eq!(step.safety(), MigrationSafety::Safe);
    }
}
