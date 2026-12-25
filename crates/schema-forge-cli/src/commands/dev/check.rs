//! Decide whether saved files can run, before the running server is replaced.

use std::path::Path;

use schema_forge_acton::authz::{PolicyStoreSnapshot, PrincipalClaimMappings, RoleRanks};
use schema_forge_core::migration::{MigrationSafety, MigrationStep};
use schema_forge_core::types::SchemaDefinition;

use crate::cli::{DevArgs, GlobalOpts};
use crate::commands::parse::parse_all_schemas_with_global;
use crate::commands::relation_targets::system_schema_names;
use crate::commands::schema_update::{
    merge_schema_definitions, preflight_schema_batch, SchemaUpdate,
};
use crate::commands::serve::resolve_custom_policies_dir;
use crate::config::{load_svc_config, resolve_db_params};
use crate::error::CliError;
use crate::output::OutputContext;

/// What starting the server on the current files would do to the database.
#[derive(Debug, Default)]
pub struct Changes {
    pub schema_count: usize,
    /// One line for each schema that changed.
    pub summary: Vec<String>,
    /// Steps that delete data. Compared as a whole to match an approval to
    /// exactly the steps that were shown.
    pub destructive: Vec<String>,
    /// How to keep the data if a removed field was in fact renamed.
    pub rename_hints: Vec<String>,
    /// Schemas in the database that the files no longer define.
    pub orphaned: Vec<String>,
}

/// Parse the files and plan their migration without changing the database.
///
/// `global` must name the development database.
pub async fn check(args: &DevArgs, global: &GlobalOpts) -> Result<Changes, CliError> {
    // The server repeats these checks and prints their warnings.
    let quiet = OutputContext {
        mode: crate::output::OutputMode::Plain,
        verbose: 0,
        quiet: true,
        use_color: false,
    };
    let desired =
        match parse_all_schemas_with_global(std::slice::from_ref(&args.schema_dir), global, &quiet)
        {
            Ok(schemas) => schemas,
            Err(CliError::NoSchemaFiles { .. }) => Vec::new(),
            Err(error) => return Err(error),
        };

    let config = load_svc_config(global)?;
    let params = resolve_db_params(&config)?;
    let backend = crate::commands::connect_backend_read_only(&params, &quiet).await?;
    preflight_schema_batch(backend.as_ref(), &desired).await?;
    let existing = backend.list_schema_metadata().await?;

    let authz = &config.custom.schema_forge.authz;
    let custom_dir = resolve_custom_policies_dir(
        args.custom_dir.as_deref(),
        authz.custom_policies_dir.as_deref(),
    );
    check_policies(
        &existing,
        &desired,
        &args.role_ranks,
        PrincipalClaimMappings::from_config(&authz.principal_claims).map_err(|error| {
            CliError::Config {
                message: format!("invalid [schema_forge.authz.principal_claims]: {error}"),
            }
        })?,
        custom_dir.as_deref(),
    )?;
    plan(&existing, &desired)
}

fn check_policies(
    existing: &[SchemaDefinition],
    desired: &[SchemaDefinition],
    role_ranks: &Path,
    principal_claims: PrincipalClaimMappings,
    custom_dir: Option<&Path>,
) -> Result<(), CliError> {
    let role_ranks = RoleRanks::from_toml_file(role_ranks).map_err(|error| CliError::Config {
        message: format!(
            "failed to load role ranks from {}: {error}",
            role_ranks.display()
        ),
    })?;
    // `serve` registers the built-in schemas; a new database has none yet.
    let system: Vec<_> = schema_forge_core::system_schemas::all_system_schemas()
        .into_iter()
        .filter_map(|source| schema_forge_dsl::parse(source).ok())
        .flatten()
        .collect();
    let registry = merge_schema_definitions(merge_schema_definitions(system, existing), desired);
    PolicyStoreSnapshot::from_schemas(&registry, custom_dir, role_ranks, principal_claims)
        .map_err(|error| CliError::Config {
            message: format!("policy check failed: {error}"),
        })?;
    Ok(())
}

