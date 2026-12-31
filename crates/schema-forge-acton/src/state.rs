use schema_forge_backend::conditional::{
    ConditionalMutationError, EntityRevision, VersionedEntity,
};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use schema_forge_backend::entity::{Entity, QueryResult};
use schema_forge_backend::error::BackendError;
use schema_forge_backend::tenant::TenantRef;
use schema_forge_backend::traits::{EntityStore, SchemaBackend, SchemaChange};
use schema_forge_backend::user_store::{AuthStore, ForgeUser};
use schema_forge_core::migration::MigrationStep;
use schema_forge_core::query::{AggregateQuery, AggregateResult, Query};
use schema_forge_core::types::{DynamicValue, EntityId, FieldName, SchemaDefinition, SchemaName};
use sync_wrapper::SyncFuture;
use tokio::sync::RwLock;

// ---------------------------------------------------------------------------
// DynSchemaBackend
// ---------------------------------------------------------------------------

/// Object-safe wrapper for `SchemaBackend`.
///
/// RPITIT traits cannot be used as `dyn Trait`. This wrapper uses boxed futures
/// to enable dynamic dispatch for HTTP handler state.
pub trait DynSchemaBackend: Send + Sync {
    /// Atomically persist a complete schema change or refuse without writes.
    fn apply_schema_change<'a>(
        &'a self,
        _name: &'a SchemaName,
        _steps: &'a [MigrationStep],
        _definition: Option<&'a SchemaDefinition>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(async {
            Err(BackendError::MigrationFailed {
                step: "atomic schema change".into(),
                reason: "backend does not support atomic schema changes".into(),
            })
        })
    }

    /// Whether several schemas can change in one transaction.
    fn supports_schema_batches(&self) -> bool {
        false
    }

    /// Atomically persist every change or refuse without writes.
    fn apply_schema_batch<'a>(
        &'a self,
        _changes: &'a [SchemaChange],
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(async {
            Err(BackendError::MigrationFailed {
                step: "atomic schema batch".into(),
                reason: "backend does not support atomic schema batches".into(),
            })
        })
    }

    /// Finish cross-schema constraints after explicit schema administration.
    fn finalize_schema_migrations(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + '_>> {
        Box::pin(async { Ok(()) })
    }

    /// Whether this adapter can explicitly prepare record revisions.
    fn supports_record_revisions(&self) -> bool {
        false
    }
    /// Backfill record revisions as an explicit schema administration operation.
    fn prepare_record_revisions<'a>(
        &'a self,
        _schema: &'a SchemaName,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(async {
            Err(BackendError::MigrationFailed {
                step: "prepare record revisions".into(),
                reason: "backend does not support record revisions".into(),
            })
        })
    }

    /// Apply a sequence of migration steps to a schema table.
    fn apply_migration<'a>(
        &'a self,
        schema_name: &'a SchemaName,
        steps: &'a [MigrationStep],
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>>;

    /// Store (upsert) schema metadata in the backend.
    fn store_schema_metadata<'a>(
        &'a self,
        definition: &'a SchemaDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>>;

    /// Load schema metadata by name.
    fn load_schema_metadata<'a>(
        &'a self,
        name: &'a SchemaName,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<SchemaDefinition>, BackendError>> + Send + Sync + 'a>,
    >;

    /// List all stored schema metadata.
    fn list_schema_metadata(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SchemaDefinition>, BackendError>> + Send + Sync + '_>>;
}

