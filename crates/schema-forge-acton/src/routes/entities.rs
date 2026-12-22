use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use acton_service::middleware::Claims;
use acton_service::prelude::ActorHandleInterface;
use acton_service::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use schema_forge_backend::conditional::{ConditionalMutationError, EntityRevision};
use schema_forge_backend::entity::Entity;
use schema_forge_core::query::{validate_filter, FieldPath, Filter, SortOrder};
use schema_forge_core::types::{
    Cardinality, ConstraintViolation, DynamicValue, EntityId, FieldAnnotation, FieldType,
    SchemaDefinition, SchemaName,
};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::instrument;

use super::query_params::{parse_fields_param, parse_filter_params, parse_sort_param};
use crate::access::{
    check_schema_access, entity_permissions, filter_entity_fields, filter_patch_fields,
    inject_audit_columns_on_create, inject_audit_columns_on_update, inject_owner_on_create,
    inject_tenant_on_create, inject_tenant_scope, schema_permissions, stamp_root_tenant,
    strip_owner_on_update, strip_tenant_on_update, AccessAction, EntityPermissions,
    FieldFilterDirection, OptionalClaims, QueryTenantScope, SchemaPermissions,
};
use crate::actor::ForgeActor;
use crate::authz::{authorize, namespace::ActionVerb};
use crate::config::SchemaForgeConfig;
use crate::error::{ForgeError, JsonBody};
use crate::hooks::{
    run_before_hook, DispatchHook, HookDispatchActor, HookDispatcher, HookInvocation, HooksConfig,
};
use crate::messages::{
    CreateEntity, DeleteEntity, DeleteEntityIf, GetEntity, GetHookDispatcher,
    GetRecordAccessPolicy, GetSchema, GetSchemasBatch, GetTenantConfig, GetVersionedEntity,
    QueryEntities, ReplyChannel, UpdateEntity, UpdateEntityIf,
};
use crate::rules::{
    apply_computed, apply_defaults, build_bindings, check_requires_with_bindings, RuleError,
};
use schema_forge_core::types::HookEvent;
use std::sync::Arc;

#[cfg(feature = "sse")]
use crate::events::Notification;
#[cfg(not(feature = "sse"))]
#[derive(Clone, Default)]
pub(super) struct Notification;

pub(super) fn mutation_notification(
    claims: Option<&Claims>,
    deleted: Option<&Entity>,
) -> Notification {
    #[cfg(feature = "sse")]
    {
        Notification {
            subject: claims.map(|c| c.sub.clone()),
            deleted: deleted.cloned(),
            ..Default::default()
        }
    }
    #[cfg(not(feature = "sse"))]
    {
        let _ = (claims, deleted);
        Notification
    }
}
pub(super) async fn send_mutation<
    M: acton_service::prelude::ActonMessage + Clone + std::fmt::Debug,
>(
    forge: &acton_service::prelude::ActorHandle,
    message: M,
    notification: &Notification,
) -> Result<(), ForgeError> {
    #[cfg(feature = "sse")]
    {
        crate::events::send(forge, message, notification).await
    }
    #[cfg(not(feature = "sse"))]
    {
        let _ = notification;
        forge.send(message).await;
        Ok(())
    }
}
fn notification_event(
    notification: &Notification,
    fallback: impl FnOnce() -> crate::webhook::WebhookEvent,
) -> crate::webhook::WebhookEvent {
    #[cfg(feature = "sse")]
    if let Some(event) = notification.event.get() {
        return event.clone();
    }
    #[cfg(not(feature = "sse"))]
    let _ = notification;
    fallback()
}

// ---------------------------------------------------------------------------
// Validation-rule mapping
// ---------------------------------------------------------------------------

/// Map a [`RuleError`] from CEL `@require` validation onto a [`ForgeError`].
///
/// A definite rejection becomes a 422 `ValidationFailed`; a predicate that
/// could not be evaluated (errored or non-bool) becomes a 422 `ValidationFailed`,
/// preserving the fail-closed contract documented on [`crate::rules`].
fn rule_error_to_forge(err: RuleError) -> ForgeError {
    match err {
        RuleError::Rejected(details) => ForgeError::ValidationFailed { details },
        RuleError::Eval { field, detail } => ForgeError::ValidationFailed {
            details: vec![format!(
                "rule on field '{field}' could not be evaluated: {detail}"
            )],
        },
    }
}

// ---------------------------------------------------------------------------
// Actor request helper
// ---------------------------------------------------------------------------

/// Timeout for actor request-response round-trips.
const ACTOR_TIMEOUT: Duration = Duration::from_secs(5);

/// Await an actor response with a timeout.
///
/// Wraps the common pattern of awaiting a `oneshot::Receiver` with a deadline
/// and mapping both timeout and channel-dropped errors to `ForgeError::Internal`.
pub(super) async fn ask_forge<T>(rx: oneshot::Receiver<T>) -> Result<T, ForgeError> {
    tokio::time::timeout(ACTOR_TIMEOUT, rx)
        .await
        .map_err(|_| ForgeError::Internal {
            message: "forge actor timeout".into(),
        })?
        .map_err(|_| ForgeError::Internal {
            message: "forge actor unavailable".into(),
        })
}

/// Mutations have no reply deadline: submission cannot cancel storage work.
/// A lost reply is an unknown outcome, never evidence of a failed write.
pub(super) async fn await_mutation<T>(rx: oneshot::Receiver<T>) -> Result<T, ForgeError> {
    rx.await.map_err(|_| ForgeError::MutationOutcomeUnknown)
}

/// Actor-owned commit effects. Do not ask ForgeActor from this completion:
/// its scheduler may be draining a batch or a serialized SSE mutation.
struct MutationCompletion {
    after_hook: Option<oneshot::Sender<DispatchHook>>,
    state: AppState<SchemaForgeConfig>,
    schema: SchemaDefinition,
    claims: Option<Claims>,
    headers: HeaderMap,
    dispatcher: Option<Arc<dyn HookDispatcher>>,
    hooks: HooksConfig,
    operation: &'static str,
    before: Option<BTreeMap<String, DynamicValue>>,
    notification: Notification,
}

impl MutationCompletion {
    /// Acquire bounded hook queue admission in the HTTP route, before storage
    /// starts. Commit completion only fills this one-shot payload, so a full
    /// hook mailbox can never make ForgeActor wait on hooks calling it back.
    async fn prepare(mut self) -> Self {
        let event = if self.operation == "delete" {
            HookEvent::AfterDelete
        } else {
            HookEvent::AfterChange
        };
        if self.dispatcher.is_some()
            && self.hooks.enabled
            && self
                .hooks
                .binding_for(self.schema.name.as_str(), event)
                .is_some()
        {
            if let Some(actor) = self.state.actor::<HookDispatchActor>() {
                let (sender, receiver) = oneshot::channel();
                self.after_hook = Some(sender);
                actor
                    .send(crate::hooks::dispatch_actor::DeferredHook::new(
                        self.hooks.clone(),
                        receiver,
                    ))
                    .await;
            } else {
                tracing::warn!(schema = %self.schema.name, "HookDispatchActor not registered; after-hook dispatch dropped");
            }
        }
        self
    }

    async fn finish(self, entity: Entity, backend: Option<Arc<dyn crate::state::DynForgeBackend>>) {
        let deleting = self.operation == "delete";
        let event_type = if deleting {
            "deleted"
        } else if self.operation == "create" {
            "created"
        } else {
            "updated"
        };
        if let (Some(dispatcher), Some(sender)) = (self.dispatcher, self.after_hook) {
            complete_after_hook(
                sender,
                AfterHookCtx {
                    dispatcher,
                    hooks_config: self.hooks,
                    schema: self.schema.clone(),
                    event: if deleting {
                        HookEvent::AfterDelete
                    } else {
                        HookEvent::AfterChange
                    },
                    operation: self.operation.into(),
                    user_id: self.claims.as_ref().map(|c| c.sub.clone()),
                },
                &entity,
                self.before.as_ref(),
            );
        }
        let changed_fields = match &self.before {
            Some(before) => changed_field_names(before, &entity.fields),
            None if deleting => Vec::new(),
            None => entity.fields.keys().cloned().collect(),
        };
        let audit_name = match self.operation {
            "create" => "forge.entity.created",
            "patch" => "forge.entity.patched",
            "delete" => "forge.entity.deleted",
            _ => "forge.entity.updated",
        };
        super::audit::log_forge_event(
            &self.state,
            self.claims.as_ref(),
            &self.headers,
            audit_name,
            if deleting {
                acton_service::audit::AuditSeverity::Warning
            } else {
                acton_service::audit::AuditSeverity::Informational
            },
            serde_json::json!({
                "schema": self.schema.name.as_str(),
                "entity_id": entity.id.as_str(),
                "changed_fields": changed_fields,
                "user": self.claims.as_ref().map(|c| &c.sub),
            }),
        )
        .await;
        let event = notification_event(&self.notification, || {
            let subject = self.claims.as_ref().map(|c| c.sub.as_str());
            match event_type {
                "created" => {
                    crate::webhook::WebhookEvent::from_create(&self.schema, &entity, subject)
                }
                "deleted" => crate::webhook::WebhookEvent::from_delete(
                    self.schema.name.as_str(),
                    entity.id.as_str(),
                    subject,
                ),
                _ => crate::webhook::WebhookEvent::from_update(&self.schema, &entity, subject),
            }
        });
        dispatch_webhook(
            &self.state,
            &self.schema,
            event,
            event_type,
            backend.as_deref(),
        )
        .await;
    }
}

fn mutation_reply<T, F>(
    sender: oneshot::Sender<T>,
    completion: MutationCompletion,
    snapshot: F,
) -> ReplyChannel<T>
where
    F: FnOnce(&T) -> Option<Entity> + Send + Sync + 'static,
{
    ReplyChannel::with_completion(sender, move |result, backend| {
        let entity = snapshot(result);
        sync_wrapper::SyncFuture::new(async move {
            if let Some(entity) = entity {
                completion.finish(entity, backend).await;
            }
        })
    })
}

/// Crate-internal accessor for the compiled Cedar policy store, reused by the
/// export route ([`crate::routes::export`]) which needs the same store to run
/// the distinct `Export{Schema}` authorization check.
pub(crate) async fn fetch_export_policy_store(
    state: &AppState<SchemaForgeConfig>,
) -> Result<std::sync::Arc<crate::authz::PolicyStore>, ForgeError> {
    fetch_policy_store(state).await
}

/// Retrieves the compiled Cedar policy store from the `ForgeActor`.
async fn fetch_policy_store(
    state: &AppState<SchemaForgeConfig>,
) -> Result<std::sync::Arc<crate::authz::PolicyStore>, ForgeError> {
    let forge = state
        .actor::<crate::ForgeActor>()
        .ok_or_else(|| ForgeError::Internal {
            message: "ForgeActor not registered".into(),
        })?;
    let (tx, rx) = oneshot::channel();
    forge
        .send(crate::messages::GetPolicyStore {
            reply: ReplyChannel::new(tx),
        })
        .await;
    ask_forge(rx).await?.ok_or_else(|| ForgeError::Internal {
        message: "Cedar policy store not initialized — InitForge has not run".into(),
    })
}

// A row revision is deliberately not an HTTP representation ETag: response
// shaping, field visibility and read hooks can change without a row write.
const REVISION_HEADER: &str = "entity-revision";
const CONDITION_HEADER: &str = "if-entity-revision";

fn conditional_requested(headers: &HeaderMap) -> bool {
    headers.contains_key(CONDITION_HEADER) || headers.contains_key("if-match")
}

fn conditional_error(error: ConditionalMutationError) -> ForgeError {
    match error {
        ConditionalMutationError::Unsupported => ForgeError::Conflict {
            reason: "conditional_mutation_unsupported",
            message: "Conditional mutations are unavailable for this schema.".into(),
        },
        ConditionalMutationError::InvalidCondition => ForgeError::InvalidQuery {
            message: "Invalid entity revision condition.".into(),
        },
        ConditionalMutationError::Conflict => ForgeError::Conflict {
            reason: "revision_conflict",
            message: "The record changed. Reload it before trying again.".into(),
        },
        ConditionalMutationError::Backend(error) => match error {
            schema_forge_backend::BackendError::EntityNotFound { .. }
            | schema_forge_backend::BackendError::ValidationFailed { .. } => {
                ForgeError::from(error)
            }
            schema_forge_backend::BackendError::UniqueViolation { .. } => ForgeError::Conflict {
                reason: "unique_violation",
                message: "The change conflicts with an existing record.".into(),
            },
            schema_forge_backend::BackendError::ForeignKeyViolation { .. } => {
                ForgeError::Conflict {
                    reason: "foreign_key_violation",
                    message: "The change conflicts with a related record.".into(),
                }
            }
            _ => ForgeError::BackendUnavailable {
                message: "The entity operation could not be completed.".into(),
            },
        },
    }
}

/// Parse only after schema, record and supplied-field authorization. Never
/// include the supplied token or the current revision in an error response.
fn expected_revision(
    headers: &HeaderMap,
    baseline: Option<&EntityRevision>,
) -> Result<Option<EntityRevision>, ForgeError> {
    if headers.contains_key("if-match") {
        return Err(ForgeError::InvalidQuery {
            message: "Use If-Entity-Revision for entity mutations; If-Match is unsupported.".into(),
        });
    }
    let mut values = headers.get_all(CONDITION_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(conditional_error(
            ConditionalMutationError::InvalidCondition,
        ));
    }
    let value = value
        .to_str()
        .map_err(|_| conditional_error(ConditionalMutationError::InvalidCondition))?;
    if value.len() > 128 {
        return Err(conditional_error(
            ConditionalMutationError::InvalidCondition,
        ));
    }
    let expected: EntityRevision = value
        .parse()
        .map_err(|_| conditional_error(ConditionalMutationError::InvalidCondition))?;
    let baseline =
        baseline.ok_or_else(|| conditional_error(ConditionalMutationError::Unsupported))?;
    if &expected != baseline {
        return Err(conditional_error(ConditionalMutationError::Conflict));
    }
    // Bind persistence to the exact row snapshot that passed authorization.
    Ok(Some(baseline.clone()))
}

fn revision_headers(revision: Option<&EntityRevision>) -> Result<HeaderMap, ForgeError> {
    let mut headers = HeaderMap::new();
    if let Some(revision) = revision {
        let value = HeaderValue::from_str(revision.as_str()).map_err(|_| ForgeError::Internal {
            message: "Invalid backend entity revision.".into(),
        })?;
        headers.insert(REVISION_HEADER, value);
        headers.insert(
            "access-control-expose-headers",
            HeaderValue::from_static("Entity-Revision"),
        );
    }
    Ok(headers)
}

/// Unsupported versioned reads may fall back only to establish the ordinary
/// authorization baseline. expected_revision then rejects conditional writes.
async fn load_mutation_baseline(
    forge: &acton_service::prelude::ActorHandle,
    schema: &SchemaName,
    id: &EntityId,
    versioned: bool,
) -> Result<(Entity, Option<EntityRevision>), ForgeError> {
    if versioned {
        let (tx, rx) = oneshot::channel();
        forge
            .send(GetVersionedEntity {
                schema: schema.clone(),
                id: id.clone(),
                reply: ReplyChannel::new(tx),
            })
            .await;
        match ask_forge(rx).await? {
            Ok(result) => return Ok((result.entity, Some(result.revision))),
            Err(ConditionalMutationError::Unsupported) => {}
            Err(error) => return Err(conditional_error(error)),
        }
    }
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetEntity {
            schema: schema.clone(),
            id: id.clone(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    Ok((ask_forge(rx).await?.map_err(ForgeError::from)?, None))
}

pub(super) fn authorize_conditional_fields(
    store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    baseline: &Entity,
    claims: Option<&Claims>,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), ForgeError> {
    for name in fields.keys() {
        if schema
            .field(name)
            .is_some_and(|field| field.field_access().is_some())
        {
            let allowed = crate::authz::authorize_field(
                store,
                claims,
                schema,
                baseline,
                name,
                crate::authz::FieldDirection::Write,
            )
            .is_ok_and(|decision| decision.is_allow());
            if !allowed {
                return Err(ForgeError::Forbidden {
                    message: "Not authorized to modify a supplied field.".into(),
                });
            }
        }
    }
    Ok(())
}

async fn persist_entity_update(
    forge: &acton_service::prelude::ActorHandle,
    entity: Entity,
    expected: Option<EntityRevision>,
    completion: MutationCompletion,
) -> Result<(Entity, Option<EntityRevision>), ForgeError> {
    let notification = completion.notification.clone();
    if let Some(expected) = expected {
        let (tx, rx) = oneshot::channel();
        send_mutation(
            forge,
            UpdateEntityIf {
                entity,
                expected,
                reply: mutation_reply(
                    tx,
                    completion,
                    |result: &Result<
                        schema_forge_backend::conditional::VersionedEntity,
                        ConditionalMutationError,
                    >| result.as_ref().ok().map(|v| v.entity.clone()),
                ),
            },
            &notification,
        )
        .await?;
        let result = await_mutation(rx).await?.map_err(conditional_error)?;
        Ok((result.entity, Some(result.revision)))
    } else {
        let (tx, rx) = oneshot::channel();
        send_mutation(
            forge,
            UpdateEntity {
                entity,
                reply: mutation_reply(
                    tx,
                    completion,
                    |result: &Result<Entity, schema_forge_backend::BackendError>| {
                        result.as_ref().ok().cloned()
                    },
                ),
            },
            &notification,
        )
        .await?;
        Ok((await_mutation(rx).await?.map_err(ForgeError::from)?, None))
    }
}

// ---------------------------------------------------------------------------
// Hook dispatch helpers
// ---------------------------------------------------------------------------

/// Retrieve the hook dispatcher from the actor, or `None` if hooks are
/// globally disabled or no dispatcher was wired at init time. Returns
/// `None` (not an error) so callers can short-circuit with no extra cost
/// on the hot path when hooks are not in use.
async fn fetch_hook_dispatcher(
    forge: &acton_service::prelude::ActorHandle,
) -> Option<Arc<dyn HookDispatcher>> {
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetHookDispatcher {
            reply: ReplyChannel::new(tx),
        })
        .await;
    ask_forge(rx).await.ok().flatten()
}

/// Build a `HookInvocation` for the given schema, event, operation, and
/// field snapshot.
fn build_invocation(
    schema: &SchemaDefinition,
    event: HookEvent,
    operation: &str,
    user: Option<&Claims>,
    entity_id: Option<String>,
    fields: &BTreeMap<String, DynamicValue>,
) -> HookInvocation {
    HookInvocation {
        schema: schema.name.as_str().to_string(),
        event,
        operation: operation.to_string(),
        user_id: user.map(|c| c.sub.clone()),
        entity_id,
        fields: fields.clone(),
        changed_fields: Vec::new(),
        previous: BTreeMap::new(),
    }
}

/// Context bundle for [`apply_before_hook`]. Groups the per-request
/// parameters that are constant across a hook call so the helper does
/// not balloon into a wide argument list.
struct BeforeHookCtx<'a> {
    dispatcher: &'a dyn HookDispatcher,
    hooks_config: &'a HooksConfig,
    schema: &'a SchemaDefinition,
    event: HookEvent,
    operation: &'a str,
    user: Option<&'a Claims>,
    entity_id: Option<String>,
}

/// Run a `before_*` hook on a mutable field map. If the hook returns
/// modified fields, replaces the entries in-place. Propagates aborts as
/// [`ForgeError::HookAborted`] and required-hook errors as
/// [`ForgeError::HookUnavailable`].
async fn apply_before_hook(
    ctx: BeforeHookCtx<'_>,
    fields: &mut BTreeMap<String, DynamicValue>,
) -> Result<(), ForgeError> {
    let invocation = build_invocation(
        ctx.schema,
        ctx.event,
        ctx.operation,
        ctx.user,
        ctx.entity_id,
        fields,
    );
    let outcome = run_before_hook(ctx.dispatcher, ctx.hooks_config, invocation)
        .await
        .map_err(ForgeError::from)?;
    if let Some(outcome) = outcome {
        if let Some(modified) = outcome.modified_fields {
            for (k, v) in modified {
                let coerced = match ctx.schema.field(&k) {
                    Some(field_def) => {
                        coerce_dynamic_value_with_type_hint(v, &field_def.field_type).map_err(
                            |reason| ForgeError::HookAborted {
                                reason: format!(
                            "hook returned invalid value for field '{k}' of type {}: {reason}",
                            field_def.field_type
                        ),
                            },
                        )?
                    }
                    // Unknown field name from hook: pass through. Backend
                    // validation already rejects unknown fields, so behavior
                    // is unchanged from before this coercion was added.
                    None => v,
                };
                fields.insert(k, coerced);
            }
        }
    }
    Ok(())
}

/// Run a blocking read hook (`before_read` or `after_read`) using the
/// `before` dispatch path. Read-side hooks need to be blocking so the
/// route handler can apply field-level modifications (e.g. redaction)
/// or honor an abort. Both events route through `dispatcher.call_before`
/// to share the modify/abort response shape.
///
/// Returns `Ok(())` if the hook is not configured or if it ran cleanly.
/// Mutates `fields` in place when the hook returns modifications.
async fn apply_read_hook(
    ctx: BeforeHookCtx<'_>,
    fields: &mut BTreeMap<String, DynamicValue>,
) -> Result<(), ForgeError> {
    // Early exit when this schema has no hook for this specific event —
    // avoids paying any per-call cost in the common case.
    if ctx.schema.hook_for(ctx.event).is_none() {
        return Ok(());
    }
    apply_before_hook(ctx, fields).await
}

/// Owned parameter bundle for [`complete_after_hook`].
///
/// Everything is owned and `'static`-friendly because the dispatch is
/// handed off to [`HookDispatchActor`] for asynchronous execution under
/// acton-reactive supervision.
struct AfterHookCtx {
    dispatcher: Arc<dyn HookDispatcher>,
    hooks_config: HooksConfig,
    schema: SchemaDefinition,
    event: HookEvent,
    operation: String,
    user_id: Option<String>,
}

