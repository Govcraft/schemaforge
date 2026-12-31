//! Message types for the `ForgeActor`.
//!
//! Each message type corresponds to an operation the actor can perform.
//! Messages require `Clone + Debug + Send + Sync` (for acton-reactive's `ActonMessage`).
//!
//! Request-response messages embed a [`ReplyChannel<T>`] that the actor handler
//! uses to send the response back to the caller via a `tokio::sync::oneshot` channel.
//! Fire-and-forget messages (mutations with no response) omit the reply channel.

use std::collections::HashMap;
use std::sync::Arc;

use schema_forge_backend::auth::RecordAccessPolicy;
use schema_forge_backend::entity::{Entity, QueryResult};
use schema_forge_backend::error::BackendError;
use schema_forge_backend::tenant::TenantConfig;
use schema_forge_backend::traits::SchemaChange;
use schema_forge_core::migration::MigrationStep;
use schema_forge_core::query::{AggregateQuery, AggregateResult, Query};
use schema_forge_core::types::{DynamicValue, EntityId, FieldName, SchemaDefinition, SchemaName};
use tokio::sync::{oneshot, Mutex};

// ---------------------------------------------------------------------------
// ReplyChannel — Clone-safe oneshot wrapper
// ---------------------------------------------------------------------------

type Completion<T> = Box<
    dyn FnOnce(
            &T,
            Option<Arc<dyn crate::state::DynForgeBackend>>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + Sync>>
        + Send
        + Sync,
>;
struct PendingReply<T> {
    sender: oneshot::Sender<T>,
    completion: Option<Completion<T>>,
}
/// A single-use reply channel that satisfies `Clone` (required by `ActonMessage`).
///
/// Wraps a `tokio::sync::oneshot::Sender<T>` in `Arc<Mutex<Option<...>>>` so that
/// `Clone` is trivially implemented (via `Arc::clone`). Only the first call to
/// [`send`](ReplyChannel::send) delivers the value; subsequent calls are no-ops.
pub struct ReplyChannel<T>(Arc<Mutex<Option<PendingReply<T>>>>);

impl<T> ReplyChannel<T> {
    /// Create a new `ReplyChannel` from a `oneshot::Sender`.
    pub fn new(sender: oneshot::Sender<T>) -> Self {
        Self(Arc::new(Mutex::new(Some(PendingReply {
            sender,
            completion: None,
        }))))
    }

    /// Send a value through the channel. Only the first call delivers; subsequent
    /// calls are silently ignored (the sender has already been consumed).
    pub async fn send(self, value: T) {
        self.send_with_backend(value, None).await;
    }

    /// Attach actor-owned post-commit work without changing mutation messages.
    pub(crate) fn with_completion<F, Fut>(sender: oneshot::Sender<T>, completion: F) -> Self
    where
        F: FnOnce(&T, Option<Arc<dyn crate::state::DynForgeBackend>>) -> Fut
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + Sync + 'static,
    {
        Self(Arc::new(Mutex::new(Some(PendingReply {
            sender,
            completion: Some(Box::new(move |value, backend| {
                Box::pin(completion(value, backend))
            })),
        }))))
    }

    /// Run completion even if the HTTP receiver was dropped. Release the
    /// single-use channel lock before awaiting any application work.
    pub(crate) async fn send_with_backend(
        self,
        value: T,
        backend: Option<Arc<dyn crate::state::DynForgeBackend>>,
    ) {
        let pending = self.0.lock().await.take();
        if let Some(PendingReply { sender, completion }) = pending {
            if let Some(completion) = completion {
                completion(&value, backend).await;
            }
            let _ = sender.send(value);
        }
    }
}

impl<T> Clone for ReplyChannel<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> std::fmt::Debug for ReplyChannel<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ReplyChannel").field(&"..").finish()
    }
}

// ---------------------------------------------------------------------------
// Registry reads (request-response)
// ---------------------------------------------------------------------------

/// Retrieve a single schema definition by name.
#[derive(Clone, Debug)]
pub struct GetSchema {
    pub name: String,
    pub reply: ReplyChannel<Option<SchemaDefinition>>,
}

/// List all registered schema definitions.
#[derive(Clone, Debug)]
pub struct ListSchemas {
    pub reply: ReplyChannel<Vec<SchemaDefinition>>,
}