/// Blanket impl: any concrete `SchemaBackend` automatically implements `DynSchemaBackend`.
impl<T: SchemaBackend + 'static> DynSchemaBackend for T {
    fn apply_schema_change<'a>(
        &'a self,
        name: &'a SchemaName,
        steps: &'a [MigrationStep],
        definition: Option<&'a SchemaDefinition>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(SchemaBackend::apply_schema_change(
            self, name, steps, definition,
        )))
    }

    fn supports_schema_batches(&self) -> bool {
        SchemaBackend::supports_schema_batches(self)
    }

    fn apply_schema_batch<'a>(
        &'a self,
        changes: &'a [SchemaChange],
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(SchemaBackend::apply_schema_batch(
            self, changes,
        )))
    }

    fn finalize_schema_migrations(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + '_>> {
        Box::pin(SyncFuture::new(SchemaBackend::finalize_schema_migrations(
            self,
        )))
    }

    fn supports_record_revisions(&self) -> bool {
        SchemaBackend::supports_record_revisions(self)
    }
    fn prepare_record_revisions<'a>(
        &'a self,
        schema: &'a SchemaName,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(SchemaBackend::prepare_record_revisions(
            self, schema,
        )))
    }

    fn apply_migration<'a>(
        &'a self,
        schema_name: &'a SchemaName,
        steps: &'a [MigrationStep],
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(SchemaBackend::apply_migration(
            self,
            schema_name,
            steps,
        )))
    }

    fn store_schema_metadata<'a>(
        &'a self,
        definition: &'a SchemaDefinition,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(SchemaBackend::store_schema_metadata(
            self, definition,
        )))
    }

    fn load_schema_metadata<'a>(
        &'a self,
        name: &'a SchemaName,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<SchemaDefinition>, BackendError>> + Send + Sync + 'a>,
    > {
        Box::pin(SyncFuture::new(SchemaBackend::load_schema_metadata(
            self, name,
        )))
    }

    fn list_schema_metadata(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SchemaDefinition>, BackendError>> + Send + Sync + '_>>
    {
        Box::pin(SyncFuture::new(SchemaBackend::list_schema_metadata(self)))
    }
}

// ---------------------------------------------------------------------------
// DynEntityStore
// ---------------------------------------------------------------------------