/// Fill a hook reservation after successful storage completion. Sending a
/// oneshot payload cannot wait for actor mailbox capacity.
fn complete_after_hook(
    sender: oneshot::Sender<DispatchHook>,
    ctx: AfterHookCtx,
    entity: &Entity,
    before: Option<&BTreeMap<String, DynamicValue>>,
) {
    let mut invocation = HookInvocation {
        schema: ctx.schema.name.as_str().to_string(),
        event: ctx.event,
        operation: ctx.operation,
        user_id: ctx.user_id,
        entity_id: Some(entity.id.as_str().to_string()),
        fields: entity.fields.clone(),
        changed_fields: Vec::new(),
        previous: BTreeMap::new(),
    };
    if let Some(before) = before {
        invocation = invocation.with_changes(before);
    }
    if sender
        .send(DispatchHook {
            invocation,
            dispatcher: Some(ctx.dispatcher),
            config: ctx.hooks_config,
        })
        .is_err()
    {
        tracing::warn!("reserved after-hook receiver unavailable after commit");
    }
}

// ---------------------------------------------------------------------------
// Webhook dispatch helper
// ---------------------------------------------------------------------------

/// Fire webhook notifications for a CRUD event, if the schema has webhooks enabled.
///
/// This is non-blocking: webhook delivery happens in background tasks.
async fn dispatch_webhook(
    state: &AppState<SchemaForgeConfig>,
    schema_def: &SchemaDefinition,
    event: crate::webhook::WebhookEvent,
    event_type: &str,
    backend: Option<&dyn crate::state::DynForgeBackend>,
) {
    let webhook_config = &state.config().custom.schema_forge.webhooks;
    let dispatcher = match crate::webhook::get_dispatcher(webhook_config) {
        Some(d) => d,
        None => return,
    };

    if !schema_def.has_webhooks() {
        return;
    }
    if !schema_def.webhook_events().contains(&event_type) {
        return;
    }

    // Resolve subscriptions: DSL inline + runtime (via actor query)
    let mut subs = Vec::new();

    // 1. Inline DSL subscription
    if let Some(schema_forge_core::types::Annotation::Webhook {
        url: Some(url),
        secret,
        ..
    }) = schema_def.webhook_annotation()
    {
        subs.push(crate::webhook::ResolvedSubscription {
            url: url.clone(),
            secret: secret.clone(),
            retry_count: None,
            timeout_seconds: None,
        });
    }

    match runtime_webhook_subscriptions(state, schema_def, backend).await {
        Ok(result) => subs.extend(
            result
                .entities
                .iter()
                .filter_map(|entity| resolve_runtime_subscription(entity, event_type)),
        ),
        Err(error) => tracing::warn!(%error, "runtime webhook subscriptions unavailable"),
    }

    if !subs.is_empty() {
        dispatcher.dispatch(event, subs);
    }
}

/// Committed writes query storage directly to avoid a back-edge into their
/// actor. A no-op PATCH runs in the route and may use the actor safely.
async fn runtime_webhook_subscriptions(
    state: &AppState<SchemaForgeConfig>,
    schema: &SchemaDefinition,
    backend: Option<&dyn crate::state::DynForgeBackend>,
) -> Result<schema_forge_backend::entity::QueryResult, ForgeError> {
    let name = SchemaName::new("WebhookSubscription").map_err(|error| ForgeError::Internal {
        message: error.to_string(),
    })?;
    let forge = state.actor::<ForgeActor>();
    let definition = if let Some(backend) = backend {
        backend
            .load_schema_metadata(&name)
            .await
            .map_err(ForgeError::from)?
    } else if let Some(forge) = &forge {
        let (tx, rx) = oneshot::channel();
        forge
            .send(GetSchema {
                name: name.to_string(),
                reply: ReplyChannel::new(tx),
            })
            .await;
        ask_forge(rx).await?
    } else {
        None
    };
    let Some(definition) = definition else {
        return Ok(schema_forge_backend::entity::QueryResult::new(vec![], None));
    };
    let query = schema_forge_core::query::Query::new(definition.id).with_filter(Filter::and(vec![
        Filter::eq(
            FieldPath::parse("target_schema").unwrap(),
            DynamicValue::Text(schema.name.to_string()),
        ),
        Filter::eq(
            FieldPath::parse("active").unwrap(),
            DynamicValue::Boolean(true),
        ),
    ]));
    if let Some(backend) = backend {
        return backend.query(&query).await.map_err(ForgeError::from);
    }
    let forge = forge.ok_or_else(|| ForgeError::Internal {
        message: "ForgeActor not registered".into(),
    })?;
    let (tx, rx) = oneshot::channel();
    forge
        .send(QueryEntities {
            query,
            reply: ReplyChannel::new(tx),
        })
        .await;
    ask_forge(rx).await?.map_err(ForgeError::from)
}

/// Convert a WebhookSubscription entity to a ResolvedSubscription.
fn resolve_runtime_subscription(
    entity: &Entity,
    event_type: &str,
) -> Option<crate::webhook::ResolvedSubscription> {
    // Check event filter
    if let Some(DynamicValue::Array(events)) = entity.fields.get("events") {
        if !events.is_empty()
            && !events
                .iter()
                .any(|e| matches!(e, DynamicValue::Text(t) if t == event_type))
        {
            return None;
        }
    }

    let url = match entity.fields.get("url") {
        Some(DynamicValue::Text(u)) => u.clone(),
        _ => return None,
    };
    let secret = match entity.fields.get("secret") {
        Some(DynamicValue::Text(s)) if !s.is_empty() => Some(s.clone()),
        _ => None,
    };
    let retry_count = match entity.fields.get("retry_count") {
        Some(DynamicValue::Integer(n)) => Some(*n as u32),
        _ => None,
    };
    let timeout_seconds = match entity.fields.get("timeout_seconds") {
        Some(DynamicValue::Integer(n)) => Some(*n as u32),
        _ => None,
    };

    Some(crate::webhook::ResolvedSubscription {
        url,
        secret,
        retry_count,
        timeout_seconds,
    })
}

// ---------------------------------------------------------------------------
// Request/Response types
// ---------------------------------------------------------------------------

/// Request body for creating/updating an entity.
#[derive(Debug, Deserialize)]
pub struct EntityRequest {
    /// The entity fields as a JSON map.
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// Response for a single entity.
#[derive(Debug, Serialize)]
pub struct EntityResponse {
    /// The entity ID.
    pub id: String,
    /// The schema name.
    pub schema: String,
    /// The entity fields.
    pub fields: serde_json::Map<String, serde_json::Value>,
    /// Cedar-derived per-entity permissions for the calling user. Set on
    /// read paths (`GET` list/detail) so the client can render row-level
    /// affordances honestly; absent on write responses where the caller's
    /// authority is implicit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<EntityPermissions>,
}

/// Response for entity list/query.
#[derive(Debug, Serialize)]
pub struct ListEntitiesResponse {
    /// The entities.
    pub entities: Vec<EntityResponse>,
    /// The count of entities in this response.
    pub count: usize,
    /// The total count of readable matching entities before pagination, if requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_count: Option<usize>,
    /// Schema-level permissions for the caller, populated on read paths so
    /// the client can render the "New" affordance without round-tripping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<SchemaPermissions>,
}

/// Request body for POST query endpoint.
#[derive(Debug, Deserialize)]
pub struct EntityQueryBody {
    /// Raw JSON filter — converted to `Filter` using schema type hints.
    #[serde(default)]
    pub filter: Option<serde_json::Value>,
    /// Sort clauses.
    #[serde(default)]
    pub sort: Option<Vec<SortClause>>,
    /// Maximum number of entities to return.
    #[serde(default)]
    pub limit: Option<usize>,
    /// Number of entities to skip.
    #[serde(default)]
    pub offset: Option<usize>,
    /// Field projection — only return these fields in the response.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// Resolve relation display fields. Defaults to `true` so the
    /// generated site gets human-readable relation labels without
    /// extra client-side fetches; set to `false` to skip the batched
    /// IN-query for API-only consumers that don't need the labels.
    #[serde(default = "default_true_bool")]
    pub resolve: bool,
    /// Whether to compute `total_count`. Defaults to `true` for backward
    /// compatibility with paginating UIs. Set to `false` to skip the
    /// full authorization scan when the caller only needs the requested page.
    #[serde(default = "default_true_bool")]
    pub count: bool,
}

const fn default_true_bool() -> bool {
    true
}

/// A single sort clause in a POST query body.
#[derive(Debug, Deserialize)]
pub struct SortClause {
    /// Field name (supports dotted paths).
    pub field: String,
    /// Sort direction: "asc" or "desc". Defaults to "asc".
    #[serde(default, alias = "direction")]
    pub order: Option<String>,
}

// ---------------------------------------------------------------------------
// Conversion helpers (pure functions)
// ---------------------------------------------------------------------------

/// Conversion mode for [`json_to_entity_fields_with_mode`].
///
/// Determines whether required-field validation runs. PUT semantics demand
/// a complete entity payload, so any required field missing from the body
/// is a validation error. PATCH semantics merge a partial payload onto an
/// existing entity, so unspecified fields are intentionally absent and
/// must not trip the required-field check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionMode {
    /// Full-replacement payload (POST, PUT). Enforces required fields.
    Replace,
    /// Partial payload (PATCH). Skips required-field validation; the
    /// caller is expected to merge the converted fields onto an
    /// existing entity.
    Merge,
}

