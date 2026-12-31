//! Serialized storage/registry commits using immutable preflight policy bundles.

use std::{collections::HashMap, sync::Arc};

use acton_service::prelude::{Idle, ManagedActor, Reply};
use schema_forge_core::types::{SchemaDefinition, SchemaName};

use super::ForgeActor;
use crate::{
    authz::PolicyStoreSnapshot,
    error::ForgeError,
    messages::{ApplyPreparedSchemaBatch, ApplyPreparedSchemaChange},
};

#[derive(Debug)]
struct SchemaChangeFailure {
    name: SchemaName,
    previous: Option<Box<SchemaDefinition>>,
    cause: ForgeError,
}

impl std::fmt::Display for SchemaChangeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.cause, f)
    }
}

impl std::error::Error for SchemaChangeFailure {}

#[derive(Debug)]
struct BatchFailure(ForgeError);

impl std::fmt::Display for BatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for BatchFailure {}

pub(super) fn configure(actor: &mut ManagedActor<Idle, ForgeActor>) {
    actor.try_mutate_on::<ApplyPreparedSchemaChange, (), SchemaChangeFailure>(|actor, context| {
        let change = context.message().clone();
        let store = actor.model.policy_store.clone();
        if !is_current(
            &actor.model,
            &change.expected_registry,
            &change.expected_policy,
        ) {
            return Reply::try_pending(async move {
                change.reply.send(Err(stale())).await;
                Ok(())
            });
        }
        let (Some(backend), Some(store)) = (actor.model.backend.clone(), store) else {
            return Reply::try_pending(async move {
                change.reply.send(Err(uninitialized())).await;
                Ok(())
            });
        };
        #[cfg(feature = "sse")]
        let events = actor.model.events.runtime();
        let name = change.definition.name.clone();
        // Mutable handler futures are awaited inline. No subsequent actor
        // message observes this provisional registry until storage succeeds,
        // or the on_error handler below has restored it.
        let previous = if change.remove {
            actor.model.registry.remove(name.as_str())
        } else {
            actor
                .model
                .registry
                .insert(name.to_string(), change.definition.clone())
        };
        Reply::try_pending(async move {
            // HTTP DELETE unregisters the schema for this process. Preserve its
            // existing storage lifecycle: no implicit metadata or table deletion.
            let result = if change.remove {
                Ok(())
            } else {
                backend
                    .apply_schema_change(&name, &change.steps, Some(&change.definition))
                    .await
            };
            if let Err(error) = result {
                return Err(SchemaChangeFailure {
                    name,
                    previous: previous.map(Box::new),
                    cause: error.into(),
                });
            }
            store.swap_prepared(change.next_policy);
            #[cfg(feature = "sse")]
            if let Some(events) = events {
                events.publish_schemas_changed();
            }
            change.reply.send(Ok(())).await;
            Ok(())
        })
    });
    actor.on_error::<ApplyPreparedSchemaChange, SchemaChangeFailure>(|actor, context, failure| {
        if let Some(previous) = &failure.previous {
            actor
                .model
                .registry
                .insert(failure.name.to_string(), previous.as_ref().clone());
        } else {
            actor.model.registry.remove(failure.name.as_str());
        }
        let reply = context.message().reply.clone();
        let error = failure.cause.clone();
        Reply::pending(async move { reply.send(Err(error)).await })
    });

    actor.try_mutate_on::<ApplyPreparedSchemaBatch, (), BatchFailure>(|actor, context| {
        let batch = context.message().clone();
        if !is_current(
            &actor.model,
            &batch.expected_registry,
            &batch.expected_policy,
        ) {
            return Reply::try_pending(async move {
                batch.reply.send(Err(stale())).await;
                Ok(())
            });
        }
        let (Some(backend), Some(store)) = (
            actor.model.backend.clone(),
            actor.model.policy_store.clone(),
        ) else {
            return Reply::try_pending(async move {
                batch.reply.send(Err(uninitialized())).await;
                Ok(())
            });
        };
        #[cfg(feature = "sse")]
        let events = actor.model.events.runtime();
        // As above, no other message observes the registry before storage commits.
        for change in &batch.changes {
            actor.model.registry.insert(
                change.definition.name.to_string(),
                change.definition.clone(),
            );
        }
        Reply::try_pending(async move {
            backend
                .apply_schema_batch(&batch.changes)
                .await
                .map_err(|error| BatchFailure(error.into()))?;
            store.swap_prepared(batch.next_policy);
            #[cfg(feature = "sse")]
            if let Some(events) = events {
                events.publish_schemas_changed();
            }
            batch.reply.send(Ok(())).await;
            Ok(())
        })
    });
    actor.on_error::<ApplyPreparedSchemaBatch, BatchFailure>(|actor, context, failure| {
        // The batch only started because the registry equalled this one.
        actor.model.registry = context.message().expected_registry.clone();
        let reply = context.message().reply.clone();
        let error = failure.0.clone();
        Reply::pending(async move { reply.send(Err(error)).await })
    });
}

/// Whether the registry and policies are still those a plan was made from.
fn is_current(
    model: &ForgeActor,
    registry: &HashMap<String, SchemaDefinition>,
    policy: &Arc<PolicyStoreSnapshot>,
) -> bool {
    &model.registry == registry
        && model
            .policy_store
            .as_ref()
            .is_some_and(|store| Arc::ptr_eq(&store.current(), policy))
}

fn stale() -> ForgeError {
    ForgeError::Conflict {
        reason: "schema_preflight_stale",
        message: "schemas or policies changed after validation; retry the schema change".into(),
    }
}

fn uninitialized() -> ForgeError {
    ForgeError::Internal {
        message: "schema backend is not initialized".into(),
    }
}