/// Object-safe wrapper for `EntityStore`.
///
/// Same pattern as `DynSchemaBackend`: boxed futures for dynamic dispatch.
pub trait DynEntityStore: Send + Sync {
    /// Atomically replace the expected field snapshot; custom backends fail closed.
    fn update_field_if_matches<'a>(
        &'a self,
        _schema: &'a SchemaName,
        _id: &'a EntityId,
        _field: &'a FieldName,
        _expected: &'a DynamicValue,
        _value: &'a DynamicValue,
    ) -> Pin<Box<dyn Future<Output = Result<bool, BackendError>> + Send + Sync + 'a>> {
        Box::pin(async {
            Err(BackendError::QueryError {
                message: "backend does not support atomic field updates".into(),
            })
        })
    }

    /// Durable optional create reconciliation.
    fn create_intent<'a>(
        &'a self,
        _request: &'a schema_forge_backend::create_intent::CreateIntentRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        schema_forge_backend::create_intent::CreateIntentReceipt,
                        schema_forge_backend::create_intent::CreateIntentError,
                    >,
                > + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(async { Err(schema_forge_backend::create_intent::CreateIntentError::Unsupported) })
    }

    /// Atomically create a tenant root and its creator membership.
    fn create_with_membership<'a>(
        &'a self,
        _entity: &'a Entity,
        _membership: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>> {
        Box::pin(async {
            Err(BackendError::QueryError {
                message: "backend does not support atomic creator membership".into(),
            })
        })
    }

    /// Atomically commit a create receipt together with creator membership.
    fn create_intent_with_membership<'a>(
        &'a self,
        _request: &'a schema_forge_backend::create_intent::CreateIntentRequest,
        _membership: &'a Entity,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        schema_forge_backend::create_intent::CreateIntentReceipt,
                        schema_forge_backend::create_intent::CreateIntentError,
                    >,
                > + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(async { Err(schema_forge_backend::create_intent::CreateIntentError::Unsupported) })
    }

    /// Read a record and its storage revision, if supported.
    fn get_versioned<'a>(
        &'a self,
        _schema: &'a SchemaName,
        _id: &'a EntityId,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VersionedEntity, ConditionalMutationError>>
                + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(async { Err(ConditionalMutationError::Unsupported) })
    }
    /// Atomically update the expected record revision.
    fn update_if<'a>(
        &'a self,
        _entity: &'a Entity,
        _expected: &'a EntityRevision,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VersionedEntity, ConditionalMutationError>>
                + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(async { Err(ConditionalMutationError::Unsupported) })
    }
    /// Atomically delete the expected record revision.
    fn delete_if<'a>(
        &'a self,
        _schema: &'a SchemaName,
        _id: &'a EntityId,
        _expected: &'a EntityRevision,
    ) -> Pin<Box<dyn Future<Output = Result<(), ConditionalMutationError>> + Send + Sync + 'a>>
    {
        Box::pin(async { Err(ConditionalMutationError::Unsupported) })
    }

    /// Create a new entity in the backend.
    ///
    /// The returned future is `Send + Sync` so it can be awaited inside an
    /// acton-reactive `act_on` handler body without going through an inner
    /// `tokio::spawn` (which would orphan the work from the runtime).
    fn create<'a>(
        &'a self,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>>;

    /// Retrieve an entity by schema name and entity ID.
    fn get<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>>;

    /// Update an existing entity.
    fn update<'a>(
        &'a self,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>>;

    /// Delete an entity by schema name and entity ID.
    fn delete<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>>;

    /// Execute a query and return matching entities.
    fn query<'a>(
        &'a self,
        query: &'a Query,
    ) -> Pin<Box<dyn Future<Output = Result<QueryResult, BackendError>> + Send + Sync + 'a>>;

    /// Optionally return a storage-certified page equivalent to generated Cedar Read.
    fn query_cedar_compatible<'a>(
        &'a self,
        _schema: &'a SchemaDefinition,
        _query: &'a Query,
        _scope: &'a schema_forge_backend::auth::CedarReadScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<QueryResult>, BackendError>> + Send + Sync + 'a>>
    {
        Box::pin(async { Ok(None) })
    }

    /// Count entities matching a query (ignoring limit/offset).
    fn count<'a>(
        &'a self,
        query: &'a Query,
    ) -> Pin<Box<dyn Future<Output = Result<usize, BackendError>> + Send + Sync + 'a>>;

    /// Compute aggregate values over entities matching a query.
    fn aggregate<'a>(
        &'a self,
        query: &'a AggregateQuery,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AggregateResult>, BackendError>> + Send + Sync + 'a>>;
}

