//! Conversation between `schemaforge dev` and the `serve` child it runs.
//!
//! `dev` writes one JSON request per line to the child's standard input and
//! closes it to stop the child. The child answers on standard output with a
//! line starting with [`REPLY_PREFIX`]. The pipe is private to the two
//! processes, so updating schemas this way adds nothing to the network surface.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use acton_service::prelude::{ActorHandle, ActorHandleInterface};
use schema_forge_acton::error::ForgeError;
use schema_forge_acton::messages::{
    ApplyPreparedSchemaBatch, AuthorizationSnapshot, GetAuthorizationSnapshot, ReplyChannel,
};
use schema_forge_acton::state::DynForgeBackend;
use schema_forge_backend::SchemaChange;
use schema_forge_core::types::{Annotation, FieldType, SchemaDefinition};
use schema_forge_signing::VerifyPolicy;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::oneshot;

use super::parse::parse_all_schemas;
use super::relation_targets::system_schema_names;
use super::schema_update::{
    merge_schema_definitions, preflight_destructive_batch, validate_relation_targets, SchemaUpdate,
};
use crate::error::CliError;
use crate::output::{OutputContext, OutputMode};

pub const REPLY_PREFIX: &str = "schemas-updated\t";

const ACTOR_TIMEOUT: Duration = Duration::from_secs(30);

/// Read the schema files again and apply them to the running server.
#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateSchemas {
    pub allow_destructive: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    /// Requests now use the files' schemas.
    Applied,
    /// Nothing changed; only a restart can apply this.
    RestartNeeded,
    /// Nothing changed, and a restart would meet the same problem.
    Refused { message: String },
}

/// What the child needs to apply its schema files again.
pub struct SchemaUpdater {
    pub forge: ActorHandle,
    pub backend: std::sync::Arc<dyn DynForgeBackend>,
    pub schema_dir: PathBuf,
    pub verify_policy: VerifyPolicy,
    pub custom_dir: Option<PathBuf>,
}

/// Answer requests until the supervising process closes our standard input,
/// which the operating system also does if that process is killed.
pub async fn answer_requests(updater: SchemaUpdater) {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let outcome = match serde_json::from_str::<UpdateSchemas>(&line) {
            Ok(request) => updater.update(&request).await,
            Err(_) => Outcome::RestartNeeded,
        };
        match serde_json::to_string(&outcome) {
            Ok(reply) => println!("{REPLY_PREFIX}{reply}"),
            Err(error) => tracing::error!(%error, "could not answer the supervising process"),
        }
    }
}

impl SchemaUpdater {
    async fn update(&self, request: &UpdateSchemas) -> Outcome {
        match self.try_update(request).await {
            Ok(outcome) => outcome,
            // The files or registry moved under us: startup reads them afresh.
            Err(CliError::Cancelled) => Outcome::RestartNeeded,
            Err(error) => Outcome::Refused {
                message: error.to_string(),
            },
        }
    }

    async fn try_update(&self, request: &UpdateSchemas) -> Result<Outcome, CliError> {
        let quiet = OutputContext {
            mode: OutputMode::Plain,
            verbose: 0,
            quiet: true,
            use_color: false,
        };
        let desired = match parse_all_schemas(
            std::slice::from_ref(&self.schema_dir),
            &self.verify_policy,
            &quiet,
        ) {
            Ok(schemas) => schemas,
            Err(CliError::NoSchemaFiles { .. }) => Vec::new(),
            Err(error) => return Err(error),
        };
        let AuthorizationSnapshot { registry, policy } = self.snapshot().await?;
        let updates = plan(&registry, &desired)?;
        if updates.is_empty() {
            return Ok(Outcome::Applied);
        }
        let current: Vec<_> = registry.values().cloned().collect();
        let changed: Vec<_> = updates.iter().map(|update| update.schema.clone()).collect();
        let proposed = merge_schema_definitions(current.iter().cloned(), &changed);
        validate_relation_targets(&proposed, &changed)?;
        if needs_restart(&registry, &changed)
            || !schema_forge_acton::routes::schemas::same_tenant_structure(&current, &proposed)
                .map_err(refused)?
            || (updates.len() > 1 && !self.backend.supports_schema_batches())
        {
            return Ok(Outcome::RestartNeeded);
        }
        preflight_destructive_batch(&updates, true, request.allow_destructive, false)?;
        let next_policy =
            super::policy_preflight::compile(&proposed, &policy, self.custom_dir.as_deref())?;

        let (tx, rx) = oneshot::channel();
        self.forge
            .send(ApplyPreparedSchemaBatch {
                expected_registry: registry,
                expected_policy: policy,
                next_policy: next_policy.into(),
                changes: updates
                    .into_iter()
                    .map(|update| SchemaChange {
                        definition: update.schema,
                        steps: update.migration.steps,
                    })
                    .collect(),
                reply: ReplyChannel::new(tx),
            })
            .await;
        match answer(rx).await? {
            Ok(()) => Ok(Outcome::Applied),
            Err(ForgeError::Conflict { .. }) => Ok(Outcome::RestartNeeded),
            Err(error) => Err(refused(error)),
        }
    }