/// Convert a JSON field map to `DynamicValue` fields using schema type information.
///
/// Pure function: no I/O. Returns a list of validation errors if any fields
/// fail type conversion. Equivalent to
/// `json_to_entity_fields_with_mode(schema, json_fields, ConversionMode::Replace)`.
pub fn json_to_entity_fields(
    schema: &SchemaDefinition,
    json_fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, DynamicValue>, Vec<String>> {
    json_to_entity_fields_with_mode(schema, json_fields, ConversionMode::Replace)
}

/// Convert a JSON field map to `DynamicValue` fields using schema type
/// information, controlling whether required-field validation runs via
/// [`ConversionMode`].
///
/// Pure function: no I/O. In [`ConversionMode::Merge`] (PATCH), only the
/// fields actually present in `json_fields` are validated for type
/// correctness — missing required fields are not flagged because the
/// caller will merge the result onto an existing entity that already
/// satisfies the schema's required-field invariants.
pub fn json_to_entity_fields_with_mode(
    schema: &SchemaDefinition,
    json_fields: &serde_json::Map<String, serde_json::Value>,
    mode: ConversionMode,
) -> Result<BTreeMap<String, DynamicValue>, Vec<String>> {
    let mut fields = BTreeMap::new();
    let mut errors = Vec::new();

    for (key, value) in json_fields {
        // Look up the field type in the schema for guidance
        let field_def = schema.field(key);

        // Reject writes to derived inverse collection fields. They have
        // no physical column and are resolved at read time by querying
        // the child table filtered by its FK pointing back at us.
        if let Some(def) = field_def {
            if def.is_derived() {
                errors.push(format!(
                    "field '{key}': is a derived inverse collection — write to \
                     the child schema's foreign-key field instead"
                ));
                continue;
            }
        }

        let dynamic_value = if let Some(def) = field_def {
            convert_json_with_type_hint(value, &def.field_type)
        } else {
            if key != "_tenant" || !schema.is_tenanted() {
                errors.push(format!("unknown field '{key}'"));
                continue;
            }
            convert_json_with_type_hint(
                value,
                &FieldType::Text(schema_forge_core::types::TextConstraints::unconstrained()),
            )
        };

        match dynamic_value {
            Ok(dv) => {
                fields.insert(key.clone(), dv);
            }
            Err(msg) => {
                errors.push(format!("field '{key}': {msg}"));
            }
        }
    }

    // Check for required fields that are missing — only in Replace mode.
    // PATCH explicitly tolerates partial payloads. Derived fields are
    // virtual and are never a legitimate source of "missing required".
    if mode == ConversionMode::Replace {
        for field_def in &schema.fields {
            if field_def.is_derived() {
                continue;
            }
            if field_def.is_required() && !json_fields.contains_key(field_def.name.as_str()) {
                errors.push(format!(
                    "required field '{}' is missing (PUT requires a complete entity; \
                     use PATCH for partial updates)",
                    field_def.name.as_str()
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(fields)
    } else {
        Err(errors)
    }
}

/// Convert a JSON value to a DynamicValue using the field type as a hint.
/// Enforce a `bytes` field's optional `max_size` fail-closed.
///
/// An oversized value is rejected with an actionable message (the caller maps
/// this to a 422), never truncated or silently accepted.
fn enforce_bytes_max_size(bytes: &[u8], max_size: Option<usize>) -> Result<(), String> {
    match max_size {
        Some(max) if bytes.len() > max => Err(ConstraintViolation::BytesTooLarge {
            len: bytes.len(),
            max,
        }
        .to_string()),
        _ => Ok(()),
    }
}

/// Concrete Cedar authorization is mandatory even when an operator supplies
/// an additional record policy. Transport middleware is defense in depth.
fn require_entity_action(
    store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    claims: Option<&Claims>,
    entity: &Entity,
    action: ActionVerb,
) -> Result<(), ForgeError> {
    let permitted = authorize(store, claims, action, schema, Some(entity))
        .is_ok_and(|decision| decision.is_allow() && decision.errors.is_empty());
    if permitted {
        Ok(())
    } else {
        Err(ForgeError::Forbidden {
            message: "not authorized for this entity".into(),
        })
    }
}

/// Reevaluate retained input against the resource after every denied-field removal.
/// Each pass removes keys, so authorization reaches a stable result in finite time.
fn filter_update_input(
    store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    claims: Option<&Claims>,
    existing: &Entity,
    supplied: &mut Entity,
) -> Result<(), ForgeError> {
    loop {
        let mut candidate = existing.clone();
        candidate.fields.extend(supplied.fields.clone());
        let before = supplied.fields.len();
        filter_patch_fields(store, supplied, &candidate, schema, claims)?;
        if supplied.fields.len() == before {
            return Ok(());
        }
    }
}

fn filter_create_input(
    store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    claims: Option<&Claims>,
    supplied: &mut Entity,
) -> Result<(), ForgeError> {
    loop {
        let mut denied = Vec::new();
        for name in supplied.fields.keys() {
            if schema
                .field(name)
                .is_none_or(|field| field.has_owner() || field.field_access().is_none())
            {
                continue;
            }
            let decision =
                crate::authz::engine::authorize_input_field(store, claims, schema, supplied, name)
                    .map_err(|_| ForgeError::Forbidden {
                        message: "Could not authorize a supplied field.".into(),
                    })?;
            if !decision.errors.is_empty() {
                return Err(ForgeError::Forbidden {
                    message: "Could not authorize a supplied field.".into(),
                });
            }
            if !decision.is_allow() {
                denied.push(name.clone());
            }
        }
        if denied.is_empty() {
            return Ok(());
        }
        for name in denied {
            supplied.fields.remove(&name);
        }
    }
}

/// Reject missing or null required fields after server values have been applied.
pub(crate) fn validate_required_fields(
    schema: &SchemaDefinition,
    fields: &BTreeMap<String, DynamicValue>,
) -> Result<(), ForgeError> {
    let details: Vec<_> = schema
        .fields
        .iter()
        .filter(|field| !field.is_derived() && field.is_required())
        .filter(|field| {
            matches!(
                fields.get(field.name.as_str()),
                None | Some(DynamicValue::Null)
            )
        })
        .map(|field| {
            format!(
                "required field '{}' is missing or null",
                field.name.as_str()
            )
        })
        .collect();
    if details.is_empty() {
        Ok(())
    } else {
        Err(ForgeError::ValidationFailed { details })
    }
}

/// Check every value in a write against the constraints declared on its
/// field's type, collecting all violations into a single 422.
///
/// Runs at the last seam before the backend, which is what makes it
/// complete: by this point the field map holds client JSON, `@default` and
/// `@compute` rule output, server-injected columns, and anything a
/// `before_*` hook substituted. Checking earlier would leave the later
/// sources unguarded, and an unguarded violation reaches the database, whose
/// refusal arrives as an untyped driver error and surfaces as a 502 — a
/// retryable status for a request that can never succeed. See #133.
///
/// Values whose names are not in the schema (`_tenant` and friends) carry no
/// declared constraints and are skipped.
fn check_field_constraints(
    schema: &SchemaDefinition,
    fields: &BTreeMap<String, DynamicValue>,
) -> Result<(), ForgeError> {
    let details: Vec<String> = fields
        .iter()
        .filter_map(|(name, value)| {
            let field_def = schema.field(name)?;
            field_def
                .field_type
                .check_value(value)
                .err()
                .map(|violation| format!("field '{name}': {violation}"))
        })
        .collect();
    if details.is_empty() {
        Ok(())
    } else {
        Err(ForgeError::ValidationFailed { details })
    }
}

fn convert_json_with_type_hint(
    value: &serde_json::Value,
    field_type: &FieldType,
) -> Result<DynamicValue, String> {
    match field_type {
        FieldType::Text(_) | FieldType::RichText => match value {
            serde_json::Value::String(s) => Ok(DynamicValue::Text(s.clone())),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            other => Ok(DynamicValue::Text(other.to_string())),
        },
        FieldType::Integer(_) => match value {
            serde_json::Value::Number(n) => n
                .as_i64()
                .map(DynamicValue::Integer)
                .ok_or_else(|| format!("expected integer, got {value}")),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected integer, got {value}")),
        },
        FieldType::Float(_) => match value {
            serde_json::Value::Number(n) => n
                .as_f64()
                .map(DynamicValue::Float)
                .ok_or_else(|| format!("expected float, got {value}")),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected float, got {value}")),
        },
        FieldType::Boolean => match value {
            serde_json::Value::Bool(b) => Ok(DynamicValue::Boolean(*b)),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected boolean, got {value}")),
        },
        FieldType::DateTime => match value {
            serde_json::Value::String(s) => {
                // Try to parse as a DateTime
                s.parse::<chrono::DateTime<chrono::Utc>>()
                    .map(DynamicValue::DateTime)
                    .map_err(|e| format!("invalid datetime '{s}': {e}"))
            }
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected datetime string, got {value}")),
        },
        FieldType::Duration => match value {
            serde_json::Value::String(s) => schema_forge_core::types::parse_go_duration(s)
                .map(DynamicValue::Duration)
                .map_err(|e| format!("invalid duration '{s}': {e}")),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected duration string, got {value}")),
        },
        FieldType::Bytes(constraints) => match value {
            serde_json::Value::String(s) => {
                let bytes = schema_forge_core::types::decode_standard(s)
                    .map_err(|e| format!("invalid base64 bytes: {e}"))?;
                enforce_bytes_max_size(&bytes, constraints.max_size)?;
                Ok(DynamicValue::Bytes(bytes))
            }
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected base64 bytes string, got {value}")),
        },
        FieldType::Enum(_) => match value {
            serde_json::Value::String(s) => Ok(DynamicValue::Enum(s.clone())),
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected enum string, got {value}")),
        },
        FieldType::Json => Ok(DynamicValue::Json(value.clone())),
        FieldType::Relation {
            target: _,
            cardinality,
        } => match value {
            serde_json::Value::String(s) => {
                let entity_id = EntityId::parse(s)
                    .map_err(|e| format!("invalid entity reference '{s}': {e}"))?;
                Ok(DynamicValue::Ref(entity_id))
            }
            serde_json::Value::Array(arr) if matches!(cardinality, Cardinality::Many) => {
                let ids = arr
                    .iter()
                    .map(|v| {
                        if let serde_json::Value::String(s) = v {
                            EntityId::parse(s)
                                .map_err(|e| format!("invalid entity reference '{s}': {e}"))
                        } else {
                            Err(format!("expected string entity reference, got {v}"))
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(DynamicValue::RefArray(ids))
            }
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected entity reference string, got {value}")),
        },
        FieldType::Array(inner) => match value {
            serde_json::Value::Array(arr) => {
                let items = arr
                    .iter()
                    .map(|v| convert_json_with_type_hint(v, inner))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(DynamicValue::Array(items))
            }
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected array, got {value}")),
        },
        FieldType::Composite(definitions) => {
            match value {
                serde_json::Value::Object(object) => {
                    let mut fields = BTreeMap::new();
                    for (name, value) in object {
                        let definition = definitions
                            .iter()
                            .find(|field| field.name.as_str() == name)
                            .ok_or_else(|| format!("undeclared composite field '{name}'"))?;
                        if definition.is_hidden() {
                            return Err(format!("composite field '{name}' cannot be set via the API (marked @hidden)"));
                        }
                        let converted = convert_json_with_type_hint(value, &definition.field_type)
                            .map_err(|error| format!("{name}: {error}"))?;
                        fields.insert(name.clone(), converted);
                    }
                    Ok(DynamicValue::Composite(fields))
                }
                serde_json::Value::Null => Ok(DynamicValue::Null),
                _ => Err(format!("expected composite object, got {value}")),
            }
        }
        FieldType::Map {
            value: value_type, ..
        } => match value {
            serde_json::Value::Object(obj) => {
                // Open string keys; every value is validated against the
                // homogeneous value type (fail-closed on a mismatch).
                let mut map = BTreeMap::new();
                for (k, v) in obj {
                    map.insert(k.clone(), convert_json_with_type_hint(v, value_type)?);
                }
                Ok(DynamicValue::Map(map))
            }
            serde_json::Value::Null => Ok(DynamicValue::Null),
            _ => Err(format!("expected map object, got {value}")),
        },
        _ => convert_json_untyped(value),
    }
}

/// Convert a JSON value to a DynamicValue without type hints.
fn convert_json_untyped(value: &serde_json::Value) -> Result<DynamicValue, String> {
    match value {
        serde_json::Value::Null => Ok(DynamicValue::Null),
        serde_json::Value::Bool(b) => Ok(DynamicValue::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(DynamicValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(DynamicValue::Float(f))
            } else {
                Ok(DynamicValue::Text(n.to_string()))
            }
        }
        serde_json::Value::String(s) => Ok(DynamicValue::Text(s.clone())),
        serde_json::Value::Array(arr) => {
            let items: Result<Vec<_>, _> = arr.iter().map(convert_json_untyped).collect();
            Ok(DynamicValue::Array(items?))
        }
        serde_json::Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (k, v) in map {
                btree.insert(k.clone(), convert_json_untyped(v)?);
            }
            Ok(DynamicValue::Composite(btree))
        }
    }
}

/// Coerce a [`DynamicValue`] against a schema [`FieldType`], parsing
/// stringly-typed values into their typed counterparts.
///
/// Mirrors [`convert_json_with_type_hint`], but operates on `DynamicValue`
/// inputs. The primary use case is the hook dispatcher's response-merge
/// step: gRPC responses deliver `datetime`/`enum`/`relation` fields as
/// proto `string` (per the wire contract in `docs/hooks-reference.md`
/// §3.4), which arrives here as [`DynamicValue::Text`]. Without this
/// coercion, text values are bound against typed Postgres columns and
/// the write fails with a type mismatch.
fn coerce_dynamic_value_with_type_hint(
    value: DynamicValue,
    field_type: &FieldType,
) -> Result<DynamicValue, String> {
    match field_type {
        FieldType::Text(_) | FieldType::RichText => match value {
            DynamicValue::Text(_) | DynamicValue::Null => Ok(value),
            other => Ok(DynamicValue::Text(other.to_string())),
        },
        FieldType::Integer(_) => match value {
            DynamicValue::Integer(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => s
                .parse::<i64>()
                .map(DynamicValue::Integer)
                .map_err(|e| format!("invalid integer '{s}': {e}")),
            other => Err(format!("expected integer, got {other}")),
        },
        FieldType::Float(_) => match value {
            DynamicValue::Float(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Integer(i) => Ok(DynamicValue::Float(i as f64)),
            DynamicValue::Text(s) => s
                .parse::<f64>()
                .map(DynamicValue::Float)
                .map_err(|e| format!("invalid float '{s}': {e}")),
            other => Err(format!("expected float, got {other}")),
        },
        FieldType::Boolean => match value {
            DynamicValue::Boolean(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => s
                .parse::<bool>()
                .map(DynamicValue::Boolean)
                .map_err(|e| format!("invalid boolean '{s}': {e}")),
            other => Err(format!("expected boolean, got {other}")),
        },
        FieldType::DateTime => match value {
            DynamicValue::DateTime(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => s
                .parse::<chrono::DateTime<chrono::Utc>>()
                .map(DynamicValue::DateTime)
                .map_err(|e| format!("invalid datetime '{s}': {e}")),
            other => Err(format!("expected datetime, got {other}")),
        },
        FieldType::Duration => match value {
            DynamicValue::Duration(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => schema_forge_core::types::parse_go_duration(&s)
                .map(DynamicValue::Duration)
                .map_err(|e| format!("invalid duration '{s}': {e}")),
            other => Err(format!("expected duration, got {other}")),
        },
        FieldType::Bytes(constraints) => match value {
            DynamicValue::Null => Ok(value),
            DynamicValue::Bytes(ref b) => {
                enforce_bytes_max_size(b, constraints.max_size)?;
                Ok(value)
            }
            DynamicValue::Text(s) => {
                let bytes = schema_forge_core::types::decode_standard(&s)
                    .map_err(|e| format!("invalid base64 bytes: {e}"))?;
                enforce_bytes_max_size(&bytes, constraints.max_size)?;
                Ok(DynamicValue::Bytes(bytes))
            }
            other => Err(format!("expected bytes, got {other}")),
        },
        FieldType::Enum(_) => match value {
            DynamicValue::Enum(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => Ok(DynamicValue::Enum(s)),
            other => Err(format!("expected enum, got {other}")),
        },
        FieldType::Json => Ok(value),
        FieldType::Relation { cardinality, .. } => match value {
            DynamicValue::Ref(_) | DynamicValue::RefArray(_) | DynamicValue::Null => Ok(value),
            DynamicValue::Text(s) => EntityId::parse(&s)
                .map(DynamicValue::Ref)
                .map_err(|e| format!("invalid entity reference '{s}': {e}")),
            DynamicValue::Array(items) if matches!(cardinality, Cardinality::Many) => {
                let ids = items
                    .into_iter()
                    .map(|item| match item {
                        DynamicValue::Text(s) => EntityId::parse(&s)
                            .map_err(|e| format!("invalid entity reference '{s}': {e}")),
                        DynamicValue::Ref(id) => Ok(id),
                        other => Err(format!("expected entity reference, got {other}")),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(DynamicValue::RefArray(ids))
            }
            other => Err(format!("expected entity reference, got {other}")),
        },
        FieldType::Array(inner) => match value {
            DynamicValue::Array(items) => {
                let coerced = items
                    .into_iter()
                    .map(|item| coerce_dynamic_value_with_type_hint(item, inner))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(DynamicValue::Array(coerced))
            }
            DynamicValue::Null => Ok(DynamicValue::Null),
            other => Err(format!("expected array, got {other}")),
        },
        FieldType::Composite(definitions) => match value {
            DynamicValue::Composite(values) => {
                let mut fields = BTreeMap::new();
                for (name, value) in values {
                    let definition = definitions
                        .iter()
                        .find(|field| field.name.as_str() == name)
                        .ok_or_else(|| format!("undeclared composite field '{name}'"))?;
                    let converted =
                        coerce_dynamic_value_with_type_hint(value, &definition.field_type)
                            .map_err(|error| format!("{name}: {error}"))?;
                    fields.insert(name, converted);
                }
                Ok(DynamicValue::Composite(fields))
            }
            DynamicValue::Null => Ok(DynamicValue::Null),
            other => Err(format!("expected composite, got {other}")),
        },
        FieldType::Map {
            value: value_type, ..
        } => match value {
            DynamicValue::Map(map) | DynamicValue::Composite(map) => {
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    out.insert(k, coerce_dynamic_value_with_type_hint(v, value_type)?);
                }
                Ok(DynamicValue::Map(out))
            }
            DynamicValue::Null => Ok(DynamicValue::Null),
            other => Err(format!("expected map, got {other}")),
        },
        // `FieldType` is `#[non_exhaustive]`; future variants pass through.
        _ => Ok(value),
    }
}

/// Convert an `Entity` to an `EntityResponse`, stripping `@hidden` fields.
fn entity_to_response(entity: &Entity, schema: &SchemaDefinition) -> EntityResponse {
    crate::conversions::entity_to_response(entity, schema)
}

/// Reject any client-supplied request body that names a `@hidden` field.
///
/// `@hidden` fields are out-of-band: they're populated by privileged
/// internal consumers (like `EntityAuthStore` writing a `password_hash`)
/// and must never accept input from a user-facing endpoint. This guard
/// lives at the request-deserialization boundary so `create`, `update`,
/// and `patch` all share the same enforcement.
pub(super) fn reject_hidden_fields_in_body(
    schema: &SchemaDefinition,
    body_fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), ForgeError> {
    let offenders: Vec<String> = body_fields
        .keys()
        .filter(|name| schema.field(name).map(|f| f.is_hidden()).unwrap_or(false))
        .cloned()
        .collect();
    if offenders.is_empty() {
        Ok(())
    } else {
        Err(ForgeError::ValidationFailed {
            details: vec![format!(
                "fields cannot be set via the API (marked @hidden): {}",
                offenders.join(", ")
            )],
        })
    }
}

/// Convert a `DynamicValue` to a JSON value.
#[cfg(test)]
fn dynamic_value_to_json(value: &DynamicValue) -> serde_json::Value {
    crate::conversions::dynamic_value_to_json(value)
}

/// Validate and parse a schema name from a path parameter.
fn validate_schema_name(name: &str) -> Result<SchemaName, ForgeError> {
    SchemaName::new(name).map_err(|_| ForgeError::InvalidSchemaName {
        name: name.to_string(),
    })
}

/// Convert a raw JSON value into a `Filter` using schema type hints.
///
/// Accepts a JSON object with `"op"`, `"field"`, `"value"` / `"values"` / `"filters"` / `"filter"` keys.
/// Values are plain JSON primitives — types are inferred from schema field definitions.
pub fn json_to_filter(
    value: &serde_json::Value,
    schema: &SchemaDefinition,
) -> Result<Filter, Vec<String>> {
    let obj = value
        .as_object()
        .ok_or_else(|| vec!["filter must be a JSON object".to_string()])?;

    let op = obj
        .get("op")
        .and_then(|v| v.as_str())
        .ok_or_else(|| vec!["filter must have an 'op' field".to_string()])?;

    match op {
        "and" | "or" => {
            let filters_val = obj
                .get("filters")
                .ok_or_else(|| vec![format!("'{op}' filter must have a 'filters' array")])?;
            let arr = filters_val
                .as_array()
                .ok_or_else(|| vec![format!("'{op}' filter 'filters' must be an array")])?;
            let mut filters = Vec::new();
            let mut errors = Vec::new();
            for item in arr {
                match json_to_filter(item, schema) {
                    Ok(f) => filters.push(f),
                    Err(errs) => errors.extend(errs),
                }
            }
            if !errors.is_empty() {
                return Err(errors);
            }
            Ok(if op == "and" {
                Filter::and(filters)
            } else {
                Filter::or(filters)
            })
        }
        "not" => {
            let inner = obj
                .get("filter")
                .ok_or_else(|| vec!["'not' filter must have a 'filter' field".to_string()])?;
            let f = json_to_filter(inner, schema)?;
            Ok(Filter::negate(f))
        }
        // Leaf operators
        "eq" | "ne" | "gt" | "gte" | "lt" | "lte" | "contains" | "startswith" | "in" => {
            let field_str = obj
                .get("field")
                .and_then(|v| v.as_str())
                .ok_or_else(|| vec![format!("'{op}' filter must have a 'field' string")])?;
            let path = FieldPath::parse(field_str)
                .map_err(|e| vec![format!("invalid field path '{field_str}': {e}")])?;
            // A traversed leaf has the target field's type, not its root
            // relation type. Keep it untyped until path authorization rejects
            // unsupported traversal at the caller query boundary.
            let field_type = if path.is_simple() {
                schema.field(path.root()).map(|fd| &fd.field_type)
            } else {
                None
            };

            match op {
                "contains" => {
                    let val = obj.get("value").and_then(|v| v.as_str()).ok_or_else(|| {
                        vec!["'contains' filter 'value' must be a string".to_string()]
                    })?;
                    Ok(Filter::contains(path, val))
                }
                "startswith" => {
                    let val = obj.get("value").and_then(|v| v.as_str()).ok_or_else(|| {
                        vec!["'startswith' filter 'value' must be a string".to_string()]
                    })?;
                    Ok(Filter::starts_with(path, val))
                }
                "in" => {
                    let values_val =
                        obj.get("values")
                            .or_else(|| obj.get("value"))
                            .ok_or_else(|| {
                                vec!["'in' filter must have a 'values' array".to_string()]
                            })?;
                    let arr = values_val
                        .as_array()
                        .ok_or_else(|| vec!["'in' filter 'values' must be an array".to_string()])?;
                    let mut values = Vec::new();
                    let mut errors = Vec::new();
                    for item in arr {
                        match coerce_json_filter_value(item, field_type) {
                            Ok(v) => values.push(v),
                            Err(e) => errors.push(format!("field '{field_str}': {e}")),
                        }
                    }
                    if !errors.is_empty() {
                        return Err(errors);
                    }
                    Ok(Filter::in_set(path, values))
                }
                _ => {
                    // eq, ne, gt, gte, lt, lte
                    let raw = obj
                        .get("value")
                        .ok_or_else(|| vec![format!("'{op}' filter must have a 'value' field")])?;
                    let dv = coerce_json_filter_value(raw, field_type)
                        .map_err(|e| vec![format!("field '{field_str}': {e}")])?;
                    Ok(match op {
                        "eq" => Filter::eq(path, dv),
                        "ne" => Filter::ne(path, dv),
                        "gt" => Filter::gt(path, dv),
                        "gte" => Filter::gte(path, dv),
                        "lt" => Filter::lt(path, dv),
                        "lte" => Filter::lte(path, dv),
                        _ => unreachable!(),
                    })
                }
            }
        }
        _ => Err(vec![format!("unknown filter operator '{op}'")]),
    }
}

/// Coerce a JSON value to a `DynamicValue` for use in filter expressions.
///
/// Uses the field type hint when available, otherwise falls back to untyped conversion.
fn coerce_json_filter_value(
    value: &serde_json::Value,
    field_type: Option<&FieldType>,
) -> Result<DynamicValue, String> {
    if let Some(ft) = field_type {
        convert_json_with_type_hint(value, ft)
    } else {
        convert_json_untyped(value)
    }
}

async fn fetch_query_tenant_scope(
    forge: &acton_service::prelude::ActorHandle,
    claims: Option<&Claims>,
    schema: &SchemaDefinition,
) -> Result<QueryTenantScope, ForgeError> {
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    Ok(QueryTenantScope::from_request(
        claims,
        &ask_forge(rx).await?,
        schema,
    ))
}

/// Shared collection query boundary: validate caller paths before storage can
/// expose a hidden value through membership, count, or ordering. Related target
/// policies are not evaluated by
/// storage traversal, so dotted paths fail closed.
pub(crate) fn authorize_query_path(
    store: &Arc<crate::authz::PolicyStore>,
    claims: Option<&Claims>,
    schema: &SchemaDefinition,
    path: &FieldPath,
    scope: &QueryTenantScope,
) -> Result<(), ForgeError> {
    let denied = || ForgeError::Forbidden {
        message: "Not authorized to filter this field.".into(),
    };
    if !path.is_simple() {
        return Err(denied());
    }
    if path.root() == "id" {
        return Ok(());
    }
    let field = schema
        .field(path.root())
        .ok_or_else(|| ForgeError::InvalidQuery {
            message: format!("unknown field '{}'", path.root()),
        })?;
    if field.is_hidden()
        || (field.field_access().is_some()
            && !crate::authz::engine::authorize_query_field(
                store,
                claims,
                schema,
                path.root(),
                scope,
            )
            .is_ok_and(|decision| decision.is_allow()))
    {
        return Err(denied());
    }
    Ok(())
}

/// Authorize every leaf in a caller collection predicate before storage access.
pub(crate) fn authorize_query_filter(
    store: &Arc<crate::authz::PolicyStore>,
    claims: Option<&Claims>,
    schema: &SchemaDefinition,
    filter: &Filter,
    scope: &QueryTenantScope,
) -> Result<(), ForgeError> {
    match filter {
        Filter::And { filters } | Filter::Or { filters } => {
            for filter in filters {
                authorize_query_filter(store, claims, schema, filter, scope)?;
            }
            Ok(())
        }
        Filter::Not { filter } => authorize_query_filter(store, claims, schema, filter, scope),
        Filter::Eq { path, .. }
        | Filter::Ne { path, .. }
        | Filter::Gt { path, .. }
        | Filter::Gte { path, .. }
        | Filter::Lt { path, .. }
        | Filter::Lte { path, .. }
        | Filter::Contains { path, .. }
        | Filter::StartsWith { path, .. }
        | Filter::In { path, .. } => authorize_query_path(store, claims, schema, path, scope),
        _ => Err(ForgeError::Forbidden {
            message: "Not authorized to filter this field.".into(),
        }),
    }
}

/// Maximum candidate rows retained while evaluating a readable page.
const AUTHORIZATION_QUERY_BATCH_SIZE: usize = 256;

/// Apply both record policies before counting or paging the readable stream.
/// Generated Read rules can use storage-certified totals. Other policies scan
/// all matches for exact totals; page-only requests can stop early.
async fn query_readable_page(
    forge: &acton_service::prelude::ActorHandle,
    policy_store: &Arc<crate::authz::PolicyStore>,
    record_policy: Option<&dyn schema_forge_backend::auth::RecordAccessPolicy>,
    schema: &SchemaDefinition,
    claims: Option<&Claims>,
    query: &schema_forge_core::query::Query,
    include_total: bool,
) -> Result<schema_forge_backend::entity::QueryResult, ForgeError> {
    let prepared = crate::authz::engine::PreparedAuthorization::new(
        policy_store.current(),
        claims,
        ActionVerb::Read,
        schema,
    )
    .map_err(|error| ForgeError::Forbidden {
        message: error.to_string(),
    })?;
    if !prepared
        .authorize(None)
        .is_ok_and(|decision| decision.is_allow())
    {
        return Err(ForgeError::Forbidden {
            message: "Read access denied by the current policy snapshot".into(),
        });
    }
    if include_total && record_policy.is_none() {
        if let Some(scope) =
            crate::authz::read_scope::generated_read_scope(&prepared.snapshot, schema, claims)
        {
            let mut certified_query = query.clone();
            certified_query.projection = None;
            certified_query.include_total = include_total;
            let (tx, rx) = oneshot::channel();
            forge
                .send(crate::messages::QueryCedarCompatibleEntities {
                    schema: schema.clone(),
                    query: certified_query,
                    scope,
                    reply: ReplyChannel::new(tx),
                })
                .await;
            if let Some(result) = ask_forge(rx).await?.map_err(ForgeError::from)? {
                return Ok(result);
            }
        }
    }
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(usize::MAX);
    let mut page = Vec::new();
    let mut readable_count = 0;
    let mut candidates = query.clone();
    candidates.include_total = false;
    candidates.projection = None;
    candidates.limit = Some(AUTHORIZATION_QUERY_BATCH_SIZE);
    candidates.offset = Some(0);

    // A zero-size page without a total does not require any storage access.
    while include_total || page.len() < limit {
        let (tx, rx) = oneshot::channel();
        forge
            .send(QueryEntities {
                query: candidates.clone(),
                reply: ReplyChannel::new(tx),
            })
            .await;
        let result = ask_forge(rx).await?.map_err(ForgeError::from)?;
        let candidate_count = result.entities.len();
        let visible = match record_policy {
            Some(policy) => {
                policy
                    .filter_visible_optional(schema, claims, result.entities)
                    .await
            }
            None => result.entities,
        };
        for entity in visible {
            if !prepared
                .authorize(Some(&entity))
                .is_ok_and(|decision| decision.is_allow())
            {
                continue;
            }
            if readable_count >= offset && page.len() < limit {
                page.push(entity);
            }
            readable_count += 1;
            if !include_total && page.len() == limit {
                break;
            }
        }
        if candidate_count < AUTHORIZATION_QUERY_BATCH_SIZE {
            break;
        }
        candidates.offset = Some(
            candidates
                .offset
                .unwrap_or(0)
                .checked_add(candidate_count)
                .ok_or_else(|| ForgeError::Internal {
                    message: "entity query scan offset overflow".into(),
                })?,
        );
    }
    Ok(schema_forge_backend::entity::QueryResult::new(
        page,
        include_total.then_some(readable_count),
    ))
}

/// Execute a query with the standard access-control pipeline.
///
/// Shared by `list_entities` and `query_entities`. Sends backend queries
/// through the actor via oneshot channels.
///
/// When `resolve_relations` is `true`, each `Relation(One|Many)` field
/// gets a sibling `<field>__display` entry on every row, populated from
/// a batched `IN`-query against the target schema's `@display("...")`
/// field. Clients pass `?resolve=false` to opt out.
async fn execute_entity_query(
    state: &AppState<SchemaForgeConfig>,
    schema_def: &SchemaDefinition,
    claims: Option<&Claims>,
    query: &mut schema_forge_core::query::Query,
    projection: Option<&HashSet<String>>,
    resolve_relations: bool,
    include_total: bool,
) -> Result<ListEntitiesResponse, ForgeError> {
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Resolve configuration for related display/collection queries. The primary
    // query already carries the exact scope used for its field preflight.
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = ask_forge(rx).await?;

    // NOTE: the client `fields` projection is deliberately NOT pushed into the
    // DB query as a column selection. Record-level authorization
    // (`filter_visible` below) reconstructs each row as a Cedar resource entity
    // and validates it in strict mode against the generated schema, where
    // `required` fields are declared as required attributes. A row stripped to
    // a projected subset would be missing those required attributes (and any
    // optional field a custom Cedar policy references), fail strict-mode
    // validation, and be silently dropped from the result — returning
    // `entities: []` while `total_count` stayed non-zero (issue #73).
    //
    // Authorization therefore sees complete entities; the projection is applied
    // purely as a presentation concern AFTER filtering, via `fields.retain`
    // below. `query.projection` remains available for internal sub-queries
    // (display resolution, derived collections) that don't run user-facing
    // record authorization.

    // Record-level access filtering (e.g. @owner)
    let (tx, rx) = oneshot::channel();
    forge
        .send(crate::messages::GetOperatorRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_access_policy = ask_forge(rx).await?;

    let policy_store = fetch_policy_store(state).await?;
    let result = query_readable_page(
        &forge,
        &policy_store,
        record_access_policy.as_deref(),
        schema_def,
        claims,
        query,
        include_total && claims.is_some(),
    )
    .await?;
    let mut visible_entities = result.entities;

    // Populate derived inverse collection fields (issue #34). Each derived
    // field is resolved by one batched child-table query keyed on the FK,
    // then the resulting child IDs are written into the parent's field
    // map. This happens BEFORE display resolution so the existing
    // relation-display machinery treats derived fields identically to
    // stored RefArrays.
    populate_derived_collections(
        &forge,
        &policy_store,
        schema_def,
        &mut visible_entities,
        claims,
        &tenant_config,
    )
    .await?;

    // Resolve relation display fields in one batched IN-query per target
    // schema. Happens before filter_entity_fields so a read-restricted
    // relation field is still scrubbed from the envelope alongside its
    // `__display` sibling below.
    let display_map = if resolve_relations && !visible_entities.is_empty() {
        resolve_relation_displays(
            &forge,
            &policy_store,
            schema_def,
            &visible_entities,
            claims,
            &tenant_config,
        )
        .await?
    } else {
        HashMap::new()
    };

    // Filter read-restricted fields, then apply optional field projection
    let entities: Vec<EntityResponse> = visible_entities
        .into_iter()
        .map(|mut e| {
            // Compute per-entity permissions before field filtering: Cedar
            // policies that key on attributes (e.g. `@owner`) need the full
            // entity, not the read-projected view we hand back to the
            // client.
            let perms = entity_permissions(&policy_store, schema_def, &e, claims);
            filter_entity_fields(
                &policy_store,
                &mut e,
                schema_def,
                claims,
                FieldFilterDirection::Read,
            );
            if let Some(proj) = projection {
                e.fields.retain(|k, _| proj.contains(k));
            }
            let mut response = entity_to_response(&e, schema_def);
            apply_relation_displays(&mut response, schema_def, &e, &display_map);
            response.permissions = Some(perms);
            response
        })
        .collect();
    let count = entities.len();
    let permissions = Some(schema_permissions(&policy_store, schema_def, claims));

    Ok(ListEntitiesResponse {
        entities,
        count,
        total_count: result.total_count,
        permissions,
    })
}

/// Authorize complete related rows before operator and field-level redaction.
/// Both display text and inverse child IDs must respect the target's policies.
pub(super) async fn filter_relation_entities_with_policy(
    record_policy: Option<&dyn schema_forge_backend::auth::RecordAccessPolicy>,
    policy_store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    claims: Option<&Claims>,
    entities: Vec<Entity>,
) -> Vec<Entity> {
    if check_schema_access(policy_store, schema, claims, AccessAction::Read).is_err() {
        return Vec::new();
    }
    // Operator policies may redact fields used by Cedar conditions. Evaluate
    // the unmodified resource first so redaction cannot change the decision.
    let entities = entities
        .into_iter()
        .filter(|entity| {
            authorize(policy_store, claims, ActionVerb::Read, schema, Some(entity))
                .is_ok_and(|decision| decision.is_allow() && decision.errors.is_empty())
        })
        .collect();
    let entities = match record_policy {
        Some(policy) => {
            policy
                .filter_visible_optional(schema, claims, entities)
                .await
        }
        None => entities,
    };
    entities
        .into_iter()
        .map(|mut entity| {
            filter_entity_fields(
                policy_store,
                &mut entity,
                schema,
                claims,
                FieldFilterDirection::Read,
            );
            entity
                .fields
                .retain(|name, _| !schema.field(name).is_some_and(|field| field.is_hidden()));
            entity
        })
        .collect()
}

/// Collect distinct relation IDs across `visible_entities` and resolve each
/// target schema's `@display("...")` field in a single batched IN-query.
///
/// Returns a nested map: `field_name -> id -> display_value`. Fields whose
/// target schema has no `@display(...)`, or whose target schema isn't
/// registered, simply don't appear in the result — callers must treat a
/// missing entry as "fall back to the raw ID".
pub(super) async fn resolve_relation_displays(
    forge: &acton_service::prelude::ActorHandle,
    policy_store: &Arc<crate::authz::PolicyStore>,
    parent_schema: &SchemaDefinition,
    visible_entities: &[Entity],
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<HashMap<String, HashMap<String, String>>, ForgeError> {
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_policy = ask_forge(rx).await?;
    resolve_relation_displays_with_policy(
        forge,
        policy_store,
        parent_schema,
        visible_entities,
        claims,
        tenant_config,
        record_policy.as_deref(),
    )
    .await
}

pub(super) async fn resolve_relation_displays_with_policy(
    forge: &acton_service::prelude::ActorHandle,
    policy_store: &Arc<crate::authz::PolicyStore>,
    parent_schema: &SchemaDefinition,
    visible_entities: &[Entity],
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
    record_access_policy: Option<&dyn schema_forge_backend::auth::RecordAccessPolicy>,
) -> Result<RelationDisplayMap, ForgeError> {
    let context = RelationDisplayContext {
        forge,
        policy_store,
        claims,
        tenant_config,
        record_access_policy,
    };
    resolve_relation_displays_at_depth(&context, parent_schema, visible_entities, 0).await
}

// A fixed hop budget bounds cycles and pathological display chains. Unresolved
// labels are absent, so callers retain the ID they already had as a fallback.
const MAX_DISPLAY_HOPS: usize = 3;
type RelationDisplayMap = HashMap<String, HashMap<String, String>>;

#[derive(Clone, Copy)]
struct RelationDisplayContext<'a> {
    forge: &'a acton_service::prelude::ActorHandle,
    policy_store: &'a Arc<crate::authz::PolicyStore>,
    claims: Option<&'a Claims>,
    tenant_config: &'a Option<schema_forge_backend::tenant::TenantConfig>,
    record_access_policy: Option<&'a dyn schema_forge_backend::auth::RecordAccessPolicy>,
}

fn resolve_relation_displays_at_depth<'a>(
    context: &'a RelationDisplayContext<'a>,
    parent_schema: &'a SchemaDefinition,
    visible_entities: &'a [Entity],
    depth: usize,
) -> futures::future::BoxFuture<'a, Result<RelationDisplayMap, ForgeError>> {
    Box::pin(async move {
        let RelationDisplayContext {
            forge,
            policy_store,
            claims,
            tenant_config,
            record_access_policy,
        } = *context;
        if depth >= MAX_DISPLAY_HOPS || visible_entities.is_empty() {
            return Ok(HashMap::new());
        }
        // Group relation fields by target schema so we do one DB query per
        // target no matter how many source fields point at it.
        let mut targets: HashMap<String, Vec<&schema_forge_core::types::FieldDefinition>> =
            HashMap::new();
        for field in &parent_schema.fields {
            if field.is_hidden()
                || (depth > 0 && parent_schema.display_field() != Some(field.name.as_str()))
            {
                continue;
            }
            if let FieldType::Relation { target, .. } = &field.field_type {
                targets
                    .entry(target.as_str().to_string())
                    .or_default()
                    .push(field);
            }
        }
        if targets.is_empty() {
            return Ok(HashMap::new());
        }

        // Resolve every target schema in a single batched actor round-trip
        // rather than sending one GetSchema per target.
        let target_names: Vec<String> = targets.keys().cloned().collect();
        let target_defs = fetch_schemas_batch(forge, target_names).await?;

        // Build per-target query jobs, skipping targets with no display field,
        // no registered schema, or no referenced IDs.
        let mut jobs: Vec<(
            &SchemaDefinition,
            Vec<String>, // source field names sharing this target
            String,      // display_field
            schema_forge_core::query::Query,
        )> = Vec::with_capacity(targets.len());

        for (target_name, fields_pointing_at_target) in targets {
            let Some(target_def) = target_defs.get(&target_name) else {
                continue;
            };
            let Some(display_field) = target_def.display_field().map(|s| s.to_string()) else {
                continue;
            };

            // Collect distinct IDs referenced by any of these fields across all rows.
            let mut distinct_ids: HashSet<String> = HashSet::new();
            for field in &fields_pointing_at_target {
                let field_name = field.name.as_str();
                for entity in visible_entities {
                    let Some(value) = entity.field(field_name) else {
                        continue;
                    };
                    collect_relation_ids(value, &mut distinct_ids);
                }
            }
            if distinct_ids.is_empty() {
                continue;
            }

            // Fetch complete rows so record policies and Cedar can inspect all
            // attributes before display-field filtering. No count is needed.
            let id_values: Vec<DynamicValue> =
                distinct_ids.into_iter().map(DynamicValue::Text).collect();
            let mut display_query = schema_forge_core::query::Query::new(target_def.id.clone())
                .with_filter(Filter::In {
                    path: FieldPath::single("id"),
                    values: id_values,
                })
                .without_total_count();
            // Apply tenant scope so we never leak rows the caller couldn't
            // otherwise see through a direct list call.
            inject_tenant_scope(&mut display_query, claims, tenant_config, target_def);

            let source_fields: Vec<String> = fields_pointing_at_target
                .iter()
                .map(|f| f.name.as_str().to_string())
                .collect();
            jobs.push((target_def, source_fields, display_field, display_query));
        }

        if jobs.is_empty() {
            return Ok(HashMap::new());
        }

        // Fire all per-target queries concurrently. The Postgres pool has
        // multiple connections so these genuinely run in parallel instead of
        // serializing one-by-one on the actor mailbox.
        let futures_iter = jobs.into_iter().map(
            |(target_def, source_fields, display_field, query)| async move {
                let (tx, rx) = oneshot::channel();
                forge
                    .send(QueryEntities {
                        query,
                        reply: ReplyChannel::new(tx),
                    })
                    .await;
                let target_result = match ask_forge(rx).await {
                    Ok(Ok(r)) => r,
                    _ => return (source_fields, HashMap::new()),
                };
                let mut id_to_display: HashMap<String, String> = HashMap::new();
                let targets = filter_relation_entities_with_policy(
                    record_access_policy,
                    policy_store,
                    target_def,
                    claims,
                    target_result.entities,
                )
                .await;
                let relation_display = target_def
                    .field(&display_field)
                    .is_some_and(|field| matches!(field.field_type, FieldType::Relation { .. }));
                let nested = if relation_display {
                    resolve_relation_displays_at_depth(context, target_def, &targets, depth + 1)
                        .await
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                };
                for target_entity in targets {
                    if let Some(display_value) = target_entity.field(&display_field) {
                        let rendered = if relation_display {
                            let mut response = entity_to_response(&target_entity, target_def);
                            apply_relation_displays(
                                &mut response,
                                target_def,
                                &target_entity,
                                &nested,
                            );
                            response
                                .fields
                                .get(&format!("{display_field}__display"))
                                .and_then(|value| match value {
                                    serde_json::Value::String(label) => Some(label.clone()),
                                    serde_json::Value::Array(labels) => {
                                        let labels: Vec<_> = labels
                                            .iter()
                                            .filter_map(serde_json::Value::as_str)
                                            .collect();
                                        (!labels.is_empty()).then(|| labels.join(", "))
                                    }
                                    _ => None,
                                })
                        } else {
                            Some(display_value_to_string(display_value))
                        };
                        if let Some(rendered) = rendered {
                            id_to_display.insert(target_entity.id.as_str().to_string(), rendered);
                        }
                    }
                }
                (source_fields, id_to_display)
            },
        );
        let completed = futures::future::join_all(futures_iter).await;

        let mut result: HashMap<String, HashMap<String, String>> = HashMap::new();
        for (source_fields, id_to_display) in completed {
            if id_to_display.is_empty() {
                continue;
            }
            for field_name in source_fields {
                result.insert(field_name, id_to_display.clone());
            }
        }

        Ok(result)
    })
}

/// Fetch several schema definitions in a single `GetSchemasBatch` actor
/// round-trip. Returns an owned `HashMap<name, definition>`; missing
/// names are simply absent from the map.
async fn fetch_schemas_batch(
    forge: &acton_service::prelude::ActorHandle,
    names: Vec<String>,
) -> Result<HashMap<String, SchemaDefinition>, ForgeError> {
    if names.is_empty() {
        return Ok(HashMap::new());
    }
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchemasBatch {
            names,
            reply: ReplyChannel::new(tx),
        })
        .await;
    ask_forge(rx).await
}

/// Walk a `DynamicValue` that came from a relation field and push every
/// embedded entity-ID string into `out`.
fn collect_relation_ids(value: &DynamicValue, out: &mut HashSet<String>) {
    match value {
        DynamicValue::Text(s) => {
            if !s.is_empty() {
                out.insert(s.clone());
            }
        }
        DynamicValue::Ref(id) => {
            out.insert(id.as_str().to_string());
        }
        DynamicValue::RefArray(ids) => {
            for id in ids {
                out.insert(id.as_str().to_string());
            }
        }
        DynamicValue::Array(items) => {
            for item in items {
                collect_relation_ids(item, out);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Cross-entity reads in @require: prefetch-and-bind (#95)
// ---------------------------------------------------------------------------

/// Validate the final relation values before any write reaches storage.
async fn validate_relation_targets(
    forge: &acton_service::prelude::ActorHandle,
    policy_store: &Arc<crate::authz::PolicyStore>,
    schema: &SchemaDefinition,
    fields: &BTreeMap<String, DynamicValue>,
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<(), ForgeError> {
    if !schema.is_tenanted()
        || !tenant_config
            .as_ref()
            .is_some_and(|config| config.is_enabled())
        || claims.is_some_and(|claims| claims.has_role("platform_admin"))
    {
        return Ok(());
    }
    for field in &schema.fields {
        let FieldType::Relation { target, .. } = &field.field_type else {
            continue;
        };
        if field.is_derived() {
            continue;
        }
        let Some(value) = fields.get(field.name.as_str()) else {
            continue;
        };
        let mut ids = HashSet::new();
        collect_relation_ids(value, &mut ids);
        if ids.is_empty() {
            continue;
        }
        let definitions = fetch_schemas_batch(forge, vec![target.as_str().to_string()]).await?;
        let failure = || ForgeError::ValidationFailed {
            details: vec![format!(
                "field '{}': relation target is unavailable",
                field.name.as_str()
            )],
        };
        let target_schema = definitions.get(target.as_str()).ok_or_else(failure)?;
        if !target_schema.is_tenanted() {
            continue;
        }
        let mut query = schema_forge_core::query::Query::new(target_schema.id.clone())
            .with_filter(Filter::In {
                path: FieldPath::single("id"),
                values: ids.iter().cloned().map(DynamicValue::Text).collect(),
            })
            .without_total_count();
        inject_tenant_scope(&mut query, claims, tenant_config, target_schema);
        let (tx, rx) = oneshot::channel();
        forge
            .send(QueryEntities {
                query,
                reply: ReplyChannel::new(tx),
            })
            .await;
        let result = ask_forge(rx).await?.map_err(ForgeError::from)?;
        let visible: HashSet<_> = result
            .entities
            .iter()
            .filter(|entity| {
                require_entity_action(
                    policy_store,
                    target_schema,
                    claims,
                    entity,
                    ActionVerb::Read,
                )
                .is_ok()
            })
            .map(|entity| entity.id.as_str().to_string())
            .collect();
        if !ids.is_subset(&visible) {
            return Err(failure());
        }
    }
    Ok(())
}

/// Run `@require` validation with cross-entity-read (`related.<F>.<col>`)
/// support (#95).
///
/// The CEL engine stays pure: this resolver performs ALL I/O *before*
/// evaluation, dereferences each referenced `Relation{One}` field to its
/// committed, tenant-scoped related row, projects the row to a `CelValue::Map`,
/// and injects a `related` binding next to `principal`/`now` — exactly the
/// "prefetch-and-bind" pattern the request clock `now` already uses. It then
/// calls the pure [`check_requires_with_bindings`].
///
/// Fail-closed: if a referenced relation's FK is absent/null, the related row
/// does not exist, or tenant scope hides it, that `related.F` entry is simply
/// NOT bound; a `@require` referencing it then hits an absent reference and the
/// existing fail-closed contract turns it into a rejection/eval-error.
///
/// Fast path: when no `@require` on the schema references `related.*`, no I/O is
/// performed and the pure binding set is used directly.
async fn check_requires_with_related(
    forge: &acton_service::prelude::ActorHandle,
    schema: &SchemaDefinition,
    fields: &BTreeMap<String, DynamicValue>,
    claims: Option<&Claims>,
    now: chrono::DateTime<chrono::Utc>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<(), ForgeError> {
    let mut bindings = build_bindings(schema, fields, claims, now);

    let related_map =
        resolve_related_bindings(forge, schema, fields, claims, tenant_config).await?;
    if let Some(map) = related_map {
        bindings.insert("related".to_string(), map);
    }

    check_requires_with_bindings(schema, &bindings).map_err(rule_error_to_forge)
}

/// One distinct relation field referenced via `related.<F>` together with the
/// trailing column paths seen for it (used for multi-hop detection).
struct RelatedRef<'a> {
    /// The relation field definition `F` on the schema being written.
    field: &'a schema_forge_core::types::FieldDefinition,
    /// The trailing column paths after `related.F`, for multi-hop detection.
    trailing_paths: Vec<Vec<String>>,
}

/// Collect distinct `related.<F>` references across all `@require` expressions
/// on `schema`, keyed by relation field name.
fn collect_related_refs(schema: &SchemaDefinition) -> HashMap<String, RelatedRef<'_>> {
    let mut refs: HashMap<String, RelatedRef<'_>> = HashMap::new();
    for field in &schema.fields {
        for annotation in &field.annotations {
            let schema_forge_core::types::FieldAnnotation::Require { expr, .. } = annotation else {
                continue;
            };
            let Ok(parsed) = schema_forge_cel::parse(expr) else {
                continue;
            };
            for path in schema_forge_cel::related_paths(&parsed) {
                // Only resolve relations that are declared `Relation{One}` on
                // this schema. The DSL apply-time pass (#95 part B) already
                // rejects to-many / non-relation / undeclared, so this is a
                // defensive skip rather than a new error site.
                let Some(rel_field) = schema
                    .fields
                    .iter()
                    .find(|f| f.name.as_str() == path.relation)
                else {
                    continue;
                };
                if !matches!(
                    &rel_field.field_type,
                    FieldType::Relation {
                        cardinality: Cardinality::One,
                        ..
                    }
                ) {
                    continue;
                }
                let entry = refs.entry(path.relation.clone()).or_insert(RelatedRef {
                    field: rel_field,
                    trailing_paths: Vec::new(),
                });
                entry.trailing_paths.push(path.trailing);
            }
        }
    }
    refs
}

/// Build the `related` CEL map for a write, or `None` when the schema has no
/// `related.*` references in any `@require`.
async fn resolve_related_bindings(
    forge: &acton_service::prelude::ActorHandle,
    schema: &SchemaDefinition,
    fields: &BTreeMap<String, DynamicValue>,
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<Option<schema_forge_cel::CelValue>, ForgeError> {
    let refs = collect_related_refs(schema);
    if refs.is_empty() {
        return Ok(None);
    }

    // Batch-fetch every target schema so multi-hop detection can inspect the
    // target's own relation fields.
    let target_names: Vec<String> = refs
        .values()
        .filter_map(|r| match &r.field.field_type {
            FieldType::Relation { target, .. } => Some(target.as_str().to_string()),
            _ => None,
        })
        .collect();
    let target_defs = fetch_schemas_batch(forge, target_names).await?;

    let mut related_entries: std::collections::BTreeMap<
        schema_forge_cel::CelKey,
        schema_forge_cel::CelValue,
    > = std::collections::BTreeMap::new();

    for (relation_name, rel) in &refs {
        let FieldType::Relation { target, .. } = &rel.field.field_type else {
            continue;
        };
        let Some(target_def) = target_defs.get(target.as_str()) else {
            // Target schema not registered: fail-closed by not binding. A
            // predicate referencing it errors → rejection/eval-error.
            continue;
        };

        // Multi-hop rejection (#95): if any trailing path crosses a second
        // relation on the target schema, reject with a clear error. The bound
        // map only dereferences ONE level (the target's own relations stay
        // opaque id strings per #102), so a deeper traversal must be an
        // explicit error rather than a murky eval failure.
        if let Some(second_relation) = first_multi_hop_relation(target_def, &rel.trailing_paths) {
            return Err(ForgeError::ValidationFailed {
                details: vec![format!(
                    "multi-hop cross-entity read not supported (#95): related.{relation_name}.{second_relation} crosses a second relation; use a before_* hook"
                )],
            });
        }

        // Read the FK id from the in-flight field map. Absent/null → no bind.
        let Some(fk_id) = fields.get(relation_name).and_then(fk_id_string) else {
            continue;
        };

        // Load the related row through the supervised actor with tenant scope
        // applied — exactly like the read path — so a rule can never read a
        // related row across a tenant boundary the caller couldn't see.
        let Some(row) = load_related_row(forge, target_def, &fk_id, claims, tenant_config).await?
        else {
            // Missing or tenant-hidden → no bind → fail-closed at eval.
            continue;
        };

        let row_map = project_entity_to_cel(&row)?;
        related_entries.insert(
            schema_forge_cel::CelKey::String(relation_name.clone()),
            row_map,
        );
    }

    Ok(Some(schema_forge_cel::CelValue::Map(related_entries)))
}

/// If any trailing path on `related.F` traverses a second `Relation` field `G`
/// declared on the target schema, return that field name. A trailing path of
/// `[col]` is a plain column read (single hop, allowed); a trailing path of
/// `[G, ...]` where `G` is a relation on the target is a multi-hop read.
fn first_multi_hop_relation(
    target_def: &SchemaDefinition,
    trailing_paths: &[Vec<String>],
) -> Option<String> {
    for trailing in trailing_paths {
        // A single trailing segment is a column read on the target row (one
        // hop). Two or more segments traverse into `trailing[0]`.
        if trailing.len() < 2 {
            continue;
        }
        let first = &trailing[0];
        if target_def
            .fields
            .iter()
            .any(|f| f.name.as_str() == first && matches!(f.field_type, FieldType::Relation { .. }))
        {
            return Some(first.clone());
        }
    }
    None
}

/// Extract a non-empty FK id string from a relation field's stored value. A
/// null / empty / non-id value yields `None` (the related row is not bound).
fn fk_id_string(value: &DynamicValue) -> Option<String> {
    match value {
        DynamicValue::Text(s) if !s.is_empty() => Some(s.clone()),
        DynamicValue::Ref(id) => Some(id.as_str().to_string()),
        _ => None,
    }
}

/// Load a single related row by id through the supervised `forge` actor, with
/// tenant scope injected exactly like the read path. Returns `None` when the
/// row does not exist or is hidden by tenant scope.
async fn load_related_row(
    forge: &acton_service::prelude::ActorHandle,
    target_def: &SchemaDefinition,
    fk_id: &str,
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<Option<Entity>, ForgeError> {
    // Use the tenant-scoped query path (not GetEntity, which is NOT
    // tenant-scoped) so the related read honors the caller's tenant boundary.
    let mut query = schema_forge_core::query::Query::new(target_def.id.clone())
        .with_filter(Filter::In {
            path: FieldPath::single("id"),
            values: vec![DynamicValue::Text(fk_id.to_string())],
        })
        .without_total_count();
    inject_tenant_scope(&mut query, claims, tenant_config, target_def);

    let (tx, rx) = oneshot::channel();
    forge
        .send(QueryEntities {
            query,
            reply: ReplyChannel::new(tx),
        })
        .await;
    let result = ask_forge(rx).await?.map_err(ForgeError::from)?;
    Ok(result.entities.into_iter().next())
}

/// Project a loaded related [`Entity`] to a `CelValue::Map` using the #102
/// value-lattice projection (`dynamic_to_cel`), so the target's own relations
/// surface as opaque id strings (the one-level-deref boundary).
fn project_entity_to_cel(entity: &Entity) -> Result<schema_forge_cel::CelValue, ForgeError> {
    let mut map = std::collections::BTreeMap::new();
    for (name, value) in &entity.fields {
        let cel = schema_forge_cel::dynamic_to_cel(value).map_err(|e| ForgeError::Internal {
            message: format!(
                "failed to project related field '{name}' for a cross-entity read: {e}"
            ),
        })?;
        map.insert(schema_forge_cel::CelKey::String(name.clone()), cel);
    }
    Ok(schema_forge_cel::CelValue::Map(map))
}

/// Extract the parent-id string from a child entity's foreign-key field
/// value. The backend may decode the FK column as `Text`, `Ref`, or (for
/// an unusual NULL edge case) `Null`; all variants normalize to the same
/// parent-id string we keyed parents by.
fn parent_id_from_fk(value: &DynamicValue) -> Option<String> {
    match value {
        DynamicValue::Text(s) if !s.is_empty() => Some(s.clone()),
        DynamicValue::Ref(id) => Some(id.as_str().to_string()),
        _ => None,
    }
}

/// For every derived inverse collection field on `parent_schema`, query the
/// child table in one batched IN-query per target and mutate each parent
/// entity's field map to insert a `RefArray` of matching child IDs.
///
/// The mutation happens before `resolve_relation_displays` / serialization,
/// which lets the existing relation-display machinery treat the derived
/// field identically to a stored `RefArray` — no special-case plumbing on
/// the serialization side.
///
/// Derived collections are unbounded: every matching child row is returned.
/// If a parent has thousands of children this walks the full set. A
/// pagination story for derived collections is a follow-up.
async fn populate_derived_collections(
    forge: &acton_service::prelude::ActorHandle,
    policy_store: &Arc<crate::authz::PolicyStore>,
    parent_schema: &SchemaDefinition,
    entities: &mut [Entity],
    claims: Option<&Claims>,
    tenant_config: &Option<schema_forge_backend::tenant::TenantConfig>,
) -> Result<(), ForgeError> {
    if entities.is_empty() {
        return Ok(());
    }

    // Collect (parent_field_name, target_schema_name, child_fk_field_name)
    // for every derived inverse collection field on this schema.
    let derived: Vec<(String, String, String)> = parent_schema
        .fields
        .iter()
        .filter_map(|f| {
            let FieldType::Relation { target, .. } = &f.field_type else {
                return None;
            };
            let fk = f.derived_from.as_ref()?;
            Some((
                f.name.as_str().to_string(),
                target.as_str().to_string(),
                fk.as_str().to_string(),
            ))
        })
        .collect();

    if derived.is_empty() {
        return Ok(());
    }

    // Parent IDs we need to fan out across. Typed as DynamicValue::Text to
    // match how Filter::In bindings are emitted by the Postgres backend.
    let parent_id_values: Vec<DynamicValue> = entities
        .iter()
        .map(|e| DynamicValue::Text(e.id.as_str().to_string()))
        .collect();

    // Resolve every distinct target schema in one batched actor round-trip.
    let target_names: Vec<String> = derived
        .iter()
        .map(|(_, target, _)| target.clone())
        .collect::<HashSet<String>>()
        .into_iter()
        .collect();
    let target_defs = fetch_schemas_batch(forge, target_names).await?;

    // Build query jobs for every derived field whose target schema resolved
    // and whose parents have IDs to match against. Fields whose target
    // didn't resolve get an empty array right here so parents still see a
    // `RefArray(vec![])` instead of `null`.
    let mut jobs: Vec<(
        &SchemaDefinition,
        String,
        String,
        schema_forge_core::query::Query,
    )> = Vec::with_capacity(derived.len());
    for (parent_field_name, target_name, fk_field_name) in derived {
        let Some(target_def) = target_defs.get(&target_name) else {
            for entity in entities.iter_mut() {
                entity
                    .fields
                    .insert(parent_field_name.clone(), DynamicValue::RefArray(vec![]));
            }
            continue;
        };

        // Fetch complete matching child rows for authorization before extracting
        // their IDs and FK. Internal lookup needs no total count.
        let mut child_query = schema_forge_core::query::Query::new(target_def.id.clone())
            .with_filter(Filter::In {
                path: FieldPath::single(&fk_field_name),
                values: parent_id_values.clone(),
            })
            .without_total_count();
        inject_tenant_scope(&mut child_query, claims, tenant_config, target_def);

        jobs.push((target_def, parent_field_name, fk_field_name, child_query));
    }

    if jobs.is_empty() {
        return Ok(());
    }

    let record_access_policy = {
        let (tx, rx) = oneshot::channel();
        forge
            .send(GetRecordAccessPolicy {
                reply: ReplyChannel::new(tx),
            })
            .await;
        ask_forge(rx).await?
    };
    let record_access_policy = record_access_policy.as_deref();

    // Fire all child-table queries concurrently so derived-field latency
    // is one wall-clock round-trip instead of N serial ones.
    let futures_iter = jobs.into_iter().map(
        |(target_def, parent_field_name, fk_field_name, query)| async move {
            let (tx, rx) = oneshot::channel();
            forge
                .send(QueryEntities {
                    query,
                    reply: ReplyChannel::new(tx),
                })
                .await;
            let entities_opt = match ask_forge(rx).await {
                Ok(Ok(r)) => Some(
                    filter_relation_entities_with_policy(
                        record_access_policy,
                        policy_store,
                        target_def,
                        claims,
                        r.entities,
                    )
                    .await,
                ),
                _ => None,
            };
            (parent_field_name, fk_field_name, entities_opt)
        },
    );
    let completed = futures::future::join_all(futures_iter).await;

    for (parent_field_name, fk_field_name, child_entities_opt) in completed {
        let Some(child_entities) = child_entities_opt else {
            // Backend error on the derived query — fall through with
            // empty arrays rather than failing the whole read path.
            for entity in entities.iter_mut() {
                entity
                    .fields
                    .insert(parent_field_name.clone(), DynamicValue::RefArray(vec![]));
            }
            continue;
        };

        // Group child IDs by parent ID. Children with a NULL or unrecognized
        // FK value are silently skipped — they couldn't be attributed to
        // any of the parents in `entities` anyway.
        let mut groups: HashMap<String, Vec<schema_forge_core::types::EntityId>> = HashMap::new();
        for child in child_entities {
            let Some(fk_value) = child.field(&fk_field_name) else {
                continue;
            };
            let Some(parent_id) = parent_id_from_fk(fk_value) else {
                continue;
            };
            groups.entry(parent_id).or_default().push(child.id);
        }

        // Write the child-id array into each parent. Parents with no
        // matching children get an empty array (never null).
        for entity in entities.iter_mut() {
            let parent_id = entity.id.as_str().to_string();
            let children = groups.remove(&parent_id).unwrap_or_default();
            entity
                .fields
                .insert(parent_field_name.clone(), DynamicValue::RefArray(children));
        }
    }

    Ok(())
}

/// Stringify a display-field value for the `__display` envelope key. Only
/// the obvious scalar kinds round-trip cleanly — anything else falls back
/// to `Display`.
fn display_value_to_string(value: &DynamicValue) -> String {
    match value {
        DynamicValue::Text(s) => s.clone(),
        DynamicValue::Integer(n) => n.to_string(),
        DynamicValue::Float(n) => n.to_string(),
        DynamicValue::Boolean(b) => b.to_string(),
        DynamicValue::Ref(id) => id.to_string(),
        DynamicValue::RefArray(ids) => ids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        other => other.to_string(),
    }
}

/// Append `<field>__display` entries to `response.fields` for every
/// relation field on `parent_schema`. For `relation_many`, emits a
/// parallel array ordered identically to the ID array. Missing lookups
/// are silently skipped so the client can fall back to the raw ID.
fn apply_relation_displays(
    response: &mut EntityResponse,
    parent_schema: &SchemaDefinition,
    entity: &Entity,
    display_map: &HashMap<String, HashMap<String, String>>,
) {
    for field in &parent_schema.fields {
        if field.is_hidden() {
            continue;
        }
        let FieldType::Relation { cardinality, .. } = &field.field_type else {
            continue;
        };
        let field_name = field.name.as_str();
        let Some(id_to_display) = display_map.get(field_name) else {
            continue;
        };
        let Some(value) = entity.field(field_name) else {
            continue;
        };
        match cardinality {
            Cardinality::One => {
                let mut collected = HashSet::new();
                collect_relation_ids(value, &mut collected);
                if let Some(id) = collected.into_iter().next() {
                    if let Some(display) = id_to_display.get(&id) {
                        response.fields.insert(
                            format!("{field_name}__display"),
                            serde_json::Value::String(display.clone()),
                        );
                    }
                }
            }
            Cardinality::Many => {
                // Preserve order: walk the array and emit the parallel
                // array in-place. Null slots when the ID isn't resolvable.
                let mut out: Option<Vec<serde_json::Value>> = None;
                match value {
                    DynamicValue::Array(items) => {
                        let mut parallel = Vec::with_capacity(items.len());
                        for item in items {
                            let mut ids = HashSet::new();
                            collect_relation_ids(item, &mut ids);
                            let id = ids.into_iter().next();
                            let entry = id
                                .and_then(|id| id_to_display.get(&id).cloned())
                                .map(serde_json::Value::String)
                                .unwrap_or(serde_json::Value::Null);
                            parallel.push(entry);
                        }
                        out = Some(parallel);
                    }
                    DynamicValue::RefArray(ids) => {
                        let parallel = ids
                            .iter()
                            .map(|id| {
                                id_to_display
                                    .get(id.as_str())
                                    .cloned()
                                    .map(serde_json::Value::String)
                                    .unwrap_or(serde_json::Value::Null)
                            })
                            .collect();
                        out = Some(parallel);
                    }
                    _ => {}
                }
                if let Some(arr) = out {
                    response.fields.insert(
                        format!("{field_name}__display"),
                        serde_json::Value::Array(arr),
                    );
                }
            }
            _ => {}
        }
    }
}

fn changed_field_names(
    before: &BTreeMap<String, DynamicValue>,
    after: &BTreeMap<String, DynamicValue>,
) -> Vec<String> {
    before
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|name| before.get(*name) != after.get(*name))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// POST /schemas/{schema}/entities -- Create a new entity.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn create_entity(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path(schema): Path<String>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    JsonBody(body): JsonBody<EntityRequest>,
) -> Result<axum::response::Response, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Look up schema via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(e) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        AccessAction::Write,
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({
                "schema": &schema,
                "action": "write",
                "user": claims.as_ref().map(|c| &c.sub),
            }),
        )
        .await;
        return Err(e);
    }

    let intent =
        super::create_intents::preflight(&state, &schema_def, claims.as_ref(), &headers, &body)
            .await?;
    if let Some(intent) = &intent {
        if intent.receipt.entity_id.is_some() {
            return super::create_intents::result(state, schema, claims, headers, &intent.receipt)
                .await;
        }
    }

    // Reject any client-supplied @hidden fields up front.
    reject_hidden_fields_in_body(&schema_def, &body.fields)?;

    // Convert JSON fields to DynamicValue fields
    let mut fields =
        json_to_entity_fields_with_mode(&schema_def, &body.fields, ConversionMode::Merge)
            .map_err(|errors| ForgeError::ValidationFailed { details: errors })?;

    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = ask_forge(rx).await?;
    let mut supplied = Entity::new(schema_name.clone(), fields);
    stamp_root_tenant(&mut supplied, &schema_def);
    inject_tenant_on_create(
        &mut supplied.fields,
        claims.as_ref(),
        &tenant_config,
        &schema_def,
    );
    inject_owner_on_create(&mut supplied.fields, &schema_def, claims.as_ref());
    filter_create_input(&policy_store, &schema_def, claims.as_ref(), &mut supplied)?;
    // Server-owned values are injected again after caller input filtering.
    stamp_root_tenant(&mut supplied, &schema_def);
    fields = supplied.fields;
    inject_tenant_on_create(&mut fields, claims.as_ref(), &tenant_config, &schema_def);
    if schema_def.unique_scoped_by_tenant()
        && !matches!(fields.get("_tenant"), Some(DynamicValue::Text(tenant)) if !tenant.is_empty())
    {
        return Err(ForgeError::ValidationFailed {
            details: vec![format!(
                "tenanted schema '{}' requires _tenant; platform_admin must supply a tenant",
                schema_def.name
            )],
        });
    }
    inject_owner_on_create(&mut fields, &schema_def, claims.as_ref());
    // Single request-time instant: reused for audit columns and as the `now`
    // CEL binding so all rules in this write observe the same clock.
    let rules_now = chrono::Utc::now();
    inject_audit_columns_on_create(&mut fields, &schema_def, claims.as_ref(), rules_now);

    // Canonical write-path ordering (see the `crate::rules` module docs): the
    // three rule phases run *first* — in-transaction, before persistence, and
    // ahead of the `before_*` gRPC hooks. Rules are pure and cheap, so a
    // `@require` rejection (422) short-circuits the whole write before any hook
    // network round-trip and before persistence.

    // CEL @default expression defaults (#94) — insert-only; fills absent/null fields before @compute.
    apply_defaults(&schema_def, &mut fields, claims.as_ref(), rules_now)
        .map_err(rule_error_to_forge)?;

    // CEL @compute derived fields (#93) — evaluated before @require, stored.
    apply_computed(&schema_def, &mut fields, claims.as_ref(), rules_now)
        .map_err(rule_error_to_forge)?;
    validate_required_fields(&schema_def, &fields)?;
    require_entity_action(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &Entity::with_id(supplied.id.clone(), schema_name.clone(), fields.clone()),
        ActionVerb::Create,
    )?;

    // CEL @require validation rules (#92) — fail-closed, in-transaction,
    // pre-persistence. Cross-entity reads (#95) are resolved here: any
    // `related.<F>.<col>` is dereferenced to its tenant-scoped related row and
    // injected as a CEL binding before the pure evaluator runs.
    check_requires_with_related(
        &forge,
        &schema_def,
        &fields,
        claims.as_ref(),
        rules_now,
        &tenant_config,
    )
    .await?;

    // before_validate / before_change hooks run *after* the rule phases, on
    // the already-defaulted/computed/validated field set. `before_validate`
    // runs first so a hook can mutate or add fields before any
    // persistence-side validation, then `before_change` runs on the
    // (possibly mutated) fields.
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    let hook_dispatcher = if hooks_config.enabled && schema_def.has_hooks() {
        fetch_hook_dispatcher(&forge).await
    } else {
        None
    };
    if let Some(ref dispatcher) = hook_dispatcher {
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeValidate,
                operation: "create",
                user: claims.as_ref(),
                entity_id: None,
            },
            &mut fields,
        )
        .await?;
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeChange,
                operation: "create",
                user: claims.as_ref(),
                entity_id: None,
            },
            &mut fields,
        )
        .await?;
    }

    validate_relation_targets(
        &forge,
        &policy_store,
        &schema_def,
        &fields,
        claims.as_ref(),
        &tenant_config,
    )
    .await?;

    crate::webhook::validate_subscription_fields(
        &schema_def,
        &fields,
        &state.config().custom.schema_forge.webhooks,
    )
    .await
    .map_err(|error| ForgeError::ValidationFailed {
        details: vec![error.to_string()],
    })?;

    // Create the entity, filtering write-restricted fields
    let entity = Entity::with_id(supplied.id, schema_name, fields);
    validate_required_fields(&schema_def, &entity.fields)?;
    check_field_constraints(&schema_def, &entity.fields)?;
    require_entity_action(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &entity,
        ActionVerb::Create,
    )?;

    let membership =
        super::creator_membership::prepare(&state, &schema_def, &entity, claims.as_ref()).await?;

    if let Some(intent) = intent {
        let receipt = super::create_intents::commit(
            &state,
            intent,
            entity,
            claims.as_ref(),
            membership,
            &headers,
        )
        .await?;
        return super::create_intents::result(state, schema, claims, headers, &receipt).await;
    }

    let notification = mutation_notification(claims.as_ref(), None);
    // Create entity via actor (supervised backend call)
    let (tx, rx) = oneshot::channel();
    send_mutation(
        &forge,
        CreateEntity {
            entity,
            membership,
            reply: mutation_reply(
                tx,
                MutationCompletion {
                    after_hook: None,
                    state: state.clone(),
                    schema: schema_def.clone(),
                    claims: claims.clone(),
                    headers,
                    dispatcher: hook_dispatcher,
                    hooks: hooks_config,
                    operation: "create",
                    before: None,
                    notification: notification.clone(),
                }
                .prepare()
                .await,
                |result: &Result<Entity, schema_forge_backend::BackendError>| {
                    result.as_ref().ok().cloned()
                },
            ),
        },
        &notification,
    )
    .await?;
    let mut created = await_mutation(rx).await?.map_err(ForgeError::from)?;

    filter_entity_fields(
        &policy_store,
        &mut created,
        &schema_def,
        claims.as_ref(),
        FieldFilterDirection::Read,
    );

    Ok((
        StatusCode::CREATED,
        Json(entity_to_response(&created, &schema_def)),
    )
        .into_response())
}

/// GET /schemas/{schema}/entities -- List/query entities.
///
/// Supports filter, sort, limit, and offset via query parameters.
/// Filter params use Django-style syntax: `?field__op=value` (e.g. `?age__gt=25`).
/// Sort uses `?sort=-age,name` (prefix `-` = descending) or `?sort=age:desc,name:asc`.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn list_entities(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path(schema): Path<String>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Verify schema exists via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(error) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        AccessAction::Read,
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({"schema": schema, "action": "read", "reason": "schema_access"}),
        )
        .await;
        return Err(error);
    }

    // before_read hook gate (no entity_id, no fields — list scope).
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    if hooks_config.enabled && schema_def.hook_for(HookEvent::BeforeRead).is_some() {
        if let Some(dispatcher) = fetch_hook_dispatcher(&forge).await {
            let mut empty = BTreeMap::new();
            apply_read_hook(
                BeforeHookCtx {
                    dispatcher: dispatcher.as_ref(),
                    hooks_config: &hooks_config,
                    schema: &schema_def,
                    event: HookEvent::BeforeRead,
                    operation: "list",
                    user: claims.as_ref(),
                    entity_id: None,
                },
                &mut empty,
            )
            .await?;
        }
    }

    let query_scope = fetch_query_tenant_scope(&forge, claims.as_ref(), &schema_def).await?;

    // Build a query
    let mut query = schema_forge_core::query::Query::new(schema_def.id.clone());

    // Extract limit/offset
    if let Some(limit_str) = params.get("limit") {
        let limit = limit_str
            .parse::<usize>()
            .map_err(|_| ForgeError::InvalidQuery {
                message: format!("invalid limit value '{limit_str}'"),
            })?;
        query = query.with_limit(limit);
    }
    if let Some(offset_str) = params.get("offset") {
        let offset = offset_str
            .parse::<usize>()
            .map_err(|_| ForgeError::InvalidQuery {
                message: format!("invalid offset value '{offset_str}'"),
            })?;
        query = query.with_offset(offset);
    }

    // Parse sort
    if let Some(sort_str) = params.get("sort") {
        let sort_clauses =
            parse_sort_param(sort_str).map_err(|e| ForgeError::InvalidQuery { message: e })?;
        for (path, order) in sort_clauses {
            authorize_query_path(
                &policy_store,
                claims.as_ref(),
                &schema_def,
                &path,
                &query_scope,
            )?;
            query = query.with_sort(path, order);
        }
    }

    // Parse filter params
    let filter =
        parse_filter_params(&params, &schema_def).map_err(|errors| ForgeError::InvalidQuery {
            message: errors.join("; "),
        })?;
    if let Some(f) = &filter {
        authorize_query_filter(&policy_store, claims.as_ref(), &schema_def, f, &query_scope)?;
        validate_filter(f, &schema_def).map_err(|errors| ForgeError::InvalidQuery {
            message: errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; "),
        })?;
    }
    if let Some(f) = filter {
        query = query.with_filter(f);
    }

    // Parse field projection
    let projection = if let Some(fields_str) = params.get("fields") {
        Some(
            parse_fields_param(fields_str, &schema_def)
                .map_err(|e| ForgeError::InvalidQuery { message: e })?,
        )
    } else {
        None
    };

    // ?resolve=false opts out of the default-on relation display join.
    let resolve_relations = parse_truthy_flag(&params, "resolve");
    // ?count=false opts out of the default-on total_count computation.
    let include_total = parse_truthy_flag(&params, "count");

    query_scope.inject(&mut query);
    let response = execute_entity_query(
        &state,
        &schema_def,
        claims.as_ref(),
        &mut query,
        projection.as_ref(),
        resolve_relations,
        include_total,
    )
    .await?;
    Ok(Json(response))
}

/// Parse a query-string boolean flag with default-on semantics. Any truthy
/// or unknown value keeps default-on; `false`/`0`/`no`/`off` opts out. We
/// never 400 on unrecognized values — the client doesn't always control
/// the exact spelling.
fn parse_truthy_flag(params: &HashMap<String, String>, key: &str) -> bool {
    !matches!(
        params.get(key).map(|s| s.as_str()),
        Some("false") | Some("0") | Some("no") | Some("off")
    )
}

/// POST /schemas/{schema}/entities/query -- Advanced query with JSON body.
///
/// Accepts a full filter IR as JSON with plain values (schema-inferred types).
#[instrument(skip_all, fields(schema = %schema))]
pub async fn query_entities(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path(schema): Path<String>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    JsonBody(body): JsonBody<EntityQueryBody>,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Verify schema exists via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(error) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        AccessAction::Read,
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({"schema": schema, "action": "read", "reason": "schema_access"}),
        )
        .await;
        return Err(error);
    }

    // before_read hook gate (no entity_id, no fields — query scope).
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    if hooks_config.enabled && schema_def.hook_for(HookEvent::BeforeRead).is_some() {
        if let Some(dispatcher) = fetch_hook_dispatcher(&forge).await {
            let mut empty = BTreeMap::new();
            apply_read_hook(
                BeforeHookCtx {
                    dispatcher: dispatcher.as_ref(),
                    hooks_config: &hooks_config,
                    schema: &schema_def,
                    event: HookEvent::BeforeRead,
                    operation: "query",
                    user: claims.as_ref(),
                    entity_id: None,
                },
                &mut empty,
            )
            .await?;
        }
    }

    let query_scope = fetch_query_tenant_scope(&forge, claims.as_ref(), &schema_def).await?;

    // Build a query
    let mut query = schema_forge_core::query::Query::new(schema_def.id.clone());

    if let Some(limit) = body.limit {
        query = query.with_limit(limit);
    }
    if let Some(offset) = body.offset {
        query = query.with_offset(offset);
    }

    // Parse sort clauses
    if let Some(sort_clauses) = &body.sort {
        for clause in sort_clauses {
            let path = FieldPath::parse(&clause.field).map_err(|e| ForgeError::InvalidQuery {
                message: format!("invalid sort field '{}': {e}", clause.field),
            })?;
            authorize_query_path(
                &policy_store,
                claims.as_ref(),
                &schema_def,
                &path,
                &query_scope,
            )?;
            let order = match clause.order.as_deref() {
                Some("desc") => SortOrder::Descending,
                Some("asc") | None => SortOrder::Ascending,
                Some(other) => {
                    return Err(ForgeError::InvalidQuery {
                        message: format!("invalid sort order '{other}', expected 'asc' or 'desc'"),
                    });
                }
            };
            query = query.with_sort(path, order);
        }
    }

    // Parse filter
    if let Some(filter_json) = &body.filter {
        let filter = json_to_filter(filter_json, &schema_def).map_err(|errors| {
            ForgeError::InvalidQuery {
                message: errors.join("; "),
            }
        })?;
        authorize_query_filter(
            &policy_store,
            claims.as_ref(),
            &schema_def,
            &filter,
            &query_scope,
        )?;
        validate_filter(&filter, &schema_def).map_err(|errors| ForgeError::InvalidQuery {
            message: errors
                .iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join("; "),
        })?;
        query = query.with_filter(filter);
    }

    // Validate field projection
    let projection = if let Some(ref field_names) = body.fields {
        let set: HashSet<String> = field_names.iter().cloned().collect();
        let unknown: Vec<&str> = set
            .iter()
            .filter(|n| {
                !schema_def
                    .fields
                    .iter()
                    .any(|f| f.name.as_str() == n.as_str())
            })
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Err(ForgeError::InvalidQuery {
                message: format!("unknown fields: {}", unknown.join(", ")),
            });
        }
        Some(set)
    } else {
        None
    };

    query_scope.inject(&mut query);
    let response = execute_entity_query(
        &state,
        &schema_def,
        claims.as_ref(),
        &mut query,
        projection.as_ref(),
        body.resolve,
        body.count,
    )
    .await?;
    Ok(Json(response))
}

/// GET /schemas/{schema}/entities/{id} -- Get entity by ID.
///
/// Ready backends attach Entity-Revision from the same stored row snapshot.
/// This marker does not describe caller-dependent response bytes.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn get_entity(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path((schema, id)): Path<(String, String)>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Look up schema via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(error) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        AccessAction::Read,
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({"schema": schema, "action": "read", "reason": "schema_access"}),
        )
        .await;
        return Err(error);
    }

    // Match list projection validation, while keeping the full row for all
    // authorization, permission and read-hook decisions below.
    let projection = params
        .get("fields")
        .map(|fields| {
            parse_fields_param(fields, &schema_def)
                .map_err(|message| ForgeError::InvalidQuery { message })
        })
        .transpose()?;

    // Parse the entity ID
    let entity_id =
        EntityId::parse(&id).map_err(|_| ForgeError::InvalidEntityId { id: id.clone() })?;

    let (entity, revision) = load_mutation_baseline(&forge, &schema_name, &entity_id, true).await?;

    let (mut response, mut entity, tenant_config) =
        project_read_snapshot(&state, &schema_def, entity, claims.as_ref(), &headers).await?;
    // Presentation projection follows full record and field authorization,
    // hooks and derived-field population. Project the display source as well
    // so unselected relations cannot reappear as __display companions.
    if let Some(projection) = &projection {
        response.fields.retain(|name, _| projection.contains(name));
        entity.fields.retain(|name, _| projection.contains(name));
    }

    // Resolve relation display fields unless the caller opted out with
    // `?resolve=false`. Reuses the same batched IN-query path the list
    // endpoint uses — with a single source entity it's still one query
    // per target schema, which is cheap.
    if parse_truthy_flag(&params, "resolve") {
        let entities_slice = std::slice::from_ref(&entity);
        let display_map = resolve_relation_displays(
            &forge,
            &policy_store,
            &schema_def,
            entities_slice,
            claims.as_ref(),
            &tenant_config,
        )
        .await?;
        apply_relation_displays(&mut response, &schema_def, &entity, &display_map);
    }

    Ok((revision_headers(revision.as_ref())?, Json(response)))
}

/// Authorize the full snapshot, then apply the same GET projection for streams and reads.
pub(crate) async fn project_read_snapshot(
    state: &AppState<SchemaForgeConfig>,
    schema_def: &SchemaDefinition,
    mut entity: Entity,
    claims: Option<&Claims>,
    headers: &HeaderMap,
) -> Result<
    (
        EntityResponse,
        Entity,
        Option<schema_forge_backend::tenant::TenantConfig>,
    ),
    ForgeError,
> {
    let forge = state
        .actor::<ForgeActor>()
        .ok_or_else(|| ForgeError::Internal {
            message: "ForgeActor not registered".into(),
        })?;
    let policy_store = fetch_policy_store(state).await?;
    check_schema_access(&policy_store, schema_def, claims, AccessAction::Read)?;
    // Resolve hook configuration up front. Only fetch the dispatcher when
    // this schema actually declares a read-side hook — keeps the cost
    // zero for the common case where reads are unhooked.
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    let read_hook_dispatcher = if hooks_config.enabled
        && (schema_def.hook_for(HookEvent::BeforeRead).is_some()
            || schema_def.hook_for(HookEvent::AfterRead).is_some())
    {
        fetch_hook_dispatcher(&forge).await
    } else {
        None
    };

    // before_read hook (blocking, with an empty field view before read projection).
    if let Some(ref dispatcher) = read_hook_dispatcher {
        let mut empty_fields = BTreeMap::new();
        apply_read_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: schema_def,
                event: HookEvent::BeforeRead,
                operation: "read",
                user: claims,
                entity_id: Some(entity.id.as_str().to_string()),
            },
            &mut empty_fields,
        )
        .await?;
    }

    if !authorize(
        &policy_store,
        claims,
        ActionVerb::Read,
        schema_def,
        Some(&entity),
    )
    .is_ok_and(|decision| decision.is_allow())
    {
        super::audit::log_forge_event(state, claims, headers, "forge.access.denied", acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({"schema": schema_def.name.as_str(), "entity_id": entity.id.as_str(), "action": "read", "reason": "record_access"})).await;
        return Err(ForgeError::Forbidden {
            message: "Not authorized to view this entity.".into(),
        });
    }

    // Record-level visibility check
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_access_policy = ask_forge(rx).await?;

    if let Some(ref policy) = record_access_policy {
        let visible = policy
            .filter_visible_optional(schema_def, claims, vec![entity.clone()])
            .await;
        if visible.is_empty() {
            super::audit::log_forge_event(state, claims, headers, "forge.access.denied", acton_service::audit::AuditSeverity::Warning,
                serde_json::json!({"schema": schema_def.name.as_str(), "entity_id": entity.id.as_str(), "action": "read", "reason": "record_visibility"})).await;
            return Err(ForgeError::Forbidden {
                message: "Not authorized to view this entity.".into(),
            });
        }
    }

    // Compute per-entity permissions against the unfiltered entity so any
    // attribute-based Cedar policy (`@owner`, `@tenant`, etc.) sees the
    // full record. Capture before field filtering strips read-restricted
    // fields from the response payload.
    let perms = entity_permissions(&policy_store, schema_def, &entity, claims);

    // after_read hook (blocking; runs through the same call_before path
    // so it can patch the response payload — e.g. redact, decorate).
    if let Some(ref dispatcher) = read_hook_dispatcher {
        apply_read_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: schema_def,
                event: HookEvent::AfterRead,
                operation: "read",
                user: claims,
                entity_id: Some(entity.id.as_str().to_string()),
            },
            &mut entity.fields,
        )
        .await?;
    }

    // Always fetch tenant config — both derived-collection population and
    // relation-display resolution need it, and the call is cheap.
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = ask_forge(rx).await?;

    // Populate derived inverse collection fields before serialization
    // (issue #34). Wrapped in a single-element slice so the shared
    // helper handles one or many entities the same way.
    let mut single = [entity];
    populate_derived_collections(
        &forge,
        &policy_store,
        schema_def,
        &mut single,
        claims,
        &tenant_config,
    )
    .await?;
    let [mut entity] = single;

    // Filter read-restricted fields from response
    filter_entity_fields(
        &policy_store,
        &mut entity,
        schema_def,
        claims,
        FieldFilterDirection::Read,
    );

    let mut response = entity_to_response(&entity, schema_def);
    response.permissions = Some(perms);

    Ok((response, entity, tenant_config))
}