/// Blanket impl: any concrete `EntityStore` automatically implements `DynEntityStore`.
///
/// The underlying `EntityStore` futures are `Send` only — many backend
/// implementations (notably sqlx-based ones) hold `!Sync` state across
/// `await` points. Wrapping them in [`SyncFuture`] is sound because
/// [`Future::poll`] takes `Pin<&mut Self>` (exclusive access), so no two
/// threads can ever observe the inner non-`Sync` state simultaneously.
/// This tightening lets the boxed future satisfy acton-reactive's
/// `Send + Sync` `FutureBox` bound, so backend calls can be awaited
/// directly inside `act_on` handlers without an inner `tokio::spawn`.
impl<T: EntityStore + 'static> DynEntityStore for T {
    fn update_field_if_matches<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
        field: &'a FieldName,
        expected: &'a DynamicValue,
        value: &'a DynamicValue,
    ) -> Pin<Box<dyn Future<Output = Result<bool, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::update_field_if_matches(
            self, schema, id, field, expected, value,
        )))
    }

    fn create_intent<'a>(
        &'a self,
        request: &'a schema_forge_backend::create_intent::CreateIntentRequest,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        schema_forge_backend::create_intent::CreateIntentReceipt,
                        schema_forge_backend::create_intent::CreateIntentError,
                    >,
                > + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(SyncFuture::new(EntityStore::create_intent(self, request)))
    }

    fn create_with_membership<'a>(
        &'a self,
        entity: &'a Entity,
        membership: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::create_with_membership(
            self, entity, membership,
        )))
    }

    fn create_intent_with_membership<'a>(
        &'a self,
        request: &'a schema_forge_backend::create_intent::CreateIntentRequest,
        membership: &'a Entity,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        schema_forge_backend::create_intent::CreateIntentReceipt,
                        schema_forge_backend::create_intent::CreateIntentError,
                    >,
                > + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(SyncFuture::new(EntityStore::create_intent_with_membership(
            self, request, membership,
        )))
    }

    fn get_versioned<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VersionedEntity, ConditionalMutationError>>
                + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(SyncFuture::new(EntityStore::get_versioned(
            self, schema, id,
        )))
    }
    fn update_if<'a>(
        &'a self,
        entity: &'a Entity,
        expected: &'a EntityRevision,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VersionedEntity, ConditionalMutationError>>
                + Send
                + Sync
                + 'a,
        >,
    > {
        Box::pin(SyncFuture::new(EntityStore::update_if(
            self, entity, expected,
        )))
    }
    fn delete_if<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
        expected: &'a EntityRevision,
    ) -> Pin<Box<dyn Future<Output = Result<(), ConditionalMutationError>> + Send + Sync + 'a>>
    {
        Box::pin(SyncFuture::new(EntityStore::delete_if(
            self, schema, id, expected,
        )))
    }

    fn create<'a>(
        &'a self,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::create(self, entity)))
    }

    fn get<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::get(self, schema, id)))
    }

    fn update<'a>(
        &'a self,
        entity: &'a Entity,
    ) -> Pin<Box<dyn Future<Output = Result<Entity, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::update(self, entity)))
    }

    fn delete<'a>(
        &'a self,
        schema: &'a SchemaName,
        id: &'a EntityId,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::delete(self, schema, id)))
    }

    fn query<'a>(
        &'a self,
        query: &'a Query,
    ) -> Pin<Box<dyn Future<Output = Result<QueryResult, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::query(self, query)))
    }

    fn query_cedar_compatible<'a>(
        &'a self,
        schema: &'a SchemaDefinition,
        query: &'a Query,
        scope: &'a schema_forge_backend::auth::CedarReadScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<QueryResult>, BackendError>> + Send + Sync + 'a>>
    {
        Box::pin(SyncFuture::new(EntityStore::query_cedar_compatible(
            self, schema, query, scope,
        )))
    }

    fn count<'a>(
        &'a self,
        query: &'a Query,
    ) -> Pin<Box<dyn Future<Output = Result<usize, BackendError>> + Send + Sync + 'a>> {
        Box::pin(SyncFuture::new(EntityStore::count(self, query)))
    }

    fn aggregate<'a>(
        &'a self,
        query: &'a AggregateQuery,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<AggregateResult>, BackendError>> + Send + Sync + 'a>>
    {
        Box::pin(SyncFuture::new(EntityStore::aggregate(self, query)))
    }
}

// ---------------------------------------------------------------------------
// DynForgeBackend
// ---------------------------------------------------------------------------

/// Combined object-safe trait for backends that implement both
/// `SchemaBackend` and `EntityStore`.
pub trait DynForgeBackend: DynSchemaBackend + DynEntityStore {}

/// Blanket impl for any type that implements both `DynSchemaBackend` and `DynEntityStore`.
impl<T: DynSchemaBackend + DynEntityStore> DynForgeBackend for T {}

// ---------------------------------------------------------------------------
// DynAuthStore
// ---------------------------------------------------------------------------