/// Retrieve several schema definitions by name in a single actor round-trip.
///
/// Missing names are simply absent from the returned map — callers must
/// treat a missing entry as "schema not registered" and handle the fall-back.
/// Used by list-entity handlers to avoid sending N separate `GetSchema`
/// messages when resolving relation displays and derived collections.
#[derive(Clone, Debug)]
pub struct GetSchemasBatch {
    pub names: Vec<String>,
    pub reply: ReplyChannel<HashMap<String, SchemaDefinition>>,
}

/// Retrieve the current tenant configuration.
#[derive(Clone, Debug)]
pub struct GetTenantConfig {
    pub reply: ReplyChannel<Option<TenantConfig>>,
}

/// Retrieve the current record access policy.
///
/// Uses `Arc<dyn RecordAccessPolicy>` because the policy trait object is
/// not `Clone`; wrapping in `Arc` satisfies the `Clone` bound on messages.
#[derive(Clone, Debug)]
pub struct GetRecordAccessPolicy {
    pub reply: ReplyChannel<Option<Arc<dyn RecordAccessPolicy>>>,
}

/// Retrieve only the explicitly configured operator record policy.
#[derive(Clone, Debug)]
pub(crate) struct GetOperatorRecordAccessPolicy {
    pub reply: ReplyChannel<Option<Arc<dyn RecordAccessPolicy>>>,
}

/// Retrieve the configured hook dispatcher, if any.
///
/// Returns `None` when hook dispatch has not been wired into the actor
/// (e.g. during tests that do not exercise hooks, or in production
/// deployments where `hooks.enabled = false`).
#[derive(Clone, Debug)]
pub struct GetHookDispatcher {
    pub reply: ReplyChannel<Option<Arc<dyn crate::hooks::HookDispatcher>>>,
}

/// Retrieve the compiled Cedar policy bundle from the actor.
///
/// Returns `Some` once `InitForge` has populated the actor; `None` before
/// initialization (which only matters in tests that bypass the standard
/// boot flow).
#[derive(Clone, Debug)]
pub struct GetPolicyStore {
    pub reply: ReplyChannel<Option<Arc<crate::authz::PolicyStore>>>,
}

/// Coherent definitions and policies captured under the actor message barrier.
#[derive(Clone, Debug)]
pub struct AuthorizationSnapshot {
    pub registry: HashMap<String, SchemaDefinition>,
    pub policy: Arc<crate::authz::PolicyStoreSnapshot>,
}

/// Capture a request's authorization context without mixing registry versions.
#[derive(Clone, Debug)]
pub struct GetAuthorizationSnapshot {
    pub reply: ReplyChannel<Option<AuthorizationSnapshot>>,
}

/// Retrieve the custom policy source selected when the actor was initialized.
/// This includes CLI overrides and must be used for schema preflight checks.
#[derive(Clone, Debug)]
pub struct GetCustomPoliciesDir {
    pub reply: ReplyChannel<Option<std::path::PathBuf>>,
}

// ---------------------------------------------------------------------------
// Registry mutations
// ---------------------------------------------------------------------------

/// Commit a prevalidated schema change under the actor's mutation barrier.
/// The expected registry and policy identity guard against stale preflight plans.
#[derive(Clone, Debug)]
pub struct ApplyPreparedSchemaChange {
    pub expected_registry: HashMap<String, SchemaDefinition>,
    pub expected_policy: Arc<crate::authz::PolicyStoreSnapshot>,
    pub next_policy: Arc<crate::authz::PolicyStoreSnapshot>,
    pub definition: SchemaDefinition,
    pub remove: bool,
    pub steps: Vec<MigrationStep>,
    pub reply: ReplyChannel<Result<(), crate::error::ForgeError>>,
}

/// Commit several prevalidated schema changes together, or none of them.
/// Guarded against stale plans like [`ApplyPreparedSchemaChange`].
#[derive(Clone, Debug)]
pub struct ApplyPreparedSchemaBatch {
    pub expected_registry: HashMap<String, SchemaDefinition>,
    pub expected_policy: Arc<crate::authz::PolicyStoreSnapshot>,
    pub next_policy: Arc<crate::authz::PolicyStoreSnapshot>,
    pub changes: Vec<SchemaChange>,
    pub reply: ReplyChannel<Result<(), crate::error::ForgeError>>,
}