/// PUT /schemas/{schema}/entities/{id} -- Update entity.
///
/// If-Entity-Revision opts into an atomic comparison against the authorized
/// row baseline. Unsupported storage never falls back to an ordinary write.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn update_entity(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path((schema, id)): Path<(String, String)>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    JsonBody(body): JsonBody<EntityRequest>,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Parse the entity ID
    let entity_id =
        EntityId::parse(&id).map_err(|_| ForgeError::InvalidEntityId { id: id.clone() })?;

    // Look up schema via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(e) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        if conditional_requested(&headers) {
            AccessAction::Update
        } else {
            AccessAction::Write
        },
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({
                "schema": &schema,
                "action": "write",
                "user": claims.as_ref().map(|c| &c.sub),
            }),
        )
        .await;
        return Err(e);
    }

    let (existing, baseline_revision) = load_mutation_baseline(
        &forge,
        &schema_name,
        &entity_id,
        conditional_requested(&headers),
    )
    .await?;
    require_entity_action(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &existing,
        ActionVerb::Update,
    )?;

    // Record-level ownership check: fetch existing entity and verify ownership
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_access_policy = ask_forge(rx).await?;

    if let (Some(ref policy), Some(ref c)) = (&record_access_policy, &claims) {
        if !policy.can_modify(&schema_def, c, &existing).await {
            super::audit::log_forge_event(
                &state,
                claims.as_ref(),
                &headers,
                "forge.access.denied",
                acton_service::audit::AuditSeverity::Warning,
                serde_json::json!({
                    "schema": &schema,
                    "entity_id": existing.id.as_str(),
                    "action": "update",
                    "user": &c.sub,
                    "reason": "record_can_modify",
                }),
            )
            .await;
            return Err(ForgeError::Forbidden {
                message: format!("not authorized to modify entity '{id}'"),
            });
        }
    }

    if conditional_requested(&headers) {
        authorize_conditional_fields(
            &policy_store,
            &schema_def,
            &existing,
            claims.as_ref(),
            &body.fields,
        )?;
    }
    let expected = expected_revision(&headers, baseline_revision.as_ref())?;

    // Reject any client-supplied @hidden fields up front.
    reject_hidden_fields_in_body(&schema_def, &body.fields)?;

    // Convert JSON fields
    let mut fields =
        json_to_entity_fields_with_mode(&schema_def, &body.fields, ConversionMode::Merge)
            .map_err(|errors| ForgeError::ValidationFailed { details: errors })?;

    // Immutable input cannot influence field authorization.
    strip_owner_on_update(&mut fields, &schema_def);
    strip_tenant_on_update(&mut fields, &schema_def, claims.as_ref());
    if let Some(tenant) = existing.fields.get("_tenant") {
        fields
            .entry("_tenant".into())
            .or_insert_with(|| tenant.clone());
    }
    // PUT removes omitted writable optional values. Hidden/server-owned
    // fields remain present, and denied removals are restored below.
    for field in &schema_def.fields {
        let name = field.name.as_str();
        if field.is_derived() || fields.contains_key(name) {
            continue;
        }
        let server_owned = field.is_hidden()
            || field.has_owner()
            || field
                .annotations
                .iter()
                .any(|annotation| matches!(annotation, FieldAnnotation::Compute { .. }))
            || matches!(
                name,
                "created_at" | "created_by" | "updated_at" | "updated_by"
            );
        if server_owned {
            if let Some(value) = existing.fields.get(name) {
                fields.insert(name.into(), value.clone());
            }
        } else if !field.is_required() || field.field_access().is_some() {
            fields.insert(name.into(), DynamicValue::Null);
        }
    }
    let proposed_names: Vec<_> = fields.keys().cloned().collect();
    let mut supplied = Entity::with_id(entity_id.clone(), schema_name.clone(), fields);
    filter_update_input(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &existing,
        &mut supplied,
    )?;
    fields = supplied.fields;
    for name in proposed_names {
        if let std::collections::btree_map::Entry::Vacant(entry) = fields.entry(name) {
            if let Some(value) = existing.fields.get(entry.key()) {
                entry.insert(value.clone());
            }
        }
    }
    // Single request-time instant reused for audit columns and the `now` CEL binding.
    let rules_now = chrono::Utc::now();
    inject_audit_columns_on_update(&mut fields, &schema_def, claims.as_ref(), rules_now);

    // Canonical write-path ordering (see the `crate::rules` module docs): the
    // rule phases run *first* — before persistence, and ahead
    // of the `before_*` gRPC hooks. (`@default` is insert-only, so PUT runs
    // only @compute then @require.) A `@require` rejection (422) short-circuits
    // before any hook round-trip and before persistence.

    // CEL @compute derived fields (#93) — evaluated before @require, stored.
    apply_computed(&schema_def, &mut fields, claims.as_ref(), rules_now)
        .map_err(rule_error_to_forge)?;

    validate_required_fields(&schema_def, &fields).map_err(|error| match error {
        ForgeError::ValidationFailed { mut details } => {
            details.push("PUT requires a complete entity; use PATCH for partial updates".into());
            ForgeError::ValidationFailed { details }
        }
        error => error,
    })?;

    // Tenant config for cross-entity-read tenant scoping (#95). Fetched here so
    // a `related.<F>` prefetch honors the caller's tenant boundary.
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = ask_forge(rx).await?;

    // CEL @require validation rules (#92) — fail-closed,
    // pre-persistence. Cross-entity reads (#95) resolved before evaluation.
    check_requires_with_related(
        &forge,
        &schema_def,
        &fields,
        claims.as_ref(),
        rules_now,
        &tenant_config,
    )
    .await?;

    // before_validate / before_change hooks run *after* the rule phases, on
    // the already-computed/validated field set. `before_validate` runs first
    // so a hook can mutate or add fields before any persistence-side
    // validation, then `before_change` runs on the (possibly mutated) fields.
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    let hook_dispatcher = if hooks_config.enabled && schema_def.has_hooks() {
        fetch_hook_dispatcher(&forge).await
    } else {
        None
    };
    if let Some(ref dispatcher) = hook_dispatcher {
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeValidate,
                operation: "update",
                user: claims.as_ref(),
                entity_id: Some(entity_id.as_str().to_string()),
            },
            &mut fields,
        )
        .await?;
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeChange,
                operation: "update",
                user: claims.as_ref(),
                entity_id: Some(entity_id.as_str().to_string()),
            },
            &mut fields,
        )
        .await?;
    }

    validate_relation_targets(
        &forge,
        &policy_store,
        &schema_def,
        &fields,
        claims.as_ref(),
        &tenant_config,
    )
    .await?;

    crate::webhook::validate_subscription_fields(
        &schema_def,
        &fields,
        &state.config().custom.schema_forge.webhooks,
    )
    .await
    .map_err(|error| ForgeError::ValidationFailed {
        details: vec![error.to_string()],
    })?;

    // Build entity with specific ID, filtering write-restricted fields
    let entity = Entity::with_id(entity_id, schema_name, fields);
    validate_required_fields(&schema_def, &entity.fields)?;
    check_field_constraints(&schema_def, &entity.fields)?;

    let notification = mutation_notification(claims.as_ref(), None);
    let completion = MutationCompletion {
        after_hook: None,
        state: state.clone(),
        schema: schema_def.clone(),
        claims: claims.clone(),
        headers,
        dispatcher: hook_dispatcher,
        hooks: hooks_config,
        operation: "update",
        before: Some(existing.fields.clone()),
        notification,
    }
    .prepare()
    .await;
    let (mut updated, revision) =
        persist_entity_update(&forge, entity, expected, completion).await?;
    filter_entity_fields(
        &policy_store,
        &mut updated,
        &schema_def,
        claims.as_ref(),
        FieldFilterDirection::Read,
    );

    Ok((
        revision_headers(revision.as_ref())?,
        Json(entity_to_response(&updated, &schema_def)),
    ))
}