/// Object-safe wrapper for `AuthStore`.
///
/// Same pattern as `DynSchemaBackend`/`DynEntityStore`: boxed futures for dynamic dispatch.
pub trait DynAuthStore: Send + Sync {
    /// Create a passwordless account for an external login.
    fn create_user_without_password<'a>(
        &'a self,
        _username: &'a str,
        _roles: &'a [String],
        _display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(async {
            Err(BackendError::Internal {
                message: "auth store does not support OAuth identities".into(),
            })
        })
    }

    /// Resolve a durable external identity, without matching by email.
    fn find_user_by_identity<'a>(
        &'a self,
        _identity: &'a schema_forge_backend::oauth_identity::ProviderIdentity,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>> {
        Box::pin(async {
            Err(BackendError::Internal {
                message: "auth store does not support OAuth identities".into(),
            })
        })
    }

    /// Link an external identity to an existing local account.
    fn link_identity<'a>(
        &'a self,
        _username: &'a str,
        _identity: &'a schema_forge_backend::oauth_identity::ProviderIdentity,
        _email: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(async {
            Err(BackendError::Internal {
                message: "auth store does not support OAuth identities".into(),
            })
        })
    }

    /// List the authenticated account's external identities.
    fn list_identities<'a>(
        &'a self,
        _username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Vec<schema_forge_backend::oauth_identity::ProviderIdentity>,
                        BackendError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Validate username/password credentials.
    fn validate_credentials<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>>;

    /// List all users ordered by username.
    fn list_users(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ForgeUser>, BackendError>> + Send + '_>>;

    /// Get a single user by username.
    fn get_user<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>>;

    /// Get the raw User entity row by username, including operator-defined
    /// columns (used by the IN-side principal-claim projection at login time).
    fn get_user_entity<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Entity>, BackendError>> + Send + 'a>>;

    /// Create a new user with a plaintext password (will be hashed by the implementation).
    fn create_user<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        roles: &'a [String],
        display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// Update a user's roles and display name.
    fn update_user<'a>(
        &'a self,
        username: &'a str,
        roles: &'a [String],
        display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// Toggle a user's active status.
    fn toggle_user_active<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// Count the total number of users.
    fn count_users(&self)
        -> Pin<Box<dyn Future<Output = Result<usize, BackendError>> + Send + '_>>;

    /// Atomically erase an account, returning related record counts.
    fn erase_user<'a>(
        &'a self,
        _username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<schema_forge_backend::AccountErasureCounts, BackendError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(BackendError::QueryError {
                message: "auth store does not support atomic account erasure".into(),
            })
        })
    }

    /// Delete a user by username. Idempotent.
    fn delete_user<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// Replace a user's password (plaintext; implementation hashes it).
    fn change_password<'a>(
        &'a self,
        username: &'a str,
        new_password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// Stamp the user's `last_login` field to `at`. See
    /// [`schema_forge_backend::user_store::AuthStore::record_login`].
    fn record_login<'a>(
        &'a self,
        username: &'a str,
        at: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;

    /// List the user's tenant memberships. See
    /// [`schema_forge_backend::user_store::AuthStore::list_tenant_memberships`].
    fn list_tenant_memberships<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<TenantRef>, BackendError>> + Send + 'a>>;

    /// Read scoped membership roles for signed login claims.
    fn list_tenant_roles<'a>(
        &'a self,
        _username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Vec<schema_forge_backend::user_store::TenantRole>,
                        BackendError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Grant the user a tenant membership. See
    /// [`schema_forge_backend::user_store::AuthStore::add_tenant_membership`].
    fn add_tenant_membership<'a>(
        &'a self,
        username: &'a str,
        tenant_type: &'a str,
        tenant_id: &'a str,
        role: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>>;
}