/// Insert or update a schema definition in the in-memory registry.
///
/// On success, the actor recompiles the Cedar policy bundle from the new
/// registry state and atomically swaps it into the running [`PolicyStore`].
/// On compile failure, the registry mutation is reverted and the error is
/// surfaced via the reply channel — the previously-running policy bundle
/// remains in force, fail-closed.
#[derive(Clone, Debug)]
pub struct InsertSchema {
    pub name: String,
    pub definition: SchemaDefinition,
    pub reply: ReplyChannel<Result<(), String>>,
}

/// Remove a schema definition from the in-memory registry.
///
/// On success the reply contains `Ok(removed)` where `removed` is the
/// previous definition (or `None` if no matching schema existed). On Cedar
/// recompile failure the removal is reverted and the error is returned via
/// `Err`.
#[derive(Clone, Debug)]
pub struct RemoveSchema {
    pub name: String,
    pub reply: ReplyChannel<Result<Option<SchemaDefinition>, String>>,
}

/// Update the tenant configuration.
/// Fire-and-forget — no reply channel needed.
#[derive(Clone, Debug)]
pub struct UpdateTenantConfig {
    pub config: Option<TenantConfig>,
}

// ---------------------------------------------------------------------------
// Backend operations (request-response via supervised tokio::spawn)
// ---------------------------------------------------------------------------

/// Create a new entity in the backend.
#[derive(Clone, Debug)]
pub struct CreateEntity {
    pub entity: Entity,
    /// Optional membership committed in the same transaction as the root.
    pub membership: Option<Entity>,
    pub reply: ReplyChannel<Result<Entity, BackendError>>,
}

/// Retrieve an entity by schema name and entity ID.
#[derive(Clone, Debug)]
pub struct GetEntity {
    pub schema: SchemaName,
    pub id: EntityId,
    pub reply: ReplyChannel<Result<Entity, BackendError>>,
}

/// Update an existing entity.
#[derive(Clone, Debug)]
pub struct UpdateEntity {
    pub entity: Entity,
    pub reply: ReplyChannel<Result<Entity, BackendError>>,
}

/// Atomically update a field only if its stored value still matches the authorized snapshot.
#[derive(Clone, Debug)]
pub struct UpdateFieldIfMatches {
    pub schema: SchemaName,
    pub id: EntityId,
    pub field: FieldName,
    pub expected: DynamicValue,
    pub value: DynamicValue,
    pub reply: ReplyChannel<Result<bool, BackendError>>,
}

/// Delete an entity by schema name and entity ID.
#[derive(Clone, Debug)]
pub struct DeleteEntity {
    pub schema: SchemaName,
    pub id: EntityId,
    pub reply: ReplyChannel<Result<(), BackendError>>,
}

/// Execute a query and return matching entities.
#[derive(Clone, Debug)]
pub struct QueryEntities {
    pub query: Query,
    pub reply: ReplyChannel<Result<QueryResult, BackendError>>,
}

/// Request a backend-certified Cedar-compatible page and exact total.
#[derive(Clone, Debug)]
pub(crate) struct QueryCedarCompatibleEntities {
    pub schema: SchemaDefinition,
    pub query: Query,
    pub scope: schema_forge_backend::auth::CedarReadScope,
    pub reply: ReplyChannel<Result<Option<QueryResult>, BackendError>>,
}

/// Count entities matching a query.
#[derive(Clone, Debug)]
pub struct CountEntities {
    pub query: Query,
    pub reply: ReplyChannel<Result<usize, BackendError>>,
}

/// Compute aggregate values over entities matching a query.
#[derive(Clone, Debug)]
pub struct AggregateEntities {
    pub query: AggregateQuery,
    pub reply: ReplyChannel<Result<Vec<AggregateResult>, BackendError>>,
}

/// Apply migration steps to a schema table.
#[derive(Clone, Debug)]
pub struct ApplyMigration {
    pub schema_name: SchemaName,
    pub steps: Vec<MigrationStep>,
    pub reply: ReplyChannel<Result<(), BackendError>>,
}

/// Store (upsert) schema metadata in the backend.
#[derive(Clone, Debug)]
pub struct StoreSchemaMetadata {
    pub definition: SchemaDefinition,
    pub reply: ReplyChannel<Result<(), BackendError>>,
}

/// Load schema metadata from the backend by name.
#[derive(Clone, Debug)]
pub struct LoadSchemaMetadata {
    pub name: SchemaName,
    pub reply: ReplyChannel<Result<Option<SchemaDefinition>, BackendError>>,
}