/// PATCH /schemas/{schema}/entities/{id} -- Partially update entity.
///
/// Unlike PUT, which has full-replacement semantics and requires every
/// required field in the payload, PATCH merges the supplied fields onto
/// the existing entity. Fields omitted from the request body are
/// preserved unchanged. The merged entity is then dispatched through the
/// same persistence path used by PUT, so `before_change` /
/// `after_change` hooks, webhooks, and audit logging fire identically.
/// Conditional no-op patches still compare and advance the stored revision.
/// A failed comparison dispatches no successful after hook or mutation event.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn patch_entity(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path((schema, id)): Path<(String, String)>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
    JsonBody(body): JsonBody<EntityRequest>,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Parse the entity ID
    let entity_id =
        EntityId::parse(&id).map_err(|_| ForgeError::InvalidEntityId { id: id.clone() })?;

    // Look up schema via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(e) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        if conditional_requested(&headers) {
            AccessAction::Update
        } else {
            AccessAction::Write
        },
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({
                "schema": &schema,
                "action": "write",
                "user": claims.as_ref().map(|c| &c.sub),
            }),
        )
        .await;
        return Err(e);
    }

    let (existing, baseline_revision) = load_mutation_baseline(
        &forge,
        &schema_name,
        &entity_id,
        conditional_requested(&headers),
    )
    .await?;
    require_entity_action(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &existing,
        ActionVerb::Update,
    )?;

    // Record-level ownership check
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_access_policy = ask_forge(rx).await?;

    if let (Some(ref policy), Some(ref c)) = (&record_access_policy, &claims) {
        if !policy.can_modify(&schema_def, c, &existing).await {
            super::audit::log_forge_event(
                &state,
                claims.as_ref(),
                &headers,
                "forge.access.denied",
                acton_service::audit::AuditSeverity::Warning,
                serde_json::json!({
                    "schema": &schema,
                    "entity_id": existing.id.as_str(),
                    "action": "patch",
                    "user": &c.sub,
                    "reason": "record_can_modify",
                }),
            )
            .await;
            return Err(ForgeError::Forbidden {
                message: format!("not authorized to modify entity '{id}'"),
            });
        }
    }

    if conditional_requested(&headers) {
        authorize_conditional_fields(
            &policy_store,
            &schema_def,
            &existing,
            claims.as_ref(),
            &body.fields,
        )?;
    }
    let expected = expected_revision(&headers, baseline_revision.as_ref())?;

    // Reject any client-supplied @hidden fields up front.
    reject_hidden_fields_in_body(&schema_def, &body.fields)?;

    // Convert only the fields supplied by the client. Merge mode skips
    // the required-field check so partial payloads are valid.
    let mut patch_fields =
        json_to_entity_fields_with_mode(&schema_def, &body.fields, ConversionMode::Merge)
            .map_err(|errors| ForgeError::ValidationFailed { details: errors })?;

    // Owner field is immutable post-create; refuse to transfer ownership
    // via PATCH the same way we refuse via PUT.
    strip_owner_on_update(&mut patch_fields, &schema_def);
    strip_tenant_on_update(&mut patch_fields, &schema_def, claims.as_ref());

    let mut supplied = Entity::with_id(entity_id.clone(), schema_name.clone(), patch_fields);
    filter_update_input(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &existing,
        &mut supplied,
    )?;
    patch_fields = supplied.fields;

    // Single request-time instant reused for audit columns and the `now` CEL binding.
    let rules_now = chrono::Utc::now();
    inject_audit_columns_on_update(&mut patch_fields, &schema_def, claims.as_ref(), rules_now);

    // Merge the patch onto the existing entity's field map so hooks see
    // the post-patch view of the entity. The merged map is only used to
    // drive the hook path, authorize changed fields against the complete
    // resource, and compute the final delta against the loaded baseline;
    // it is NOT what gets written to the backend.
    let mut merged = existing.fields.clone();
    for (k, v) in patch_fields {
        merged.insert(k, v);
    }

    // Canonical write-path ordering (see the `crate::rules` module docs): the
    // rule phases run *first* on the merged (full post-patch) view —
    // before persistence, and ahead of the `before_*` gRPC
    // hooks. (`@default` is insert-only, so PATCH runs only @compute then
    // @require.) A `@require` rejection (422) short-circuits before any hook
    // round-trip and before persistence.

    // CEL @compute derived fields (#93) — evaluated before @require, stored.
    // Runs on the merged (full post-patch) view so the delta picks up computed
    // changes and @require predicates see them.
    apply_computed(&schema_def, &mut merged, claims.as_ref(), rules_now)
        .map_err(rule_error_to_forge)?;

    validate_required_fields(&schema_def, &merged)?;

    // Tenant config for cross-entity-read tenant scoping (#95).
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetTenantConfig {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let tenant_config = ask_forge(rx).await?;

    // CEL @require validation rules (#92) — fail-closed,
    // pre-persistence. Evaluated against the full post-patch entity view so
    // predicates that reference unpatched fields still see their current
    // values. Cross-entity reads (#95) resolved before evaluation.
    check_requires_with_related(
        &forge,
        &schema_def,
        &merged,
        claims.as_ref(),
        rules_now,
        &tenant_config,
    )
    .await?;

    // before_validate / before_change hooks run *after* the rule phases, on
    // the already-computed/validated merged field set so hooks see the
    // finalized post-patch state.
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    let hook_dispatcher = if hooks_config.enabled && schema_def.has_hooks() {
        fetch_hook_dispatcher(&forge).await
    } else {
        None
    };
    if let Some(ref dispatcher) = hook_dispatcher {
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeValidate,
                operation: "patch",
                user: claims.as_ref(),
                entity_id: Some(entity_id.as_str().to_string()),
            },
            &mut merged,
        )
        .await?;
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeChange,
                operation: "patch",
                user: claims.as_ref(),
                entity_id: Some(entity_id.as_str().to_string()),
            },
            &mut merged,
        )
        .await?;
    }

    validate_required_fields(&schema_def, &merged)?;
    check_field_constraints(&schema_def, &merged)?;

    validate_relation_targets(
        &forge,
        &policy_store,
        &schema_def,
        &merged,
        claims.as_ref(),
        &tenant_config,
    )
    .await?;

    crate::webhook::validate_subscription_fields(
        &schema_def,
        &merged,
        &state.config().custom.schema_forge.webhooks,
    )
    .await
    .map_err(|error| ForgeError::ValidationFailed {
        details: vec![error.to_string()],
    })?;

    // Compute the delta: only keys whose final value differs from the
    // loaded baseline go to the backend. This keeps PATCH's SQL UPDATE
    // actually partial, which makes the whole class of "null column
    // being rebound with the wrong type" bugs structurally impossible
    // (see issue #12). An unchanged field never hits bind_dynamic_value.
    let mut delta = std::collections::BTreeMap::new();
    for (k, v) in &merged {
        match existing.fields.get(k) {
            Some(existing_v) if existing_v == v => {}
            _ => {
                delta.insert(k.clone(), v.clone());
            }
        }
    }

    let baseline_fields = existing.fields.clone();

    // A conditional no-op still reaches storage to compare the authorized
    // baseline atomically, and advances the revision on acceptance.
    let notification = mutation_notification(claims.as_ref(), None);
    let completion = MutationCompletion {
        after_hook: None,
        state: state.clone(),
        schema: schema_def.clone(),
        claims: claims.clone(),
        headers,
        dispatcher: hook_dispatcher,
        hooks: hooks_config,
        operation: "patch",
        before: Some(baseline_fields),
        notification,
    }
    .prepare()
    .await;
    let (mut updated, revision) = if delta.is_empty() && expected.is_none() {
        completion.finish(existing.clone(), None).await;
        (existing, None)
    } else {
        let entity = Entity::with_id(entity_id, schema_name, delta);
        check_field_constraints(&schema_def, &entity.fields)?;
        persist_entity_update(&forge, entity, expected, completion).await?
    };
    filter_entity_fields(
        &policy_store,
        &mut updated,
        &schema_def,
        claims.as_ref(),
        FieldFilterDirection::Read,
    );

    Ok((
        revision_headers(revision.as_ref())?,
        Json(entity_to_response(&updated, &schema_def)),
    ))
}