/// Blanket impl: any concrete `AuthStore` automatically implements `DynAuthStore`.
impl<T: AuthStore + 'static> DynAuthStore for T {
    fn create_user_without_password<'a>(
        &'a self,
        username: &'a str,
        roles: &'a [String],
        display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::create_user_without_password(
            self,
            username,
            roles,
            display_name,
        ))
    }

    fn find_user_by_identity<'a>(
        &'a self,
        identity: &'a schema_forge_backend::oauth_identity::ProviderIdentity,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::find_user_by_identity(self, identity))
    }

    fn link_identity<'a>(
        &'a self,
        username: &'a str,
        identity: &'a schema_forge_backend::oauth_identity::ProviderIdentity,
        email: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::link_identity(self, username, identity, email))
    }

    fn list_identities<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Vec<schema_forge_backend::oauth_identity::ProviderIdentity>,
                        BackendError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(AuthStore::list_identities(self, username))
    }

    fn validate_credentials<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::validate_credentials(self, username, password))
    }

    fn list_users(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ForgeUser>, BackendError>> + Send + '_>> {
        Box::pin(AuthStore::list_users(self))
    }

    fn get_user<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ForgeUser>, BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::get_user(self, username))
    }

    fn get_user_entity<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Entity>, BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::get_user_entity(self, username))
    }

    fn create_user<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        roles: &'a [String],
        display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::create_user(
            self,
            username,
            password,
            roles,
            display_name,
        ))
    }

    fn update_user<'a>(
        &'a self,
        username: &'a str,
        roles: &'a [String],
        display_name: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::update_user(self, username, roles, display_name))
    }

    fn toggle_user_active<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::toggle_user_active(self, username))
    }

    fn count_users(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<usize, BackendError>> + Send + '_>> {
        Box::pin(AuthStore::count_users(self))
    }

    fn erase_user<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<schema_forge_backend::AccountErasureCounts, BackendError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(AuthStore::erase_user(self, username))
    }

    fn delete_user<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::delete_user(self, username))
    }

    fn change_password<'a>(
        &'a self,
        username: &'a str,
        new_password: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::change_password(self, username, new_password))
    }

    fn record_login<'a>(
        &'a self,
        username: &'a str,
        at: DateTime<Utc>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::record_login(self, username, at))
    }

    fn list_tenant_memberships<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<TenantRef>, BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::list_tenant_memberships(self, username))
    }

    fn list_tenant_roles<'a>(
        &'a self,
        username: &'a str,
    ) -> Pin<
        Box<
            dyn Future<
                    Output = Result<
                        Vec<schema_forge_backend::user_store::TenantRole>,
                        BackendError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(AuthStore::list_tenant_roles(self, username))
    }

    fn add_tenant_membership<'a>(
        &'a self,
        username: &'a str,
        tenant_type: &'a str,
        tenant_id: &'a str,
        role: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send + 'a>> {
        Box::pin(AuthStore::add_tenant_membership(
            self,
            username,
            tenant_type,
            tenant_id,
            role,
        ))
    }
}

// ---------------------------------------------------------------------------
// SchemaRegistry
// ---------------------------------------------------------------------------

/// Thread-safe, in-memory cache of registered schema definitions.
///
/// Backed by `Arc<RwLock<HashMap<String, SchemaDefinition>>>`.
/// All mutations go through the backend first, then update the cache.
#[derive(Clone)]
pub struct SchemaRegistry {
    inner: Arc<RwLock<HashMap<String, SchemaDefinition>>>,
}

impl SchemaRegistry {
    /// Creates a new, empty `SchemaRegistry`.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Get a schema definition by name.
    pub async fn get(&self, name: &str) -> Option<SchemaDefinition> {
        let guard = self.inner.read().await;
        guard.get(name).cloned()
    }

    /// List all schema definitions in the registry.
    pub async fn list(&self) -> Vec<SchemaDefinition> {
        let guard = self.inner.read().await;
        guard.values().cloned().collect()
    }

    /// Insert or update a schema definition in the cache.
    pub async fn insert(&self, name: String, definition: SchemaDefinition) {
        let mut guard = self.inner.write().await;
        guard.insert(name, definition);
    }

    /// Remove a schema definition from the cache.
    pub async fn remove(&self, name: &str) -> Option<SchemaDefinition> {
        let mut guard = self.inner.write().await;
        guard.remove(name)
    }

    /// Load all existing schemas from the backend into the cache.
    pub async fn load_from_backend(
        &self,
        backend: &dyn DynSchemaBackend,
    ) -> Result<(), BackendError> {
        let schemas = backend.list_schema_metadata().await?;
        let mut guard = self.inner.write().await;
        guard.clear();
        for schema in schemas {
            let name = schema.name.as_str().to_string();
            guard.insert(name, schema);
        }
        Ok(())
    }
}