fn plan(existing: &[SchemaDefinition], desired: &[SchemaDefinition]) -> Result<Changes, CliError> {
    let mut changes = Changes {
        schema_count: desired.len(),
        ..Changes::default()
    };
    for schema in desired {
        let stored = existing.iter().find(|stored| stored.name == schema.name);
        let update = SchemaUpdate::plan(stored, schema)?;
        if update.is_empty() {
            continue;
        }
        let steps = &update.migration.steps;
        let described: Vec<_> = steps.iter().map(describe).collect();
        changes.summary.push(if described.is_empty() {
            format!("{}: updated", schema.name)
        } else {
            format!("{}: {}", schema.name, described.join(", "))
        });
        changes.destructive.extend(
            steps
                .iter()
                .filter(|step| step.safety() == MigrationSafety::Destructive)
                .map(|step| format!("{}: {}", schema.name, describe(step))),
        );
        if let Some(stored) = stored {
            changes
                .rename_hints
                .extend(rename_hints(stored, schema, steps));
        }
    }
    let mut system = system_schema_names();
    // `serve` creates this table without registering it as a schema.
    system.insert("ForgeInvitation".into());
    changes.orphaned = existing
        .iter()
        .filter(|stored| !desired.iter().any(|schema| schema.name == stored.name))
        .map(|stored| stored.name.to_string())
        .filter(|name| !system.contains(name))
        .collect();
    Ok(changes)
}

/// Pair each removed field with an added one of the same type.
fn rename_hints(
    stored: &SchemaDefinition,
    desired: &SchemaDefinition,
    steps: &[MigrationStep],
) -> Vec<String> {
    let mut added: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            MigrationStep::AddField { field } => desired
                .fields
                .iter()
                .find(|candidate| candidate.name == field.name),
            _ => None,
        })
        .collect();
    let mut hints = Vec::new();
    for step in steps {
        let MigrationStep::RemoveField { name } = step else {
            continue;
        };
        let Some(old) = stored.fields.iter().find(|field| &field.name == name) else {
            continue;
        };
        let Some(index) = added
            .iter()
            .position(|field| field.field_type == old.field_type)
        else {
            continue;
        };
        let new = added.remove(index);
        hints.push(format!(
            "If you renamed {name} to {}, add @renamed_from(\"{name}\") to {} and save to keep its data.",
            new.name, new.name
        ));
    }
    hints
}

fn describe(step: &MigrationStep) -> String {
    match step {
        MigrationStep::CreateSchema { .. } => "created".into(),
        MigrationStep::AddField { field } => format!("added {}", field.name),
        MigrationStep::RemoveField { name } | MigrationStep::RemoveRelation { name } => {
            format!("removed {name}")
        }
        MigrationStep::RenameField { old_name, new_name } => {
            format!("renamed {old_name} to {new_name}")
        }
        MigrationStep::AddRelation { name, target, .. } => {
            format!("added {name} (link to {target})")
        }
        MigrationStep::ChangeType {
            name,
            old_type,
            new_type,
            ..
        } => format!("changed {name} from {old_type} to {new_type}"),
        MigrationStep::AddRequired { field } => format!("made {field} required"),
        MigrationStep::RemoveRequired { field } => format!("made {field} optional"),
        MigrationStep::AddIndex { field } => format!("indexed {field}"),
        MigrationStep::AddUnique { field, .. } => format!("made {field} unique"),
        MigrationStep::BackfillRequired { field, .. } => format!("filled in {field}"),
        // The remaining steps are rare enough for their technical wording.
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schemas(source: &str) -> Vec<SchemaDefinition> {
        schema_forge_dsl::parse(source).unwrap()
    }

    #[test]
    fn unannotated_rename_is_destructive_and_suggests_the_annotation() {
        let stored = schemas("schema Task { title: text owner: text }");
        let changed = schemas("schema Task { title: text done: boolean assignee: text }");
        let changes = plan(&stored, &changed).unwrap();
        assert_eq!(changes.destructive, ["Task: removed owner"]);
        assert_eq!(changes.rename_hints.len(), 1);
        assert!(changes.rename_hints[0].contains("add @renamed_from(\"owner\") to assignee"));

        let annotated = schemas(
            r#"schema Task { title: text done: boolean assignee: text @renamed_from("owner") }"#,
        );
        let changes = plan(&stored, &annotated).unwrap();
        assert!(changes.destructive.is_empty());
        assert!(changes.rename_hints.is_empty());
        assert!(changes.summary[0].contains("renamed owner to assignee"));
    }

    #[test]
    fn additions_are_safe_and_unchanged_schemas_are_silent() {
        let stored = schemas("schema Task { title: text } schema Note { body: text }");
        let changed =
            schemas("schema Task { title: text due: datetime } schema Note { body: text }");
        let changes = plan(&stored, &changed).unwrap();
        assert_eq!(changes.summary, ["Task: added due"]);
        assert!(changes.destructive.is_empty());
        assert_eq!(changes.schema_count, 2);
    }

    #[test]
    fn schemas_removed_from_the_files_are_reported() {
        let mut stored = schemas("schema Task { title: text } schema Note { body: text }");
        stored.extend(
            schema_forge_core::system_schemas::all_system_schemas()
                .into_iter()
                .flat_map(schemas),
        );
        let changes = plan(&stored, &schemas("schema Task { title: text }")).unwrap();
        assert_eq!(changes.orphaned, ["Note"]);
    }
}