/// DELETE /schemas/{schema}/entities/{id} -- Delete entity.
///
/// Conditional deletion compares the exact baseline used for authorization
/// and before-delete hooks. A conflict does not disclose a current revision.
#[instrument(skip_all, fields(schema = %schema))]
pub async fn delete_entity(
    State(state): State<AppState<SchemaForgeConfig>>,
    Path((schema, id)): Path<(String, String)>,
    OptionalClaims(claims): OptionalClaims,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ForgeError> {
    let schema_name = validate_schema_name(&schema)?;
    let forge = state
        .actor::<ForgeActor>()
        .expect("ForgeActor not registered");

    // Look up schema via actor
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetSchema {
            name: schema_name.as_str().to_string(),
            reply: ReplyChannel::new(tx),
        })
        .await;
    let schema_def = ask_forge(rx).await?.ok_or(ForgeError::SchemaNotFound {
        name: schema_name.as_str().to_string(),
    })?;

    let policy_store = fetch_policy_store(&state).await?;

    // Access check
    if let Err(e) = check_schema_access(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        AccessAction::Delete,
    ) {
        super::audit::log_forge_event(
            &state,
            claims.as_ref(),
            &headers,
            "forge.access.denied",
            acton_service::audit::AuditSeverity::Warning,
            serde_json::json!({
                "schema": &schema,
                "action": "delete",
                "user": claims.as_ref().map(|c| &c.sub),
            }),
        )
        .await;
        return Err(e);
    }

    let entity_id =
        EntityId::parse(&id).map_err(|_| ForgeError::InvalidEntityId { id: id.clone() })?;

    let (existing, baseline_revision) = load_mutation_baseline(
        &forge,
        &schema_name,
        &entity_id,
        conditional_requested(&headers),
    )
    .await?;
    require_entity_action(
        &policy_store,
        &schema_def,
        claims.as_ref(),
        &existing,
        ActionVerb::Delete,
    )?;

    // Record-level ownership check: fetch entity first and verify ownership
    let (tx, rx) = oneshot::channel();
    forge
        .send(GetRecordAccessPolicy {
            reply: ReplyChannel::new(tx),
        })
        .await;
    let record_access_policy = ask_forge(rx).await?;

    if let (Some(ref policy), Some(ref c)) = (&record_access_policy, &claims) {
        if !policy.can_delete(&schema_def, c, &existing).await {
            super::audit::log_forge_event(
                &state,
                claims.as_ref(),
                &headers,
                "forge.access.denied",
                acton_service::audit::AuditSeverity::Warning,
                serde_json::json!({
                    "schema": &schema,
                    "entity_id": existing.id.as_str(),
                    "action": "delete",
                    "user": &c.sub,
                    "reason": "record_can_delete",
                }),
            )
            .await;
            return Err(ForgeError::Forbidden {
                message: format!("not authorized to delete entity '{id}'"),
            });
        }
    }

    let expected = expected_revision(&headers, baseline_revision.as_ref())?;

    // before_delete / after_delete hook setup. Fetch entity snapshot when a
    // hook is configured so the dispatcher sees the fields being deleted.
    let hooks_config = state.config().custom.schema_forge.hooks.clone();
    let hook_dispatcher = if hooks_config.enabled && schema_def.has_hooks() {
        fetch_hook_dispatcher(&forge).await
    } else {
        None
    };
    // Hooks see the same snapshot that passed record authorization.
    let notification = mutation_notification(claims.as_ref(), Some(&existing));
    if let Some(ref dispatcher) = hook_dispatcher {
        let mut fields = existing.fields.clone();
        apply_before_hook(
            BeforeHookCtx {
                dispatcher: dispatcher.as_ref(),
                hooks_config: &hooks_config,
                schema: &schema_def,
                event: HookEvent::BeforeDelete,
                operation: "delete",
                user: claims.as_ref(),
                entity_id: Some(entity_id.as_str().to_string()),
            },
            &mut fields,
        )
        .await?;
    }

    let completion = MutationCompletion {
        after_hook: None,
        state: state.clone(),
        schema: schema_def,
        claims: claims.clone(),
        headers,
        dispatcher: hook_dispatcher,
        hooks: hooks_config,
        operation: "delete",
        before: None,
        notification: notification.clone(),
    }
    .prepare()
    .await;
    if let Some(expected) = expected {
        let (tx, rx) = oneshot::channel();
        send_mutation(
            &forge,
            DeleteEntityIf {
                schema: schema_name,
                id: entity_id,
                expected,
                reply: mutation_reply(
                    tx,
                    completion,
                    move |result: &Result<(), ConditionalMutationError>| {
                        result.as_ref().ok().map(|_| existing)
                    },
                ),
            },
            &notification,
        )
        .await?;
        await_mutation(rx).await?.map_err(conditional_error)?;
    } else {
        let (tx, rx) = oneshot::channel();
        send_mutation(
            &forge,
            DeleteEntity {
                schema: schema_name,
                id: entity_id,
                reply: mutation_reply(
                    tx,
                    completion,
                    move |result: &Result<(), schema_forge_backend::BackendError>| {
                        result.as_ref().ok().map(|_| existing)
                    },
                ),
            },
            &notification,
        )
        .await?;
        await_mutation(rx).await?.map_err(ForgeError::from)?;
    }

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema_forge_core::types::{
        Cardinality, FieldDefinition, FieldModifier, FieldName, SchemaId, TextConstraints,
    };

    #[tokio::test]
    async fn a_lost_mutation_reply_reports_an_unknown_outcome() {
        let (sender, receiver) = oneshot::channel::<()>();
        drop(sender);
        assert_eq!(
            await_mutation(receiver).await,
            Err(ForgeError::MutationOutcomeUnknown)
        );
        assert_eq!(
            ForgeError::MutationOutcomeUnknown.into_response().status(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }

    #[test]
    fn revision_condition_requires_exact_single_token_and_matching_baseline() {
        let revision = EntityRevision::fresh();
        let mut headers = HeaderMap::new();
        assert_eq!(expected_revision(&headers, Some(&revision)).unwrap(), None);
        headers.insert(
            CONDITION_HEADER,
            HeaderValue::from_str(revision.as_str()).unwrap(),
        );
        assert_eq!(
            expected_revision(&headers, Some(&revision)).unwrap(),
            Some(revision.clone())
        );
        assert!(matches!(
            expected_revision(&headers, None),
            Err(ForgeError::Conflict {
                reason: "conditional_mutation_unsupported",
                ..
            })
        ));
        assert!(matches!(
            expected_revision(&headers, Some(&EntityRevision::fresh())),
            Err(ForgeError::Conflict {
                reason: "revision_conflict",
                ..
            })
        ));
        headers.append(
            CONDITION_HEADER,
            HeaderValue::from_str(revision.as_str()).unwrap(),
        );
        assert!(matches!(
            expected_revision(&headers, Some(&revision)),
            Err(ForgeError::InvalidQuery { .. })
        ));
    }

    #[test]
    fn revision_condition_rejects_http_etag_and_malformed_values() {
        let revision = EntityRevision::fresh();
        for value in [
            "".to_string(),
            "*".to_string(),
            format!("\"{}\"", revision.as_str()),
            format!("{},{}", revision.as_str(), revision.as_str()),
            "x".repeat(129),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(CONDITION_HEADER, HeaderValue::from_str(&value).unwrap());
            assert!(matches!(
                expected_revision(&headers, Some(&revision)),
                Err(ForgeError::InvalidQuery { .. })
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert("if-match", HeaderValue::from_static("*"));
        assert!(conditional_requested(&headers));
        assert!(matches!(
            expected_revision(&headers, Some(&revision)),
            Err(ForgeError::InvalidQuery { .. })
        ));
    }

    #[test]
    fn revision_errors_do_not_disclose_backend_details() {
        let error = conditional_error(ConditionalMutationError::Backend(
            schema_forge_backend::BackendError::ConnectionError {
                message: "private database connection detail".into(),
            },
        ));
        assert!(matches!(error, ForgeError::BackendUnavailable { .. }));
        assert!(!error.to_string().contains("private database"));
    }

    #[test]
    fn revision_validation_failures_preserve_actionable_status_and_reason() {
        let error = conditional_error(ConditionalMutationError::Backend(
            schema_forge_backend::BackendError::ValidationFailed {
                field: "organization_payload_bytes".into(),
                reason: "Organization storage is full. Remove unneeded data before saving.".into(),
            },
        ));
        assert!(matches!(error, ForgeError::ValidationFailed { .. }));
        assert!(error
            .to_string()
            .contains("Remove unneeded data before saving"));
        assert_eq!(
            error.into_response().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    #[test]
    fn revision_unique_conflicts_preserve_status_without_constraint_details() {
        let error = conditional_error(ConditionalMutationError::Backend(
            schema_forge_backend::BackendError::UniqueViolation {
                schema: "PrivateSchema".into(),
                field: "hidden_computed_key".into(),
            },
        ));
        assert!(matches!(
            error,
            ForgeError::Conflict {
                reason: "unique_violation",
                ..
            }
        ));
        assert!(!error.to_string().contains("PrivateSchema"));
        assert!(!error.to_string().contains("hidden_computed_key"));
        assert_eq!(error.into_response().status(), StatusCode::CONFLICT);
    }

    #[test]
    fn revision_fk_conflicts_preserve_status_without_constraint_details() {
        let error = conditional_error(ConditionalMutationError::Backend(
            schema_forge_backend::BackendError::ForeignKeyViolation {
                schema: "PrivateChild".into(),
                constraint: "fk_PrivateChild_parent".into(),
            },
        ));
        assert!(matches!(
            error,
            ForgeError::Conflict {
                reason: "foreign_key_violation",
                ..
            }
        ));
        assert!(!error.to_string().contains("PrivateChild"));
        assert!(!error.to_string().contains("fk_PrivateChild_parent"));
        assert_eq!(error.into_response().status(), StatusCode::CONFLICT);
    }

    #[test]
    fn revision_headers_expose_only_the_opaque_row_revision() {
        assert!(revision_headers(None).unwrap().is_empty());
        let revision = EntityRevision::fresh();
        let headers = revision_headers(Some(&revision)).unwrap();
        assert_eq!(headers[REVISION_HEADER], revision.as_str());
        assert_eq!(headers["access-control-expose-headers"], "Entity-Revision");
        assert!(!headers.contains_key("etag"));
    }

    fn make_test_schema() -> SchemaDefinition {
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
                    FieldName::new("age").unwrap(),
                    FieldType::Integer(
                        schema_forge_core::types::IntegerConstraints::unconstrained(),
                    ),
                ),
                FieldDefinition::new(FieldName::new("active").unwrap(), FieldType::Boolean),
            ],
            vec![],
        )
        .unwrap()
    }

    // ---- check_field_constraints (#133) ----

    /// The neutral repro from #133: every constraint the DSL can express,
    /// on one schema.
    fn make_constrained_schema() -> SchemaDefinition {
        use schema_forge_core::types::{EnumVariants, IntegerConstraints};
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Widget").unwrap(),
            vec![
                FieldDefinition::new(
                    FieldName::new("name").unwrap(),
                    FieldType::Text(TextConstraints::with_max_length(10)),
                ),
                FieldDefinition::new(
                    FieldName::new("size").unwrap(),
                    FieldType::Integer(IntegerConstraints::with_range(1, 5).unwrap()),
                ),
                FieldDefinition::new(
                    FieldName::new("kind").unwrap(),
                    FieldType::Enum(
                        EnumVariants::new(vec!["alpha".into(), "beta".into()]).unwrap(),
                    ),
                ),
            ],
            vec![],
        )
        .unwrap()
    }

    fn constraint_errors(fields: &[(&str, DynamicValue)]) -> Vec<String> {
        let map: BTreeMap<String, DynamicValue> = fields
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        match check_field_constraints(&make_constrained_schema(), &map) {
            Ok(()) => Vec::new(),
            Err(ForgeError::ValidationFailed { details }) => details,
            Err(other) => panic!("expected ValidationFailed, got {other:?}"),
        }
    }

    #[test]
    fn check_field_constraints_accepts_a_conforming_write() {
        assert!(constraint_errors(&[
            ("name", DynamicValue::Text("ok".into())),
            ("size", DynamicValue::Integer(3)),
            ("kind", DynamicValue::Enum("alpha".into())),
        ])
        .is_empty());
    }

    #[test]
    fn check_field_constraints_rejects_an_unknown_enum_variant() {
        let errors = constraint_errors(&[("kind", DynamicValue::Enum("gamma".into()))]);
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("field 'kind'")
                && errors[0].contains("gamma")
                && errors[0].contains("alpha, beta"),
            "the 422 must name the field and the allowed variants, got: {}",
            errors[0]
        );
    }

    #[test]
    fn check_field_constraints_rejects_an_over_length_text() {
        let errors =
            constraint_errors(&[("name", DynamicValue::Text("this is far too long".into()))]);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("field 'name'"), "got: {}", errors[0]);
    }

    #[test]
    fn check_field_constraints_rejects_an_out_of_range_integer() {
        assert_eq!(
            constraint_errors(&[("size", DynamicValue::Integer(0))]).len(),
            1
        );
        assert_eq!(
            constraint_errors(&[("size", DynamicValue::Integer(9))]).len(),
            1
        );
    }

    #[test]
    fn check_field_constraints_reports_every_violation_at_once() {
        // One round trip should tell the caller everything that is wrong,
        // the way the existing type and required-field errors already do.
        let errors = constraint_errors(&[
            ("name", DynamicValue::Text("this is far too long".into())),
            ("size", DynamicValue::Integer(0)),
            ("kind", DynamicValue::Enum("gamma".into())),
        ]);
        assert_eq!(errors.len(), 3, "got: {errors:?}");
    }

    #[test]
    fn check_field_constraints_skips_fields_not_in_the_schema() {
        // Server-injected columns like `_tenant` carry no declared
        // constraints and must pass straight through.
        assert!(constraint_errors(
            &[("_tenant", DynamicValue::Text("org_0123456789".repeat(10))),]
        )
        .is_empty());
    }

    #[test]
    fn check_field_constraints_ignores_nulls() {
        // Nullability is the `required` modifier's job, enforced in
        // `json_to_entity_fields_with_mode`.
        assert!(constraint_errors(&[
            ("kind", DynamicValue::Null),
            ("size", DynamicValue::Null),
            ("name", DynamicValue::Null),
        ])
        .is_empty());
    }

    #[test]
    fn json_to_entity_fields_basic() {
        let schema = make_test_schema();
        let mut json_fields = serde_json::Map::new();
        json_fields.insert("name".into(), serde_json::json!("Alice"));
        json_fields.insert("age".into(), serde_json::json!(30));
        json_fields.insert("active".into(), serde_json::json!(true));

        let result = json_to_entity_fields(&schema, &json_fields).unwrap();
        assert_eq!(
            result.get("name"),
            Some(&DynamicValue::Text("Alice".into()))
        );
        assert_eq!(result.get("age"), Some(&DynamicValue::Integer(30)));
        assert_eq!(result.get("active"), Some(&DynamicValue::Boolean(true)));
    }

    #[test]
    fn json_to_entity_fields_missing_required() {
        let schema = make_test_schema();
        let json_fields = serde_json::Map::new(); // missing "name" which is required

        let result = json_to_entity_fields(&schema, &json_fields);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.contains("required") && e.contains("name")));
    }

    #[test]
    fn json_to_entity_fields_type_mismatch() {
        let schema = make_test_schema();
        let mut json_fields = serde_json::Map::new();
        json_fields.insert("name".into(), serde_json::json!("Alice"));
        json_fields.insert("age".into(), serde_json::json!("not a number"));

        let result = json_to_entity_fields(&schema, &json_fields);
        assert!(result.is_err());
    }

    #[test]
    fn json_to_entity_fields_unknown_field_rejected() {
        let schema = make_test_schema();
        let mut json_fields = serde_json::Map::new();
        json_fields.insert("name".into(), serde_json::json!("Alice"));
        json_fields.insert("extra".into(), serde_json::json!("extra value"));

        for mode in [ConversionMode::Replace, ConversionMode::Merge] {
            let errors = json_to_entity_fields_with_mode(&schema, &json_fields, mode).unwrap_err();
            assert_eq!(errors, vec!["unknown field 'extra'"]);
        }
    }

    #[test]
    fn dynamic_value_to_json_primitives() {
        assert_eq!(
            dynamic_value_to_json(&DynamicValue::Null),
            serde_json::Value::Null
        );
        assert_eq!(
            dynamic_value_to_json(&DynamicValue::Text("hello".into())),
            serde_json::json!("hello")
        );
        assert_eq!(
            dynamic_value_to_json(&DynamicValue::Integer(42)),
            serde_json::json!(42)
        );
        assert_eq!(
            dynamic_value_to_json(&DynamicValue::Boolean(true)),
            serde_json::json!(true)
        );
    }

    #[test]
    fn parse_resolve_param_defaults_to_true() {
        let mut params = HashMap::new();
        assert!(parse_truthy_flag(&params, "resolve"));
        params.insert("resolve".to_string(), "true".to_string());
        assert!(parse_truthy_flag(&params, "resolve"));
    }

    #[test]
    fn parse_resolve_param_honors_falsy_values() {
        for falsy in ["false", "0", "no", "off"] {
            let mut params = HashMap::new();
            params.insert("resolve".to_string(), falsy.to_string());
            assert!(
                !parse_truthy_flag(&params, "resolve"),
                "{falsy} should opt out of relation resolution"
            );
        }
    }

    #[test]
    fn collect_relation_ids_handles_all_shapes() {
        let mut out = HashSet::new();
        collect_relation_ids(&DynamicValue::Text("abc".into()), &mut out);
        collect_relation_ids(
            &DynamicValue::Array(vec![
                DynamicValue::Text("xyz".into()),
                DynamicValue::Text("".into()), // empty strings skipped
            ]),
            &mut out,
        );
        let id = EntityId::new("contact");
        collect_relation_ids(&DynamicValue::RefArray(vec![id.clone()]), &mut out);
        collect_relation_ids(&DynamicValue::Ref(id.clone()), &mut out);

        assert!(out.contains("abc"));
        assert!(out.contains("xyz"));
        assert!(out.contains(id.as_str()));
        assert!(!out.contains(""));
    }

    #[test]
    fn apply_relation_displays_emits_sibling_keys() {
        use schema_forge_core::types::{
            Cardinality, FieldDefinition, FieldName, FieldType, SchemaId, SchemaName,
        };

        // Schema with one Relation(One) field "agency".
        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Opportunity").unwrap(),
            vec![FieldDefinition::new(
                FieldName::new("agency").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("Agency").unwrap(),
                    cardinality: Cardinality::One,
                },
            )],
            Vec::new(),
        )
        .unwrap();

        let mut fields = BTreeMap::new();
        fields.insert(
            "agency".to_string(),
            DynamicValue::Text("entity_01abcd".into()),
        );
        let entity = Entity::new(schema.name.clone(), fields);
        let mut response = entity_to_response(&entity, &schema);

        let mut id_to_display = HashMap::new();
        id_to_display.insert(
            "entity_01abcd".to_string(),
            "Department of Homeland Security".to_string(),
        );
        let mut display_map = HashMap::new();
        display_map.insert("agency".to_string(), id_to_display);

        apply_relation_displays(&mut response, &schema, &entity, &display_map);

        assert_eq!(
            response.fields.get("agency__display"),
            Some(&serde_json::json!("Department of Homeland Security"))
        );
    }

    #[test]
    fn apply_relation_displays_omits_hidden_relation() {
        use schema_forge_core::types::{
            Cardinality, FieldDefinition, FieldName, FieldType, SchemaId, SchemaName,
        };

        // Schema with one Relation(One) field "agency".
        let mut schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Opportunity").unwrap(),
            vec![FieldDefinition::new(
                FieldName::new("agency").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("Agency").unwrap(),
                    cardinality: Cardinality::One,
                },
            )],
            Vec::new(),
        )
        .unwrap();

        schema.fields[0].annotations.push(FieldAnnotation::Hidden);
        let mut fields = BTreeMap::new();
        fields.insert(
            "agency".to_string(),
            DynamicValue::Text("entity_01abcd".into()),
        );
        let entity = Entity::new(schema.name.clone(), fields);
        let mut response = entity_to_response(&entity, &schema);

        let mut id_to_display = HashMap::new();
        id_to_display.insert(
            "entity_01abcd".to_string(),
            "Department of Homeland Security".to_string(),
        );
        let mut display_map = HashMap::new();
        display_map.insert("agency".to_string(), id_to_display);

        apply_relation_displays(&mut response, &schema, &entity, &display_map);

        assert!(!response.fields.contains_key("agency"));
        assert!(!response.fields.contains_key("agency__display"));
    }

    #[test]
    fn apply_relation_displays_many_preserves_order_and_nulls() {
        use schema_forge_core::types::{
            Cardinality, FieldDefinition, FieldName, FieldType, SchemaId, SchemaName,
        };

        let schema = SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Opportunity").unwrap(),
            vec![FieldDefinition::new(
                FieldName::new("contacts").unwrap(),
                FieldType::Relation {
                    target: SchemaName::new("Contact").unwrap(),
                    cardinality: Cardinality::Many,
                },
            )],
            Vec::new(),
        )
        .unwrap();

        let id_a = EntityId::new("contact");
        let id_b = EntityId::new("contact");
        let mut fields = BTreeMap::new();
        fields.insert(
            "contacts".to_string(),
            DynamicValue::RefArray(vec![id_a.clone(), id_b.clone()]),
        );
        let entity = Entity::new(schema.name.clone(), fields);
        let mut response = entity_to_response(&entity, &schema);

        let mut id_to_display = HashMap::new();
        id_to_display.insert(id_a.as_str().to_string(), "Alice".to_string());
        // id_b intentionally missing to assert null slot preservation.
        let mut display_map = HashMap::new();
        display_map.insert("contacts".to_string(), id_to_display);

        apply_relation_displays(&mut response, &schema, &entity, &display_map);

        let parallel = response.fields.get("contacts__display").unwrap();
        assert_eq!(
            parallel,
            &serde_json::json!(["Alice", serde_json::Value::Null])
        );
    }

    #[test]
    fn entity_to_response_roundtrip() {
        let schema = test_contact_schema();
        let entity = Entity::new(
            SchemaName::new("Contact").unwrap(),
            BTreeMap::from([
                ("name".to_string(), DynamicValue::Text("Alice".into())),
                ("age".to_string(), DynamicValue::Integer(30)),
            ]),
        );
        let response = entity_to_response(&entity, &schema);
        assert_eq!(response.schema, "Contact");
        assert!(response.id.starts_with("contact_"));
        assert_eq!(
            response.fields.get("name"),
            Some(&serde_json::json!("Alice"))
        );
        assert_eq!(response.fields.get("age"), Some(&serde_json::json!(30)));
    }

    /// Test helper: a Contact schema with `name` (text) and `age` (integer).
    /// Avoids a per-test re-declaration when the test only needs a Contact
    /// shape to satisfy `entity_to_response`'s schema-aware filtering.
    fn test_contact_schema() -> SchemaDefinition {
        use schema_forge_core::types::{
            FieldDefinition, FieldName, FieldType, IntegerConstraints, SchemaId, SchemaName,
            TextConstraints,
        };
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new("Contact").unwrap(),
            vec![
                FieldDefinition::new(
                    FieldName::new("name").unwrap(),
                    FieldType::Text(TextConstraints::unconstrained()),
                ),
                FieldDefinition::new(
                    FieldName::new("age").unwrap(),
                    FieldType::Integer(IntegerConstraints::default()),
                ),
                FieldDefinition::new(FieldName::new("active").unwrap(), FieldType::Boolean),
            ],
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn convert_json_untyped_all_types() {
        assert_eq!(
            convert_json_untyped(&serde_json::json!(null)).unwrap(),
            DynamicValue::Null
        );
        assert_eq!(
            convert_json_untyped(&serde_json::json!(true)).unwrap(),
            DynamicValue::Boolean(true)
        );
        assert_eq!(
            convert_json_untyped(&serde_json::json!(42)).unwrap(),
            DynamicValue::Integer(42)
        );
        assert_eq!(
            convert_json_untyped(&serde_json::json!("text")).unwrap(),
            DynamicValue::Text("text".into())
        );
    }

    #[test]
    fn convert_json_untyped_array() {
        let result = convert_json_untyped(&serde_json::json!([1, 2, 3])).unwrap();
        assert!(matches!(result, DynamicValue::Array(arr) if arr.len() == 3));
    }

    #[test]
    fn convert_json_untyped_object() {
        let result = convert_json_untyped(&serde_json::json!({"key": "value"})).unwrap();
        assert!(matches!(result, DynamicValue::Composite(map) if map.len() == 1));
    }

    #[test]
    fn composite_api_and_hook_conversion_preserve_nested_types() {
        let schema = schema_forge_dsl::parse(
            r#"schema Job {
            settings: composite {
                delay: duration checksum: bytes at: datetime
                counters: map<text, integer> delays: duration[]
                nested: composite { delay: duration }
            }
        }"#,
        )
        .unwrap()
        .remove(0);
        let field_type = &schema.fields[0].field_type;
        let json = serde_json::json!({
            "delay": "2m", "checksum": "aGVsbG8=", "at": "2026-01-01T00:00:00Z",
            "counters": {"success": 2}, "delays": ["1s"], "nested": {"delay": "3s"}
        });
        let api = convert_json_with_type_hint(&json, field_type).unwrap();
        let hook =
            coerce_dynamic_value_with_type_hint(convert_json_untyped(&json).unwrap(), field_type)
                .unwrap();
        assert_eq!(api, hook);
        let DynamicValue::Composite(fields) = api else {
            panic!("expected composite")
        };
        assert_eq!(
            fields["delay"],
            DynamicValue::Duration(chrono::TimeDelta::seconds(120))
        );
        assert_eq!(fields["checksum"], DynamicValue::Bytes(b"hello".to_vec()));
        assert!(matches!(fields["at"], DynamicValue::DateTime(_)));
        assert!(matches!(fields["counters"], DynamicValue::Map(_)));
        assert_eq!(
            fields["delays"],
            DynamicValue::Array(vec![DynamicValue::Duration(chrono::TimeDelta::seconds(1))])
        );
        let DynamicValue::Composite(nested) = &fields["nested"] else {
            panic!("expected nested composite")
        };
        assert_eq!(
            nested["delay"],
            DynamicValue::Duration(chrono::TimeDelta::seconds(3))
        );
        let error = convert_json_with_type_hint(
            &serde_json::json!({"nested": {"delay": "invalid"}}),
            field_type,
        )
        .unwrap_err();
        assert!(error.contains("nested: delay:"));
    }

    #[test]
    fn composite_conversion_rejects_wrong_shape_and_undeclared_or_hidden_input() {
        let schema = schema_forge_dsl::parse(
            "schema Job { settings: composite { visible: text secret: text @hidden } }",
        )
        .unwrap()
        .remove(0);
        let field_type = &schema.fields[0].field_type;
        for input in [
            serde_json::json!("text"),
            serde_json::json!({"unknown": 1}),
            serde_json::json!({"secret": "value"}),
        ] {
            assert!(convert_json_with_type_hint(&input, field_type).is_err());
        }
        assert_eq!(
            convert_json_with_type_hint(&serde_json::Value::Null, field_type).unwrap(),
            DynamicValue::Null
        );
    }

    fn map_string_integer_type() -> FieldType {
        FieldType::Map {
            key: Box::new(FieldType::Text(
                schema_forge_core::types::TextConstraints::unconstrained(),
            )),
            value: Box::new(FieldType::Integer(
                schema_forge_core::types::IntegerConstraints::unconstrained(),
            )),
        }
    }

    #[test]
    fn convert_map_object_with_type_hint() {
        let ft = map_string_integer_type();
        let result =
            convert_json_with_type_hint(&serde_json::json!({"a": 1, "b": 2}), &ft).unwrap();
        let DynamicValue::Map(map) = result else {
            panic!("expected Map");
        };
        assert_eq!(map.get("a"), Some(&DynamicValue::Integer(1)));
        assert_eq!(map.get("b"), Some(&DynamicValue::Integer(2)));
    }

    #[test]
    fn convert_map_value_type_mismatch_rejected() {
        // A value that does not match the declared value type fails closed.
        let ft = map_string_integer_type();
        let result = convert_json_with_type_hint(&serde_json::json!({"a": "not-an-int"}), &ft);
        assert!(result.is_err(), "expected mismatch error, got {result:?}");
    }

    #[test]
    fn convert_map_null_is_null() {
        let ft = map_string_integer_type();
        let result = convert_json_with_type_hint(&serde_json::json!(null), &ft).unwrap();
        assert_eq!(result, DynamicValue::Null);
    }

    #[test]
    fn convert_map_non_object_rejected() {
        let ft = map_string_integer_type();
        let result = convert_json_with_type_hint(&serde_json::json!([1, 2]), &ft);
        assert!(result.is_err());
    }

    #[test]
    fn coerce_map_recurses_values() {
        // A Map of stringly-typed integers coerces each value against the
        // declared value type.
        let ft = map_string_integer_type();
        let mut map = BTreeMap::new();
        map.insert("a".to_string(), DynamicValue::Text("7".into()));
        let result = coerce_dynamic_value_with_type_hint(DynamicValue::Map(map), &ft).unwrap();
        let DynamicValue::Map(out) = result else {
            panic!("expected Map");
        };
        assert_eq!(out.get("a"), Some(&DynamicValue::Integer(7)));
    }

    #[test]
    fn convert_relation_ref_from_json() {
        let entity_id = EntityId::new("project");
        let id_str = entity_id.as_str().to_string();
        let field_type = FieldType::Relation {
            target: SchemaName::new("Project").unwrap(),
            cardinality: Cardinality::One,
        };
        let result = convert_json_with_type_hint(&serde_json::json!(id_str), &field_type).unwrap();
        assert!(matches!(result, DynamicValue::Ref(ref id) if id.as_str() == id_str));
    }

    #[test]
    fn convert_relation_ref_null() {
        let field_type = FieldType::Relation {
            target: SchemaName::new("Project").unwrap(),
            cardinality: Cardinality::One,
        };
        let result = convert_json_with_type_hint(&serde_json::json!(null), &field_type).unwrap();
        assert_eq!(result, DynamicValue::Null);
    }

    #[test]
    fn convert_relation_ref_array() {
        let id1 = EntityId::new("tag");
        let id2 = EntityId::new("tag");
        let field_type = FieldType::Relation {
            target: SchemaName::new("Tag").unwrap(),
            cardinality: Cardinality::Many,
        };
        let json = serde_json::json!([id1.as_str(), id2.as_str()]);
        let result = convert_json_with_type_hint(&json, &field_type).unwrap();
        assert!(matches!(result, DynamicValue::RefArray(ids) if ids.len() == 2));
    }

    #[test]
    fn convert_array_with_type_hint() {
        let field_type = FieldType::Array(Box::new(FieldType::Boolean));
        let json = serde_json::json!([true, false, true]);
        let result = convert_json_with_type_hint(&json, &field_type).unwrap();
        assert!(matches!(result, DynamicValue::Array(arr) if arr.len() == 3));
    }

    // -- json_to_filter tests --

    #[test]
    fn json_to_filter_eq() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "eq", "field": "name", "value": "Alice"});
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::Eq { .. }));
    }

    #[test]
    fn json_to_filter_gt_integer() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "gt", "field": "age", "value": 25});
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(
            filter,
            Filter::Gt { ref value, .. } if *value == DynamicValue::Integer(25)
        ));
    }

    #[test]
    fn json_to_filter_and() {
        let schema = make_test_schema();
        let json = serde_json::json!({
            "op": "and",
            "filters": [
                {"op": "eq", "field": "name", "value": "Alice"},
                {"op": "gt", "field": "age", "value": 25}
            ]
        });
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::And { ref filters } if filters.len() == 2));
    }

    #[test]
    fn json_to_filter_or() {
        let schema = make_test_schema();
        let json = serde_json::json!({
            "op": "or",
            "filters": [
                {"op": "eq", "field": "active", "value": true},
                {"op": "eq", "field": "active", "value": false}
            ]
        });
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::Or { .. }));
    }

    #[test]
    fn json_to_filter_not() {
        let schema = make_test_schema();
        let json = serde_json::json!({
            "op": "not",
            "filter": {"op": "eq", "field": "active", "value": false}
        });
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::Not { .. }));
    }

    #[test]
    fn json_to_filter_contains() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "contains", "field": "name", "value": "lic"});
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::Contains { .. }));
    }

    #[test]
    fn json_to_filter_startswith() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "startswith", "field": "name", "value": "Al"});
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::StartsWith { .. }));
    }

    #[test]
    fn json_to_filter_in() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "in", "field": "age", "values": [20, 25, 30]});
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::In { ref values, .. } if values.len() == 3));
    }

    #[test]
    fn json_to_filter_unknown_op() {
        let schema = make_test_schema();
        let json = serde_json::json!({"op": "regex", "field": "name", "value": ".*"});
        let result = json_to_filter(&json, &schema);
        assert!(result.is_err());
    }

    #[test]
    fn json_to_filter_missing_op() {
        let schema = make_test_schema();
        let json = serde_json::json!({"field": "name", "value": "Alice"});
        let result = json_to_filter(&json, &schema);
        assert!(result.is_err());
    }

    #[test]
    fn json_to_filter_not_object() {
        let schema = make_test_schema();
        let json = serde_json::json!("not an object");
        let result = json_to_filter(&json, &schema);
        assert!(result.is_err());
    }

    #[test]
    fn json_to_filter_nested_and_or() {
        let schema = make_test_schema();
        let json = serde_json::json!({
            "op": "and",
            "filters": [
                {"op": "eq", "field": "name", "value": "Alice"},
                {
                    "op": "or",
                    "filters": [
                        {"op": "gt", "field": "age", "value": 20},
                        {"op": "eq", "field": "active", "value": true}
                    ]
                }
            ]
        });
        let filter = json_to_filter(&json, &schema).unwrap();
        assert!(matches!(filter, Filter::And { ref filters } if filters.len() == 2));
    }

    // -- EntityQueryBody fields deserialization --

    #[test]
    fn query_body_deserializes_fields() {
        let json = serde_json::json!({
            "fields": ["name", "age"],
            "limit": 10
        });
        let body: EntityQueryBody = serde_json::from_value(json).unwrap();
        assert_eq!(
            body.fields,
            Some(vec!["name".to_string(), "age".to_string()])
        );
        assert_eq!(body.limit, Some(10));
    }

    #[test]
    fn query_body_fields_defaults_to_none() {
        let json = serde_json::json!({ "limit": 10 });
        let body: EntityQueryBody = serde_json::from_value(json).unwrap();
        assert!(body.fields.is_none());
    }

    // -- Projection applied to entity fields --

    #[test]
    fn projection_filters_entity_fields() {
        let schema = test_contact_schema();
        let mut entity = Entity::new(
            SchemaName::new("Contact").unwrap(),
            BTreeMap::from([
                ("name".to_string(), DynamicValue::Text("Alice".into())),
                ("age".to_string(), DynamicValue::Integer(30)),
                ("active".to_string(), DynamicValue::Boolean(true)),
            ]),
        );
        let proj: HashSet<String> = ["name".to_string()].into_iter().collect();
        entity.fields.retain(|k, _| proj.contains(k));
        let response = entity_to_response(&entity, &schema);
        assert_eq!(response.fields.len(), 1);
        assert_eq!(
            response.fields.get("name"),
            Some(&serde_json::json!("Alice"))
        );
        assert!(response.fields.get("age").is_none());
        assert!(response.fields.get("active").is_none());
    }

    #[test]
    fn projection_none_returns_all_fields() {
        let schema = test_contact_schema();
        let entity = Entity::new(
            SchemaName::new("Contact").unwrap(),
            BTreeMap::from([
                ("name".to_string(), DynamicValue::Text("Alice".into())),
                ("age".to_string(), DynamicValue::Integer(30)),
            ]),
        );
        let response = entity_to_response(&entity, &schema);
        assert_eq!(response.fields.len(), 2);
    }

    // -----------------------------------------------------------------
    // coerce_dynamic_value_with_type_hint (issue #6 regression coverage)
    // -----------------------------------------------------------------

    #[test]
    fn coerce_datetime_from_text_succeeds() {
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("2025-04-12T10:00:00Z".into()),
            &FieldType::DateTime,
        )
        .unwrap();
        let expected = "2025-04-12T10:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert_eq!(result, DynamicValue::DateTime(expected));
    }

    #[test]
    fn coerce_datetime_from_text_invalid_returns_err() {
        let err = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("not-a-date".into()),
            &FieldType::DateTime,
        )
        .unwrap_err();
        assert!(err.contains("invalid datetime"), "unexpected error: {err}");
        assert!(err.contains("not-a-date"));
    }

    #[test]
    fn coerce_duration_from_text_succeeds() {
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("220752000s".into()),
            &FieldType::Duration,
        )
        .unwrap();
        assert_eq!(
            result,
            DynamicValue::Duration(chrono::TimeDelta::seconds(220_752_000))
        );
    }

    #[test]
    fn coerce_duration_from_text_invalid_returns_err() {
        let err = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("not-a-duration".into()),
            &FieldType::Duration,
        )
        .unwrap_err();
        assert!(err.contains("invalid duration"), "unexpected error: {err}");
    }

    #[test]
    fn convert_duration_json_string_parses() {
        let result =
            convert_json_with_type_hint(&serde_json::json!("2555d"), &FieldType::Duration).unwrap();
        assert_eq!(
            result,
            DynamicValue::Duration(chrono::TimeDelta::seconds(220_752_000))
        );
    }

    #[test]
    fn convert_bytes_json_base64_decodes() {
        let result = convert_json_with_type_hint(
            &serde_json::json!("aGVsbG8="),
            &FieldType::Bytes(schema_forge_core::types::BytesConstraints::unconstrained()),
        )
        .unwrap();
        assert_eq!(result, DynamicValue::Bytes(b"hello".to_vec()));
    }

    #[test]
    fn convert_bytes_json_invalid_base64_returns_err() {
        let err = convert_json_with_type_hint(
            &serde_json::json!("!!!not base64!!!"),
            &FieldType::Bytes(schema_forge_core::types::BytesConstraints::unconstrained()),
        )
        .unwrap_err();
        assert!(err.contains("invalid base64"), "unexpected error: {err}");
    }

    #[test]
    fn convert_bytes_json_oversized_returns_err() {
        // "aGVsbG8=" decodes to 5 bytes; cap at 2.
        let err = convert_json_with_type_hint(
            &serde_json::json!("aGVsbG8="),
            &FieldType::Bytes(schema_forge_core::types::BytesConstraints::with_max_size(2)),
        )
        .unwrap_err();
        assert!(
            err.contains("exceeds") && err.contains("max_size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn coerce_bytes_from_text_base64_decodes() {
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("aGVsbG8=".into()),
            &FieldType::Bytes(schema_forge_core::types::BytesConstraints::unconstrained()),
        )
        .unwrap();
        assert_eq!(result, DynamicValue::Bytes(b"hello".to_vec()));
    }

    #[test]
    fn coerce_bytes_passthrough_enforces_max_size() {
        let err = coerce_dynamic_value_with_type_hint(
            DynamicValue::Bytes(vec![1, 2, 3]),
            &FieldType::Bytes(schema_forge_core::types::BytesConstraints::with_max_size(2)),
        )
        .unwrap_err();
        assert!(
            err.contains("exceeds") && err.contains("max_size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn coerce_datetime_passthrough() {
        let dt = chrono::Utc::now();
        let result =
            coerce_dynamic_value_with_type_hint(DynamicValue::DateTime(dt), &FieldType::DateTime)
                .unwrap();
        assert_eq!(result, DynamicValue::DateTime(dt));
    }

    #[test]
    fn coerce_datetime_null_passthrough() {
        let result =
            coerce_dynamic_value_with_type_hint(DynamicValue::Null, &FieldType::DateTime).unwrap();
        assert_eq!(result, DynamicValue::Null);
    }

    #[test]
    fn coerce_enum_from_text() {
        let enum_type = FieldType::Enum(
            schema_forge_core::types::EnumVariants::new(vec!["Active".into(), "Inactive".into()])
                .unwrap(),
        );
        let result =
            coerce_dynamic_value_with_type_hint(DynamicValue::Text("Active".into()), &enum_type)
                .unwrap();
        assert_eq!(result, DynamicValue::Enum("Active".into()));
    }

    #[test]
    fn coerce_relation_from_text_parses_entity_id() {
        let relation = FieldType::Relation {
            target: SchemaName::new("Company").unwrap(),
            cardinality: Cardinality::One,
        };
        let id = EntityId::new("company");
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text(id.as_str().to_string()),
            &relation,
        )
        .unwrap();
        assert_eq!(result, DynamicValue::Ref(id));
    }

    #[test]
    fn coerce_relation_from_text_invalid_returns_err() {
        let relation = FieldType::Relation {
            target: SchemaName::new("Company").unwrap(),
            cardinality: Cardinality::One,
        };
        let err =
            coerce_dynamic_value_with_type_hint(DynamicValue::Text("not-an-id".into()), &relation)
                .unwrap_err();
        assert!(
            err.contains("invalid entity reference"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn coerce_relation_many_from_array_of_text() {
        let relation = FieldType::Relation {
            target: SchemaName::new("Tag").unwrap(),
            cardinality: Cardinality::Many,
        };
        let id1 = EntityId::new("tag");
        let id2 = EntityId::new("tag");
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Array(vec![
                DynamicValue::Text(id1.as_str().to_string()),
                DynamicValue::Text(id2.as_str().to_string()),
            ]),
            &relation,
        )
        .unwrap();
        assert_eq!(result, DynamicValue::RefArray(vec![id1, id2]));
    }

    #[test]
    fn coerce_array_of_datetime_recurses() {
        let array_type = FieldType::Array(Box::new(FieldType::DateTime));
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Array(vec![
                DynamicValue::Text("2025-04-12T10:00:00Z".into()),
                DynamicValue::Text("2025-04-13T10:00:00Z".into()),
            ]),
            &array_type,
        )
        .unwrap();
        match result {
            DynamicValue::Array(items) => {
                assert_eq!(items.len(), 2);
                assert!(matches!(items[0], DynamicValue::DateTime(_)));
                assert!(matches!(items[1], DynamicValue::DateTime(_)));
            }
            other => panic!("expected Array, got {other:?}"),
        }
    }

    #[test]
    fn coerce_text_passthrough() {
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("hello".into()),
            &FieldType::Text(TextConstraints::unconstrained()),
        )
        .unwrap();
        assert_eq!(result, DynamicValue::Text("hello".into()));
    }

    #[test]
    fn coerce_integer_from_text() {
        let result = coerce_dynamic_value_with_type_hint(
            DynamicValue::Text("42".into()),
            &FieldType::Integer(schema_forge_core::types::IntegerConstraints::unconstrained()),
        )
        .unwrap();
        assert_eq!(result, DynamicValue::Integer(42));
    }
}

#[cfg(test)]
#[path = "public_relations_tests.rs"]
mod public_relations_tests;

#[cfg(test)]
mod audit_change_tests {
    use super::*;

    #[test]
    fn changed_names_include_removed_and_added_but_never_unchanged_fields_or_values() {
        let before = BTreeMap::from([
            ("same".into(), DynamicValue::Text("same".into())),
            ("removed".into(), DynamicValue::Text("SECRET".into())),
            ("changed".into(), DynamicValue::Text("old".into())),
        ]);
        let after = BTreeMap::from([
            ("same".into(), DynamicValue::Text("same".into())),
            ("added".into(), DynamicValue::Text("SECRET".into())),
            ("changed".into(), DynamicValue::Text("new".into())),
        ]);
        assert_eq!(
            changed_field_names(&before, &after),
            vec!["added", "changed", "removed"]
        );
        assert!(changed_field_names(&before, &before).is_empty());
    }
}