// ---------------------------------------------------------------------------
// Actor initialization (sent once after spawning, before serving requests)
// ---------------------------------------------------------------------------

/// Initialize the ForgeActor with runtime state.
///
/// Sent once after actor spawning via `ServiceBuilder::with_actor::<ForgeActor>()`,
/// before the service begins serving HTTP requests. Populates the actor's backend,
/// schema registry, tenant configuration, and access policy.
#[derive(Clone)]
pub struct InitForge {
    pub registry: HashMap<String, SchemaDefinition>,
    pub backend: Arc<dyn crate::state::DynForgeBackend>,
    pub tenant_config: Option<TenantConfig>,
    pub record_access_policy: Option<Arc<dyn RecordAccessPolicy>>,
    pub hook_dispatcher: Option<Arc<dyn crate::hooks::HookDispatcher>>,
    pub storage_registry: crate::storage::StorageRegistry,
    pub policy_store: Option<Arc<crate::authz::PolicyStore>>,
    /// Directory holding `*.cedar` custom policies merged into the runtime
    /// bundle on every recompile. `None` means no custom policies (the
    /// auto-discovered default falls through to `None` when
    /// `policies/custom` is absent).
    pub custom_policies_dir: Option<std::path::PathBuf>,
    pub reply: ReplyChannel<()>,
}

impl std::fmt::Debug for InitForge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InitForge")
            .field("registry_len", &self.registry.len())
            .field("backend", &"..")
            .field("tenant_config", &self.tenant_config)
            .field(
                "record_access_policy",
                &self.record_access_policy.as_ref().map(|_| ".."),
            )
            .field(
                "hook_dispatcher",
                &self.hook_dispatcher.as_ref().map(|_| ".."),
            )
            .field("storage_backends", &self.storage_registry.len())
            .field("reply", &self.reply)
            .finish()
    }
}

/// Request the StorageRegistry from the ForgeActor. Returns an empty registry
/// when no `[schema_forge.storage]` config was provided.
#[derive(Clone, Debug)]
pub struct GetStorageRegistry {
    pub reply: ReplyChannel<crate::storage::StorageRegistry>,
}

/// Read an entity and opaque revision from the same snapshot.
#[derive(Clone, Debug)]
pub struct GetVersionedEntity {
    pub schema: SchemaName,
    pub id: EntityId,
    pub reply: ReplyChannel<
        Result<
            schema_forge_backend::conditional::VersionedEntity,
            schema_forge_backend::conditional::ConditionalMutationError,
        >,
    >,
}

/// Atomically update an authorized expected record revision.
#[derive(Clone, Debug)]
pub struct UpdateEntityIf {
    pub entity: Entity,
    pub expected: schema_forge_backend::conditional::EntityRevision,
    pub reply: ReplyChannel<
        Result<
            schema_forge_backend::conditional::VersionedEntity,
            schema_forge_backend::conditional::ConditionalMutationError,
        >,
    >,
}

/// Atomically delete an authorized expected record revision.
#[derive(Clone, Debug)]
pub struct DeleteEntityIf {
    pub schema: SchemaName,
    pub id: EntityId,
    pub expected: schema_forge_backend::conditional::EntityRevision,
    pub reply:
        ReplyChannel<Result<(), schema_forge_backend::conditional::ConditionalMutationError>>,
}

/// Execute one optional create-reconciliation operation under supervision.
#[derive(Clone, Debug)]
pub struct ProcessCreateIntent {
    pub request: schema_forge_backend::create_intent::CreateIntentRequest,
    /// Optional membership committed with the entity and receipt.
    pub membership: Option<Entity>,
    pub reply: ReplyChannel<
        Result<
            schema_forge_backend::create_intent::CreateIntentReceipt,
            schema_forge_backend::create_intent::CreateIntentError,
        >,
    >,
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn completion_runs_once_even_when_the_receiver_is_gone() {
        let completed = Arc::new(AtomicUsize::new(0));
        let observed = completed.clone();
        let (tx, rx) = oneshot::channel();
        let reply = ReplyChannel::with_completion(tx, move |value: &usize, _| {
            let value = *value;
            async move {
                observed.fetch_add(value, Ordering::SeqCst);
            }
        });
        drop(rx);
        let second = reply.clone();
        tokio::join!(reply.send(1), second.send(1));
        assert_eq!(completed.load(Ordering::SeqCst), 1);
    }
}