impl Default for SchemaRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// ForgeState
// ---------------------------------------------------------------------------

/// Shared state for SchemaForge route handlers.
///
/// Stored as an axum `Extension` and accessed via `State` in handlers.
#[derive(Clone)]
pub struct ForgeState {
    /// In-memory cache of registered schema definitions.
    pub registry: SchemaRegistry,
    /// Dynamic dispatch backend for schema and entity operations.
    pub backend: Arc<dyn DynForgeBackend>,
    /// Tenant configuration derived from `@tenant` annotations.
    /// `None` when multi-tenancy is not configured.
    pub tenant_config: Option<schema_forge_backend::tenant::TenantConfig>,
    /// Optional record-level access policy.
    /// When `Some`, entity handlers check ownership before allowing modify/delete.
    pub record_access_policy: Option<Arc<dyn schema_forge_backend::auth::RecordAccessPolicy>>,
    /// Compiled Cedar policy bundle. The single source of truth for every
    /// authorization decision the server makes.
    pub policy_store: Arc<crate::authz::PolicyStore>,
    /// Dynamic GraphQL schema, atomically swappable on schema changes.
    #[cfg(feature = "graphql")]
    pub graphql_schema: Arc<arc_swap::ArcSwap<async_graphql::dynamic::Schema>>,
    /// Auth store for user authentication and management.
    pub auth_store: Option<Arc<dyn DynAuthStore>>,
    /// Optional webhook dispatcher for outbound event notifications.
    pub webhook_dispatcher: Option<Arc<crate::webhook::WebhookDispatcher>>,
    /// Registry of S3-compatible storage backends bound to their `bucket:` name.
    /// Empty when no `[schema_forge.storage]` config is provided.
    pub storage_registry: crate::storage::StorageRegistry,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_registry_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SchemaRegistry>();
    }

    #[test]
    fn forge_state_is_clone_send_sync() {
        fn assert_clone_send_sync<T: Clone + Send + Sync>() {}
        assert_clone_send_sync::<ForgeState>();
    }

    #[tokio::test]
    async fn registry_insert_and_get() {
        let registry = SchemaRegistry::new();
        let schema = make_test_schema("Contact");
        registry.insert("Contact".to_string(), schema.clone()).await;
        let retrieved = registry.get("Contact").await;
        assert_eq!(retrieved, Some(schema));
    }

    #[tokio::test]
    async fn registry_list() {
        let registry = SchemaRegistry::new();
        registry
            .insert("Contact".to_string(), make_test_schema("Contact"))
            .await;
        registry
            .insert("Company".to_string(), make_test_schema("Company"))
            .await;
        let list = registry.list().await;
        assert_eq!(list.len(), 2);
    }

    #[tokio::test]
    async fn registry_remove() {
        let registry = SchemaRegistry::new();
        registry
            .insert("Contact".to_string(), make_test_schema("Contact"))
            .await;
        let removed = registry.remove("Contact").await;
        assert!(removed.is_some());
        assert!(registry.get("Contact").await.is_none());
    }

    #[tokio::test]
    async fn registry_get_missing_returns_none() {
        let registry = SchemaRegistry::new();
        assert!(registry.get("Missing").await.is_none());
    }

    #[tokio::test]
    async fn registry_remove_missing_returns_none() {
        let registry = SchemaRegistry::new();
        assert!(registry.remove("Missing").await.is_none());
    }

    fn make_test_schema(name: &str) -> SchemaDefinition {
        use schema_forge_core::types::{
            FieldDefinition, FieldName, FieldType, SchemaId, TextConstraints,
        };
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new(name).unwrap(),
            vec![FieldDefinition::new(
                FieldName::new("name").unwrap(),
                FieldType::Text(TextConstraints::unconstrained()),
            )],
            vec![],
        )
        .unwrap()
    }
}