    async fn snapshot(&self) -> Result<AuthorizationSnapshot, CliError> {
        let (tx, rx) = oneshot::channel();
        self.forge
            .send(GetAuthorizationSnapshot {
                reply: ReplyChannel::new(tx),
            })
            .await;
        answer(rx).await?.ok_or(CliError::Cancelled)
    }
}

async fn answer<T>(rx: oneshot::Receiver<T>) -> Result<T, CliError> {
    match tokio::time::timeout(ACTOR_TIMEOUT, rx).await {
        Ok(Ok(value)) => Ok(value),
        _ => Err(CliError::Cancelled),
    }
}

fn refused(error: ForgeError) -> CliError {
    CliError::Config {
        message: error.to_string(),
    }
}

/// The schemas that differ from the registry, keeping their stored identity.
fn plan(
    registry: &HashMap<String, SchemaDefinition>,
    desired: &[SchemaDefinition],
) -> Result<Vec<SchemaUpdate>, CliError> {
    let mut updates = Vec::new();
    for schema in desired {
        let update = SchemaUpdate::plan(registry.get(schema.name.as_str()), schema)?;
        if !update.is_empty() {
            updates.push(update);
        }
    }
    Ok(updates)
}

/// Whether a change touches something `serve` sets up or checks only once:
/// accounts and other built-in schemas, webhooks, hooks, and file storage.
fn needs_restart(
    registry: &HashMap<String, SchemaDefinition>,
    changed: &[SchemaDefinition],
) -> bool {
    let system = system_schema_names();
    changed.iter().any(|schema| {
        system.contains(schema.name.as_str())
            || match registry.get(schema.name.as_str()) {
                Some(current) => startup_parts(current) != startup_parts(schema),
                None => startup_parts(schema) != (Vec::new(), Vec::new()),
            }
    })
}

fn startup_parts(schema: &SchemaDefinition) -> (Vec<&Annotation>, Vec<(&str, &FieldType)>) {
    (
        schema
            .annotations
            .iter()
            .filter(|annotation| {
                matches!(
                    annotation,
                    Annotation::Hook { .. } | Annotation::Webhook { .. }
                )
            })
            .collect(),
        schema
            .fields
            .iter()
            .filter(|field| contains_file(&field.field_type))
            .map(|field| (field.name.as_str(), &field.field_type))
            .collect(),
    )
}

fn contains_file(field_type: &FieldType) -> bool {
    match field_type {
        FieldType::File(_) => true,
        FieldType::Array(inner) => contains_file(inner),
        FieldType::Map { value, .. } => contains_file(value),
        FieldType::Composite(fields) => fields.iter().any(|field| contains_file(&field.field_type)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(source: &str) -> HashMap<String, SchemaDefinition> {
        schema_forge_dsl::parse(source)
            .unwrap()
            .into_iter()
            .map(|schema| (schema.name.to_string(), schema))
            .collect()
    }

    fn restarts(before: &str, after: &str) -> bool {
        needs_restart(&registry(before), &schema_forge_dsl::parse(after).unwrap())
    }

    #[test]
    fn only_parts_read_at_startup_need_a_restart() {
        let plain = "schema Task { title: text }";
        assert!(!restarts(
            plain,
            "schema Task { title: text due: datetime }"
        ));
        assert!(!restarts(plain, "schema Job { title: text }"));
        assert!(!restarts(
            plain,
            "@access(read: [\"member\"]) schema Task { title: text }"
        ));
        assert!(restarts(plain, "@webhook schema Task { title: text }"));
        assert!(restarts(
            plain,
            "@hook(before_change) \"\"\"check\"\"\" schema Task { title: text }"
        ));
        assert!(restarts(plain, "schema User { name: text }"));
        let file = "schema Task { title: text doc: file(bucket: \"b\", max_size: 10, mime: [\"text/plain\"], access: \"presigned\") }";
        assert!(restarts(plain, file));
        assert!(!restarts(
            file,
            &file.replace("title: text", "title: text due: datetime")
        ));
    }

    #[test]
    fn unchanged_files_plan_nothing_and_changes_keep_the_stored_identity() {
        let stored = registry("schema Task { title: text } schema Tag { name: text }");
        let same = schema_forge_dsl::parse("schema Task { title: text } schema Tag { name: text }")
            .unwrap();
        assert!(plan(&stored, &same).unwrap().is_empty());
        let edited = schema_forge_dsl::parse("schema Task { title: text due: datetime }").unwrap();
        let updates = plan(&stored, &edited).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].schema.id, stored["Task"].id);
    }
}
