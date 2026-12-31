//! PostgreSQL implementation of the `SchemaBackend` and `EntityStore` traits.
//!
//! This is the I/O boundary: all database communication happens here.
//! Pure logic lives in `codegen`, `query`, and `value` modules.

use std::sync::Arc;

use arc_swap::ArcSwap;
use schema_forge_backend::conditional::{
    ConditionalMutationError, EntityRevision, VersionedEntity,
};
use schema_forge_backend::entity::{Entity, QueryResult};
use schema_forge_backend::error::BackendError;
use schema_forge_backend::traits::{EntityStore, SchemaBackend, SchemaChange};
use schema_forge_core::migration::MigrationStep;
use schema_forge_core::query::{AggregateQuery, AggregateResult, Query};
use schema_forge_core::types::{
    DynamicValue, EntityId, FieldType, SchemaDefinition, SchemaName, WidgetRepair,
};
use sqlx::postgres::{PgArguments, PgPool, PgPoolOptions, PgRow};
use sqlx::{Arguments, Row};

use crate::codegen::migration_step_to_sql;
use crate::query::{aggregate_to_sql, count_to_sql, query_to_sql};
use crate::value::{bind_dynamic_value, row_to_entity};

/// Postgres SQLSTATE for a unique_violation. Defined here as a constant
/// so the call sites read like prose.
const PG_UNIQUE_VIOLATION: &str = "23505";

/// Convert a write-time sqlx error into the right typed `BackendError`,
/// promoting unique-constraint violations to `BackendError::UniqueViolation`
/// so the HTTP layer can return a structured 409. Check constraints become
/// validation failures (422) with the database's actionable rejection message.
///
/// `schema` is the schema name the write targeted; the offending field is
/// recovered from the constraint name (`uq_{table}_{field}`) when present,
/// and otherwise falls back to the literal constraint identifier so the
/// client still has *something* actionable to display.
pub(crate) fn map_write_error(err: sqlx::Error, schema: &str, context: &str) -> BackendError {
    if let sqlx::Error::Database(ref db_err) = err {
        if matches!(db_err.code().as_deref(), Some("23503" | "23001")) {
            return BackendError::ForeignKeyViolation {
                schema: db_err.table().unwrap_or(schema).to_owned(),
                constraint: db_err.constraint().unwrap_or("").to_owned(),
            };
        }
        if db_err.code().as_deref() == Some("23514") {
            return BackendError::ValidationFailed {
                field: db_err.constraint().unwrap_or(schema).to_owned(),
                reason: db_err.message().to_owned(),
            };
        }
        if db_err.code().as_deref() == Some(PG_UNIQUE_VIOLATION) {
            let constraint = db_err.constraint().unwrap_or("");
            let field = extract_field_from_unique_constraint(constraint, schema)
                .unwrap_or_else(|| constraint.to_string());
            return BackendError::UniqueViolation {
                schema: schema.to_string(),
                field,
            };
        }
    }
    BackendError::QueryError {
        message: format!("{context}: {err}"),
    }
}

/// Parse the field name out of our `uq_{table}_{field}` constraint naming
/// convention. Returns `None` for any string that doesn't match — callers
/// will fall back to the raw constraint name in that case.
fn extract_field_from_unique_constraint(constraint: &str, table: &str) -> Option<String> {
    let prefix = format!("uq_{table}_");
    constraint.strip_prefix(&prefix).map(|s| s.to_string())
}

/// The schema metadata table name used to store `SchemaDefinition` records.
const SCHEMA_META_TABLE: &str = "_schema_metadata";

/// Emit a tracing warning for each legacy widget annotation repaired at
/// metadata load time. Noisy by design — operators should see every stale
/// row they need to clean up.
fn log_widget_repairs(schema: &str, repairs: Vec<WidgetRepair>) {
    for repair in repairs {
        match repair {
            WidgetRepair::Remapped { from, to } => {
                tracing::warn!(
                    schema,
                    from = %from,
                    to = %to,
                    "schema metadata: remapped legacy @widget token; rerun `schemaforge apply` to persist the fix"
                );
            }
            WidgetRepair::Dropped { token } => {
                tracing::warn!(
                    schema,
                    token = %token,
                    "schema metadata: dropped unknown @widget token; rerun `schemaforge apply` to persist the fix"
                );
            }
        }
    }
}

/// PostgreSQL backend for SchemaForge.
///
/// Wraps a `PgPool` and implements both `SchemaBackend` (DDL/metadata)
/// and `EntityStore` (CRUD/query).
///
/// Holds an in-memory cache of the `_schema_metadata` table so that the
/// hot `query()` / `count()` / `aggregate()` paths can resolve a schema
/// by id without hitting the database on every call. The cache is
/// populated lazily on first read and invalidated whenever this backend
/// mutates the metadata table (store/delete/apply_migration).
///
/// The cache is a single-writer cache: it only reflects mutations made
/// through this backend instance. External writers to `_schema_metadata`
/// are not observed — but SchemaForge is a single-writer service, so
/// this is not a concern in practice.
pub struct PgBackend {
    pool: PgPool,
    schema_cache: ArcSwap<Option<Arc<Vec<SchemaDefinition>>>>,
}

impl PgBackend {
    /// Connect to a PostgreSQL instance using a connection URL.
    ///
    /// Supports `postgres://` and `postgresql://` URL schemes.
    /// Creates a connection pool with sensible defaults.
    pub async fn connect(url: &str) -> Result<Self, BackendError> {
        Self::connect_with_max_connections(url, 10).await
    }

    /// Connect for inspection or migration planning without creating bookkeeping tables.
    ///
    /// An empty database is treated as an empty schema registry. The caller should
    /// use a database role with read-only privileges when writes must be forbidden.
    pub async fn connect_read_only(url: &str) -> Result<Self, BackendError> {
        Self::connect_without_bootstrap(url, 10).await
    }

    /// Connect with a custom maximum connection count and initialize bookkeeping.
    pub async fn connect_with_max_connections(
        url: &str,
        max_connections: u32,
    ) -> Result<Self, BackendError> {
        let backend = Self::connect_without_bootstrap(url, max_connections).await?;
        backend.ensure_metadata_table().await?;
        Ok(backend)
    }

    async fn connect_without_bootstrap(
        url: &str,
        max_connections: u32,
    ) -> Result<Self, BackendError> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(url)
            .await
            .map_err(|_| BackendError::ConnectionError {
                // Driver errors may themselves repeat credentials from malformed URLs.
                message: "failed to connect to PostgreSQL; check the database address, credentials, and server availability".into(),
            })?;
        Ok(Self::from_parts(pool))
    }

    /// Use an existing pool without executing bookkeeping DDL.
    pub fn from_pool_read_only(pool: PgPool) -> Self {
        Self::from_parts(pool)
    }

    /// Create a backend from an existing connection pool.
    pub async fn from_pool(pool: PgPool) -> Result<Self, BackendError> {
        let backend = Self::from_parts(pool);
        backend.ensure_metadata_table().await?;
        Ok(backend)
    }

    fn from_parts(pool: PgPool) -> Self {
        Self {
            pool,
            schema_cache: ArcSwap::new(Arc::new(None)),
        }
    }

    /// Repair legacy missing relation constraints and finish deferred table creation.
    /// All available tables are checked together so cycles and file order are harmless.
    async fn reconcile_relation_constraints(
        &self,
        incoming: Option<&SchemaDefinition>,
    ) -> Result<(), BackendError> {
        let finalizing = incoming.is_none();
        let mut definitions = self.fetch_schema_metadata_from_db().await?;
        if let Some(incoming) = incoming {
            definitions.retain(|definition| definition.name != incoming.name);
            definitions.push(incoming.clone());
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| BackendError::ConnectionError {
                message: error.to_string(),
            })?;
        Self::reconcile_constraints_on(&mut tx, &definitions, finalizing).await?;
        tx.commit()
            .await
            .map_err(|error| BackendError::MigrationFailed {
                step: "commit relation constraints".into(),
                reason: error.to_string(),
            })
    }

    async fn reconcile_constraints_on(
        connection: &mut sqlx::PgConnection,
        definitions: &[SchemaDefinition],
        finalizing: bool,
    ) -> Result<(), BackendError> {
        for definition in definitions {
            for field in &definition.fields {
                if let FieldType::Relation {
                    target,
                    cardinality: schema_forge_core::types::Cardinality::One,
                } = &field.field_type
                {
                    if field.is_derived() {
                        continue;
                    }
                    let table = definition.name.as_str();
                    let column = field.name.as_str();
                    // Names are validated SchemaName/FieldName values, never raw SQL input.
                    // Missing targets defer installation until that table's metadata is stored.
                    let statement = format!(
                        r#"DO $forge_fk$
                    BEGIN
                      IF {finalizing} AND to_regclass('"{target}"') IS NULL THEN
                        RAISE EXCEPTION 'relation target {target} for {table}.{column} does not exist' USING ERRCODE = 'undefined_table';
                      END IF;
                      IF to_regclass('"{table}"') IS NOT NULL AND to_regclass('"{target}"') IS NOT NULL
                         AND EXISTS (SELECT 1 FROM pg_attribute WHERE attrelid = to_regclass('"{table}"') AND attname = '{column}' AND NOT attisdropped)
                         AND NOT EXISTS (
                           SELECT 1 FROM pg_constraint c JOIN pg_attribute a ON a.attrelid = c.conrelid
                           JOIN pg_attribute referenced ON referenced.attrelid = c.confrelid
                           WHERE c.contype = 'f' AND c.conrelid = to_regclass('"{table}"')
                             AND c.confrelid = to_regclass('"{target}"') AND a.attname = '{column}'
                             AND c.conkey = ARRAY[a.attnum] AND referenced.attname = 'id'
                             AND c.confkey = ARRAY[referenced.attnum]
                         ) THEN
                        ALTER TABLE "{table}" ADD FOREIGN KEY ("{column}") REFERENCES "{target}"("id") ON DELETE RESTRICT;
                      END IF;
                    END $forge_fk$;"#
                    );
                    sqlx::query(&statement).execute(&mut *connection).await.map_err(|error| {
                        let target_missing = error
                            .as_database_error()
                            .and_then(|database| database.code())
                            .is_some_and(|code| code == "42P01");
                        let remedy = if target_missing {
                            format!("the stored schema '{table}' needs a schema named '{target}': either apply one, or correct '{table}.{column}' in your schema files and run `schemaforge apply --force` (built-in schemas such as User are created when `schemaforge serve` starts)")
                        } else {
                            "repair orphaned relation values before retrying the migration".to_string()
                        };
                        BackendError::MigrationFailed {
                            step: format!("ensure relation constraint {table}.{column} -> {target}"),
                            reason: format!("{error}; {remedy}"),
                        }
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Apply every `(name, steps, definition)` in one transaction. A missing
    /// definition removes the schema's metadata.
    async fn change_schemas(
        &self,
        changes: &[(&SchemaName, &[MigrationStep], Option<&SchemaDefinition>)],
    ) -> Result<(), BackendError> {
        let mut tx = self.pool.begin().await.map_err(schema_change_error)?;
        // Serialize administrative metadata changes while retaining transactional DDL visibility.
        sqlx::query(&format!(
            "LOCK TABLE \"{SCHEMA_META_TABLE}\" IN SHARE ROW EXCLUSIVE MODE"
        ))
        .execute(&mut *tx)
        .await
        .map_err(schema_change_error)?;
        let mut definitions = Self::fetch_metadata_on(&mut tx).await?;
        for (name, steps, definition) in changes {
            Self::change_schema_on(&mut tx, &mut definitions, name, steps, *definition).await?;
        }
        Self::reconcile_constraints_on(&mut tx, &definitions, true).await?;
        tx.commit().await.map_err(schema_change_error)?;
        self.invalidate_schema_cache();
        Ok(())
    }

    /// Change one schema and keep `definitions` equal to the stored metadata.
    async fn change_schema_on(
        connection: &mut sqlx::PgConnection,
        definitions: &mut Vec<SchemaDefinition>,
        name: &SchemaName,
        steps: &[MigrationStep],
        definition: Option<&SchemaDefinition>,
    ) -> Result<(), BackendError> {
        if let Some(definition) = definition {
            if &definition.name != name {
                return Err(BackendError::MigrationFailed {
                    step: "atomic schema change".into(),
                    reason: "schema name does not match metadata".into(),
                });
            }
            if let Some(existing) = definitions.iter().find(|schema| &schema.name == name) {
                schema_forge_core::migration::DiffEngine::validate_transition(existing, definition)
                    .map_err(|error| BackendError::MigrationFailed {
                        step: "validate schema transition".into(),
                        reason: error.to_string(),
                    })?;
            }
        }
        for step in steps {
            for statement in migration_step_to_sql(name.as_str(), step) {
                sqlx::query(&statement)
                    .execute(&mut *connection)
                    .await
                    .map_err(schema_change_error)?;
            }
        }
        if !steps.is_empty() {
            Self::invalidate_schema_revisions(connection, name).await?;
        }
        definitions.retain(|schema| &schema.name != name);
        if let Some(definition) = definition {
            Self::repair_float_columns_on(connection, definition).await?;
            let json =
                serde_json::to_value(definition).map_err(|error| BackendError::Internal {
                    message: error.to_string(),
                })?;
            sqlx::query(&format!("INSERT INTO \"{SCHEMA_META_TABLE}\" (name, definition) VALUES ($1, $2) ON CONFLICT (name) DO UPDATE SET definition = $2"))
                .bind(name.as_str()).bind(json).execute(&mut *connection).await.map_err(schema_change_error)?;
            definitions.push(definition.clone());
        } else {
            sqlx::query(&format!(
                "DELETE FROM \"{SCHEMA_META_TABLE}\" WHERE name = $1"
            ))
            .bind(name.as_str())
            .execute(&mut *connection)
            .await
            .map_err(schema_change_error)?;
        }
        Ok(())
    }

    /// Drop the cached schema metadata so the next read refetches from
    /// the database. Called from every mutation path that changes the
    /// `_schema_metadata` table.
    fn invalidate_schema_cache(&self) {
        self.schema_cache.store(Arc::new(None));
    }

    /// Get a reference to the underlying connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Ensure the `_schema_metadata` table exists.
    async fn ensure_metadata_table(&self) -> Result<(), BackendError> {
        sqlx::query(&format!(
            "CREATE TABLE IF NOT EXISTS \"{SCHEMA_META_TABLE}\" (\
                \"name\" TEXT PRIMARY KEY, \
                \"definition\" JSONB NOT NULL\
            );"
        ))
        .execute(&self.pool)
        .await
        .map_err(|e| BackendError::MigrationFailed {
            step: "create _schema_metadata table".to_string(),
            reason: e.to_string(),
        })?;
        self.ensure_revision_tables().await?;
        self.ensure_create_intents().await?;
        Ok(())
    }

    pub(crate) async fn require_membership_user(
        connection: &mut sqlx::PgConnection,
        user: &EntityId,
    ) -> Result<(), BackendError> {
        let exists = sqlx::query("SELECT id FROM \"User\" WHERE id=$1 FOR KEY SHARE")
            .bind(user.as_str())
            .fetch_optional(connection)
            .await
            .map_err(|error| map_write_error(error, "User", "verify membership user"))?;
        if exists.is_none() {
            return Err(BackendError::EntityNotFound {
                schema: "User".into(),
                entity_id: user.to_string(),
            });
        }
        Ok(())
    }

    pub(crate) async fn insert_with_revision(
        connection: &mut sqlx::PgConnection,
        entity: &Entity,
        schema: Option<&SchemaDefinition>,
    ) -> Result<schema_forge_backend::conditional::VersionedEntity, BackendError> {
        let (sql, args) = Self::build_insert(entity, schema)?;
        let row = sqlx::query_with(&sql, args)
            .persistent(false)
            .fetch_one(&mut *connection)
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "create entity"))?;
        let entity = row_to_entity(&row, &entity.schema, schema)?;
        let revision = Self::advance_revision(connection, &entity).await?;
        Ok(schema_forge_backend::conditional::VersionedEntity { entity, revision })
    }

    /// Build a parameterized INSERT statement and arguments for an entity.
    ///
    /// When `schema_def` is provided, per-column `FieldType` context is passed
    /// to `bind_dynamic_value` so array columns can be bound as native Postgres
    /// arrays (`text[]`, `bigint[]`, etc.) rather than JSONB.
    fn build_insert(
        entity: &Entity,
        schema_def: Option<&SchemaDefinition>,
    ) -> Result<(String, PgArguments), BackendError> {
        let table = entity.schema.as_str();
        let mut columns = vec!["\"id\"".to_string()];
        let mut placeholders = vec!["$1".to_string()];
        let mut args = PgArguments::default();

        args.add(entity.id.as_str())
            .map_err(|e| BackendError::Internal {
                message: format!("failed to bind id: {e}"),
            })?;

        for (i, (col, val)) in entity.fields.iter().enumerate() {
            columns.push(format!("\"{col}\""));
            placeholders.push(format!("${}", i + 2));
            let field_type = schema_def
                .and_then(|sd| sd.field(col))
                .map(|fd| &fd.field_type);
            bind_dynamic_value(&mut args, val, field_type)?;
        }

        let sql = format!(
            "INSERT INTO \"{table}\" ({}) VALUES ({}) RETURNING *;",
            columns.join(", "),
            placeholders.join(", ")
        );

        Ok((sql, args))
    }

    /// Build a parameterized UPDATE statement and arguments for an entity.
    ///
    /// When `schema_def` is provided, per-column `FieldType` context is passed
    /// to `bind_dynamic_value` so array columns can be bound as native Postgres
    /// arrays (`text[]`, `bigint[]`, etc.) rather than JSONB.
    fn build_update(
        entity: &Entity,
        schema_def: Option<&SchemaDefinition>,
    ) -> Result<(String, PgArguments), BackendError> {
        if entity.fields.is_empty() {
            return Err(BackendError::ValidationFailed {
                field: "fields".into(),
                reason: "update must contain at least one writable field".into(),
            });
        }
        let table = entity.schema.as_str();
        let mut args = PgArguments::default();

        // $1 = id
        args.add(entity.id.as_str())
            .map_err(|e| BackendError::Internal {
                message: format!("failed to bind id: {e}"),
            })?;

        let mut set_clauses = Vec::new();
        for (i, (col, val)) in entity.fields.iter().enumerate() {
            set_clauses.push(format!("\"{col}\" = ${}", i + 2));
            let field_type = schema_def
                .and_then(|sd| sd.field(col))
                .map(|fd| &fd.field_type);
            bind_dynamic_value(&mut args, val, field_type)?;
        }

        let sql = format!(
            "UPDATE \"{table}\" SET {} WHERE \"id\" = $1 RETURNING *;",
            set_clauses.join(", ")
        );

        Ok((sql, args))
    }

    /// Look up the schema definition for a query's SchemaId.
    async fn resolve_schema_for_query(
        &self,
        schema_id: &schema_forge_core::types::SchemaId,
    ) -> Result<SchemaDefinition, BackendError> {
        // Hot path: read the cached schema list (populated lazily by
        // cached_schema_list) and clone out the single matching entry.
        // Falls through to a fresh DB read on cache miss.
        let cached = self.cached_schema_list().await?;
        cached
            .iter()
            .find(|s| s.id == *schema_id)
            .cloned()
            .ok_or_else(|| BackendError::QueryError {
                message: format!("no schema found for id '{}'", schema_id.as_str()),
            })
    }

    /// Return the cached `_schema_metadata` snapshot, fetching from the
    /// database on the first call after startup or after any invalidation.
    /// The returned `Arc<Vec<...>>` can be shared cheaply across tasks.
    async fn cached_schema_list(&self) -> Result<Arc<Vec<SchemaDefinition>>, BackendError> {
        let current = self.schema_cache.load_full();
        if let Some(list) = current.as_ref() {
            return Ok(list.clone());
        }
        // Cache miss — hit the DB, build the Arc, install it, return it.
        // It's fine if two concurrent cache misses both do this; the
        // store() resolves to whichever lands last, and both callers see
        // consistent data.
        let fresh = self.fetch_schema_metadata_from_db().await?;
        let shared = Arc::new(fresh);
        self.schema_cache.store(Arc::new(Some(shared.clone())));
        Ok(shared)
    }

    async fn fetch_schema_metadata_from_db(&self) -> Result<Vec<SchemaDefinition>, BackendError> {
        let mut connection =
            self.pool
                .acquire()
                .await
                .map_err(|e| BackendError::ConnectionError {
                    message: e.to_string(),
                })?;
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('_schema_metadata') IS NOT NULL")
            .fetch_one(&mut *connection)
            .await
            .map_err(|error| BackendError::QueryError {
                message: format!("failed to inspect schema registry: {error}"),
            })?;
        if !exists {
            return Ok(Vec::new());
        }
        Self::fetch_metadata_on(&mut connection).await
    }

    async fn fetch_metadata_on(
        connection: &mut sqlx::PgConnection,
    ) -> Result<Vec<SchemaDefinition>, BackendError> {
        let rows: Vec<PgRow> = sqlx::query(&format!(
            "SELECT \"definition\" FROM \"{SCHEMA_META_TABLE}\";"
        ))
        .fetch_all(&mut *connection)
        .await
        .map_err(|e| BackendError::QueryError {
            message: format!("failed to list schema metadata: {e}"),
        })?;

        let mut definitions = Vec::new();
        for row in &rows {
            let mut json: serde_json::Value =
                row.try_get("definition")
                    .map_err(|e| BackendError::Internal {
                        message: format!("failed to read definition column: {e}"),
                    })?;
            let schema_label = json
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("<unknown>")
                .to_string();
            log_widget_repairs(
                &schema_label,
                schema_forge_core::types::sanitize_schema_metadata_json(&mut json),
            );
            let definition: SchemaDefinition =
                serde_json::from_value(json).map_err(|e| BackendError::Internal {
                    message: format!("failed to deserialize schema metadata: {e}"),
                })?;
            definitions.push(definition);
        }

        Ok(definitions)
    }

    /// Bind compiled query parameters into PgArguments.
    ///
    /// Compiled query parameters are positional and not tied to a specific
    /// column, so array parameters fall back to JSONB binding. This is
    /// acceptable today because compiled query WHERE-clause predicates do not
    /// currently bind array literals; native-array binding is only needed for
    /// column writes (INSERT/UPDATE), which go through `build_insert` /
    /// `build_update` with schema context.
    /// Re-type legacy `NUMERIC` columns produced by early Postgres codegen
    /// back to `DOUBLE PRECISION` for any `Float` field in `definition`.
    ///
    /// Introspects `information_schema.columns` for the schema's table and
    /// issues `ALTER TABLE ... ALTER COLUMN ... TYPE DOUBLE PRECISION
    /// USING "col"::double precision` for each Float column whose live
    /// type is `numeric`. Columns that don't exist yet (the table may be
    /// created by the subsequent migration), or that already live in
    /// `double precision`, are skipped. See GH #37.
    async fn repair_float_columns(
        &self,
        definition: &SchemaDefinition,
    ) -> Result<(), BackendError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, definition.name.as_str(), "begin float repair"))?;
        Self::repair_float_columns_on(&mut tx, definition).await?;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, definition.name.as_str(), "commit float repair"))
    }

    async fn repair_float_columns_on(
        connection: &mut sqlx::PgConnection,
        definition: &SchemaDefinition,
    ) -> Result<(), BackendError> {
        let float_columns: Vec<&str> = definition
            .fields
            .iter()
            .filter(|f| matches!(f.field_type, FieldType::Float(_)))
            .map(|f| f.name.as_str())
            .collect();
        if float_columns.is_empty() {
            return Ok(());
        }

        let table = definition.name.as_str();
        // Pull every column's live data_type for this table in a single
        // round-trip, then filter in Rust. Using a plain scalar comparison
        // avoids threading a text[] parameter through sqlx.
        let rows = sqlx::query(
            "SELECT column_name, data_type \
             FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1;",
        )
        .bind(table)
        .fetch_all(&mut *connection)
        .await
        .map_err(|e| BackendError::QueryError {
            message: format!("failed to introspect columns for '{table}': {e}"),
        })?;

        for row in rows {
            let col: String = row
                .try_get("column_name")
                .map_err(|e| BackendError::Internal {
                    message: format!("failed to read column_name: {e}"),
                })?;
            if !float_columns.contains(&col.as_str()) {
                continue;
            }
            let data_type: String =
                row.try_get("data_type")
                    .map_err(|e| BackendError::Internal {
                        message: format!("failed to read data_type: {e}"),
                    })?;
            if data_type != "numeric" {
                continue;
            }
            tracing::warn!(
                schema = table,
                column = %col,
                "repairing legacy NUMERIC column to DOUBLE PRECISION (GH #37)"
            );
            let alter = format!(
                "ALTER TABLE \"{table}\" ALTER COLUMN \"{col}\" TYPE DOUBLE PRECISION USING \"{col}\"::double precision;"
            );
            sqlx::query(&alter)
                .execute(&mut *connection)
                .await
                .map_err(|e| BackendError::MigrationFailed {
                    step: format!("repair_float_column({table}.{col})"),
                    reason: e.to_string(),
                })?;
            Self::invalidate_schema_revisions(connection, &definition.name).await?;
        }

        Ok(())
    }

    fn bind_params(params: &[DynamicValue]) -> Result<PgArguments, BackendError> {
        let mut args = PgArguments::default();
        for param in params {
            bind_dynamic_value(&mut args, param, None)?;
        }
        Ok(args)
    }
}

fn schema_change_error(error: sqlx::Error) -> BackendError {
    BackendError::MigrationFailed {
        step: "atomic schema change".into(),
        reason: error.to_string(),
    }
}

impl SchemaBackend for PgBackend {
    async fn apply_schema_change(
        &self,
        name: &SchemaName,
        steps: &[MigrationStep],
        definition: Option<&SchemaDefinition>,
    ) -> Result<(), BackendError> {
        self.change_schemas(&[(name, steps, definition)]).await
    }

    fn supports_schema_batches(&self) -> bool {
        true
    }

    async fn apply_schema_batch(&self, changes: &[SchemaChange]) -> Result<(), BackendError> {
        let changes: Vec<_> = changes
            .iter()
            .map(|change| {
                (
                    &change.definition.name,
                    change.steps.as_slice(),
                    Some(&change.definition),
                )
            })
            .collect();
        self.change_schemas(&changes).await
    }

    async fn finalize_schema_migrations(&self) -> Result<(), BackendError> {
        self.reconcile_relation_constraints(None).await
    }

    fn supports_record_revisions(&self) -> bool {
        true
    }
    async fn prepare_record_revisions(&self, schema: &SchemaName) -> Result<(), BackendError> {
        self.prepare_revisions(schema).await
    }

    async fn apply_migration(
        &self,
        schema_name: &SchemaName,
        steps: &[MigrationStep],
    ) -> Result<(), BackendError> {
        let table = schema_name.as_str();

        // Execute all steps in a transaction for atomicity
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| BackendError::ConnectionError {
                message: format!("failed to begin transaction: {e}"),
            })?;

        for step in steps {
            let statements = migration_step_to_sql(table, step);
            for stmt in &statements {
                sqlx::query(stmt).execute(&mut *tx).await.map_err(|e| {
                    BackendError::MigrationFailed {
                        step: step.to_string(),
                        reason: e.to_string(),
                    }
                })?;
            }
        }

        if !steps.is_empty() {
            Self::invalidate_schema_revisions(&mut tx, schema_name).await?;
        }

        tx.commit()
            .await
            .map_err(|e| BackendError::MigrationFailed {
                step: "commit transaction".to_string(),
                reason: e.to_string(),
            })?;

        // Migrations rewrite entity-table DDL; they don't directly touch
        // `_schema_metadata`, but the schema metadata usually gets
        // store()'d right after. Drop the cache now so the next reader
        // sees fresh data even if only a migration ran.
        self.invalidate_schema_cache();

        Ok(())
    }

    async fn store_schema_metadata(
        &self,
        definition: &SchemaDefinition,
    ) -> Result<(), BackendError> {
        // Legacy repair: early builds of the Postgres codegen emitted
        // `NUMERIC(p,0)` for `float(precision: N)` fields. The current read
        // path decodes these columns as `FLOAT8`, which sqlx refuses to do
        // against NUMERIC, 500'ing every GET/PUT on rows with a written
        // float value. Detect and silently re-type any such columns to
        // DOUBLE PRECISION whenever the schema is (re)stored — this is
        // the canonical "schema is authoritative" checkpoint. See GH #37.
        if let Some(existing) = self.load_schema_metadata(&definition.name).await? {
            schema_forge_core::migration::DiffEngine::validate_transition(&existing, definition)
                .map_err(|error| BackendError::MigrationFailed {
                    step: "validate schema transition".into(),
                    reason: error.to_string(),
                })?;
        }
        self.repair_float_columns(definition).await?;
        self.reconcile_relation_constraints(Some(definition))
            .await?;

        let json = serde_json::to_value(definition).map_err(|e| BackendError::Internal {
            message: format!("failed to serialize schema metadata: {e}"),
        })?;

        let name = definition.name.as_str();
        sqlx::query(&format!(
            "INSERT INTO \"{SCHEMA_META_TABLE}\" (\"name\", \"definition\") \
             VALUES ($1, $2) \
             ON CONFLICT (\"name\") DO UPDATE SET \"definition\" = $2;"
        ))
        .bind(name)
        .bind(&json)
        .execute(&self.pool)
        .await
        .map_err(|e| BackendError::QueryError {
            message: format!("failed to store schema metadata: {e}"),
        })?;

        self.invalidate_schema_cache();

        Ok(())
    }

    async fn load_schema_metadata(
        &self,
        name: &SchemaName,
    ) -> Result<Option<SchemaDefinition>, BackendError> {
        let name_str = name.as_str();
        let row: Option<PgRow> = match sqlx::query(&format!(
            "SELECT \"definition\" FROM \"{SCHEMA_META_TABLE}\" WHERE \"name\" = $1;"
        ))
        .bind(name_str)
        .fetch_optional(&self.pool)
        .await
        {
            Ok(row) => row,
            Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42P01") => None,
            Err(error) => {
                return Err(BackendError::QueryError {
                    message: format!("failed to load schema metadata: {error}"),
                });
            }
        };

        match row {
            None => Ok(None),
            Some(row) => {
                let mut json: serde_json::Value =
                    row.try_get("definition")
                        .map_err(|e| BackendError::Internal {
                            message: format!("failed to read definition column: {e}"),
                        })?;
                log_widget_repairs(
                    name_str,
                    schema_forge_core::types::sanitize_schema_metadata_json(&mut json),
                );
                let definition: SchemaDefinition =
                    serde_json::from_value(json).map_err(|e| BackendError::Internal {
                        message: format!("failed to deserialize schema metadata: {e}"),
                    })?;
                Ok(Some(definition))
            }
        }
    }

    async fn list_schema_metadata(&self) -> Result<Vec<SchemaDefinition>, BackendError> {
        // Reads go through the in-memory cache. The trait returns an owned
        // Vec, so we clone the cached Arc<Vec> contents once here; hot paths
        // that can tolerate a shared Arc should call `cached_schema_list`
        // directly to avoid this copy.
        let cached = self.cached_schema_list().await?;
        Ok((*cached).clone())
    }
}

impl EntityStore for PgBackend {
    async fn transition_invitation(
        &self,
        transition: &schema_forge_backend::InvitationTransition,
    ) -> Result<bool, BackendError> {
        transition.validate()?;
        let schema =
            SchemaName::new("ForgeInvitation").map_err(|error| BackendError::Internal {
                message: error.to_string(),
            })?;
        let definition = self.load_schema_metadata(&schema).await?;
        let mut query =
            sqlx::QueryBuilder::<sqlx::Postgres>::new("UPDATE \"ForgeInvitation\" SET status = ");
        query.push_bind(transition.status.as_str());
        if transition.status == schema_forge_backend::InviteStatus::Consumed {
            query
                .push(", consumed_at = ")
                .push_bind(transition.at.to_rfc3339());
        }
        query
            .push(" WHERE id = ")
            .push_bind(transition.id.as_str())
            .push(" AND status = 'pending'");
        if let Some(expiry) = &transition.expected_expires_at {
            query.push(" AND expires_at = ").push_bind(expiry);
        }
        query.push(" RETURNING *");
        let mut tx = self.pool.begin().await.map_err(|error| {
            map_write_error(error, "ForgeInvitation", "begin invitation transition")
        })?;
        let row = query
            .build()
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| map_write_error(error, "ForgeInvitation", "transition invitation"))?;
        if let Some(row) = &row {
            let entity = row_to_entity(row, &schema, definition.as_ref())?;
            Self::advance_revision(&mut tx, &entity).await?;
        }
        tx.commit().await.map_err(|error| {
            map_write_error(error, "ForgeInvitation", "commit invitation transition")
        })?;
        Ok(row.is_some())
    }

    async fn prune_invitations(
        &self,
        candidates: &[schema_forge_backend::invite_store::InvitationPruneCandidate],
    ) -> Result<u64, BackendError> {
        if candidates.is_empty() {
            return Ok(0);
        }
        let mut query =
            sqlx::QueryBuilder::<sqlx::Postgres>::new("DELETE FROM \"ForgeInvitation\" WHERE ");
        for (index, candidate) in candidates.iter().enumerate() {
            if index != 0 {
                query.push(" OR ");
            }
            query
                .push("(id = ")
                .push_bind(candidate.id().as_str())
                .push(" AND status = ")
                .push_bind(candidate.status().as_str())
                .push(" AND ")
                .push(candidate.timestamp_field())
                .push(" = ")
                .push_bind(candidate.timestamp())
                .push(")");
        }
        query.push(" RETURNING id");
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, "ForgeInvitation", "begin retention sweep"))?;
        let ids: Vec<(String,)> = query
            .build_query_as()
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| map_write_error(e, "ForgeInvitation", "prune invitations"))?;
        let schema = SchemaName::new("ForgeInvitation").map_err(|e| BackendError::Internal {
            message: e.to_string(),
        })?;
        for (id,) in &ids {
            let id = EntityId::parse(id).map_err(|e| BackendError::Internal {
                message: e.to_string(),
            })?;
            Self::remove_revision(&mut tx, &schema, &id).await?;
        }
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, "ForgeInvitation", "commit retention sweep"))?;
        Ok(ids.len() as u64)
    }

    async fn erase_account(
        &self,
        user: &EntityId,
    ) -> Result<schema_forge_backend::AccountErasureCounts, BackendError> {
        self.erase_account_transaction(user).await
    }
    async fn delete_invitations_by_email(&self, email: &str) -> Result<u64, BackendError> {
        self.delete_invitation_email(email).await
    }

    async fn create_intent(
        &self,
        request: &schema_forge_backend::create_intent::CreateIntentRequest,
    ) -> Result<
        schema_forge_backend::create_intent::CreateIntentReceipt,
        schema_forge_backend::create_intent::CreateIntentError,
    > {
        self.process_create_intent(request).await
    }

    async fn create_intent_with_membership(
        &self,
        request: &schema_forge_backend::create_intent::CreateIntentRequest,
        membership: &Entity,
    ) -> Result<
        schema_forge_backend::create_intent::CreateIntentReceipt,
        schema_forge_backend::create_intent::CreateIntentError,
    > {
        self.process_create_intent_with_membership(request, Some(membership))
            .await
    }

    async fn create_with_membership(
        &self,
        entity: &Entity,
        membership: &Entity,
    ) -> Result<Entity, BackendError> {
        let user =
            schema_forge_backend::onboarding::validate_creator_membership(entity, membership)?;
        let schema = self.load_schema_metadata(&entity.schema).await?;
        let membership_schema = self.load_schema_metadata(&membership.schema).await?;
        let mut tx = self.pool.begin().await.map_err(|error| {
            map_write_error(error, entity.schema.as_str(), "begin creator membership")
        })?;
        Self::require_membership_user(&mut tx, user).await?;
        let created = Self::insert_with_revision(&mut tx, entity, schema.as_ref())
            .await?
            .entity;
        Self::insert_with_revision(&mut tx, membership, membership_schema.as_ref()).await?;
        tx.commit().await.map_err(|error| {
            map_write_error(error, entity.schema.as_str(), "commit creator membership")
        })?;
        Ok(created)
    }

    async fn create(&self, entity: &Entity) -> Result<Entity, BackendError> {
        let schema_def = self.load_schema_metadata(&entity.schema).await?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "begin create"))?;
        let created = Self::insert_with_revision(&mut tx, entity, schema_def.as_ref())
            .await?
            .entity;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "commit create"))?;
        Ok(created)
    }

    async fn get(&self, schema: &SchemaName, id: &EntityId) -> Result<Entity, BackendError> {
        let schema_def = self.load_schema_metadata(schema).await?;
        let table = schema.as_str();
        let sql = format!("SELECT * FROM \"{table}\" WHERE \"id\" = $1;");

        let row: Option<PgRow> = sqlx::query(&sql)
            .persistent(false)
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| BackendError::QueryError {
                message: format!("failed to get entity: {e}"),
            })?;

        match row {
            None => Err(BackendError::EntityNotFound {
                schema: table.to_string(),
                entity_id: id.as_str().to_string(),
            }),
            Some(row) => row_to_entity(&row, schema, schema_def.as_ref()),
        }
    }

    async fn update(&self, entity: &Entity) -> Result<Entity, BackendError> {
        let schema_def = self.load_schema_metadata(&entity.schema).await?;
        let (sql, args) = Self::build_update(entity, schema_def.as_ref())?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "begin update"))?;
        let row = sqlx::query_with(&sql, args)
            .persistent(false)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "failed to update entity"))?
            .ok_or_else(|| BackendError::EntityNotFound {
                schema: entity.schema.to_string(),
                entity_id: entity.id.to_string(),
            })?;
        let updated = row_to_entity(&row, &entity.schema, schema_def.as_ref())?;
        Self::advance_revision(&mut tx, &updated).await?;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "commit update"))?;
        Ok(updated)
    }

    async fn update_field_if_matches(
        &self,
        schema: &SchemaName,
        id: &EntityId,
        field: &schema_forge_core::types::FieldName,
        expected: &DynamicValue,
        value: &DynamicValue,
    ) -> Result<bool, BackendError> {
        let definition = self.load_schema_metadata(schema).await?;
        let field_type = definition
            .as_ref()
            .and_then(|schema| schema.field(field.as_str()))
            .map(|field| &field.field_type);
        let mut args = PgArguments::default();
        args.add(id.as_str())
            .map_err(|error| BackendError::Internal {
                message: error.to_string(),
            })?;
        bind_dynamic_value(&mut args, expected, field_type)?;
        bind_dynamic_value(&mut args, value, field_type)?;
        let sql = format!("UPDATE \"{schema}\" SET \"{field}\" = $3 WHERE \"id\" = $1 AND \"{field}\" IS NOT DISTINCT FROM $2 RETURNING *;");
        let mut tx = self.pool.begin().await.map_err(|error| {
            map_write_error(error, schema.as_str(), "begin atomic field update")
        })?;
        let row = sqlx::query_with(&sql, args)
            .persistent(false)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| {
                map_write_error(error, schema.as_str(), "conditionally update field")
            })?;
        if let Some(row) = &row {
            let updated = row_to_entity(row, schema, definition.as_ref())?;
            Self::advance_revision(&mut tx, &updated).await?;
        }
        tx.commit().await.map_err(|error| {
            map_write_error(error, schema.as_str(), "commit conditional field update")
        })?;
        Ok(row.is_some())
    }

    async fn delete(&self, schema: &SchemaName, id: &EntityId) -> Result<(), BackendError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, schema.as_str(), "begin delete"))?;
        let deleted = sqlx::query(&format!(
            "DELETE FROM \"{}\" WHERE id = $1",
            schema.as_str()
        ))
        .bind(id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| map_write_error(e, schema.as_str(), "failed to delete entity"))?;
        if deleted.rows_affected() == 0 {
            return Err(BackendError::EntityNotFound {
                schema: schema.to_string(),
                entity_id: id.to_string(),
            });
        }
        Self::remove_revision(&mut tx, schema, id).await?;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, schema.as_str(), "commit delete"))
    }

    async fn get_versioned(
        &self,
        schema: &SchemaName,
        id: &EntityId,
    ) -> Result<VersionedEntity, ConditionalMutationError> {
        self.check_revision_readiness(schema).await?;
        let definition = self.load_schema_metadata(schema).await?;
        self.read_versioned(schema, id, definition.as_ref()).await
    }

    async fn update_if(
        &self,
        entity: &Entity,
        expected: &EntityRevision,
    ) -> Result<VersionedEntity, ConditionalMutationError> {
        let definition = self.load_schema_metadata(&entity.schema).await?;
        let mut tx =
            self.pool.begin().await.map_err(|e| {
                map_write_error(e, entity.schema.as_str(), "begin conditional update")
            })?;
        Self::lock_expected(&mut tx, &entity.schema, &entity.id, expected).await?;
        // Equal-value patches must still reach the guarded database transaction.
        let row = if entity.fields.is_empty() {
            sqlx::query(&format!(
                "SELECT * FROM \"{}\" WHERE id = $1",
                entity.schema.as_str()
            ))
            .persistent(false)
            .bind(entity.id.as_str())
            .fetch_one(&mut *tx)
            .await
        } else {
            let (sql, args) = Self::build_update(entity, definition.as_ref())?;
            sqlx::query_with(&sql, args)
                .persistent(false)
                .fetch_one(&mut *tx)
                .await
        }
        .map_err(|e| map_write_error(e, entity.schema.as_str(), "conditional update"))?;
        let updated = row_to_entity(&row, &entity.schema, definition.as_ref())?;
        let revision = Self::advance_revision(&mut tx, &updated).await?;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, entity.schema.as_str(), "commit conditional update"))?;
        Ok(VersionedEntity {
            entity: updated,
            revision,
        })
    }

    async fn delete_if(
        &self,
        schema: &SchemaName,
        id: &EntityId,
        expected: &EntityRevision,
    ) -> Result<(), ConditionalMutationError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| map_write_error(e, schema.as_str(), "begin conditional delete"))?;
        Self::lock_expected(&mut tx, schema, id, expected).await?;
        sqlx::query(&format!(
            "DELETE FROM \"{}\" WHERE id = $1",
            schema.as_str()
        ))
        .bind(id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(|e| map_write_error(e, schema.as_str(), "conditional delete"))?;
        Self::remove_revision(&mut tx, schema, id).await?;
        tx.commit()
            .await
            .map_err(|e| map_write_error(e, schema.as_str(), "commit conditional delete"))?;
        Ok(())
    }

    async fn query(&self, query: &Query) -> Result<QueryResult, BackendError> {
        let schema_def = self.resolve_schema_for_query(&query.schema).await?;
        let table = schema_def.name.as_str();
        let compiled = query_to_sql(query, table);
        let args = Self::bind_params(&compiled.params)?;

        // When `include_total` is set, compute the SELECT and the COUNT(*)
        // in parallel on two pool connections instead of sequentially.
        // Each sqlx round-trip costs ~2 * network RTT (Parse/Execute), so
        // running them concurrently halves wall-clock DB time for list
        // endpoints that need a `total_count`.
        let main_fut = sqlx::query_with(&compiled.sql, args)
            .persistent(false)
            .fetch_all(&self.pool);

        let rows: Vec<PgRow> = if query.include_total {
            let count_compiled = count_to_sql(query, table);
            let count_args = Self::bind_params(&count_compiled.params)?;
            let count_fut = sqlx::query_with(&count_compiled.sql, count_args).fetch_one(&self.pool);

            let (rows_res, count_res) = tokio::join!(main_fut, count_fut);
            let rows = rows_res.map_err(|e| BackendError::QueryError {
                message: format!("failed to execute query: {e}"),
            })?;
            let count_row = count_res.map_err(|e| BackendError::QueryError {
                message: format!("failed to execute count query: {e}"),
            })?;
            let total: i64 = count_row
                .try_get("count")
                .map_err(|e| BackendError::Internal {
                    message: format!("failed to read count: {e}"),
                })?;
            let schema_name = schema_def.name.clone();
            let mut entities = Vec::new();
            for row in &rows {
                entities.push(row_to_entity(row, &schema_name, Some(&schema_def))?);
            }
            return Ok(QueryResult::new(entities, Some(total as usize)));
        } else {
            main_fut.await.map_err(|e| BackendError::QueryError {
                message: format!("failed to execute query: {e}"),
            })?
        };

        let schema_name = schema_def.name.clone();
        let mut entities = Vec::new();
        for row in &rows {
            entities.push(row_to_entity(row, &schema_name, Some(&schema_def))?);
        }
        Ok(QueryResult::new(entities, None))
    }

    async fn query_cedar_compatible(
        &self,
        expected_schema: &SchemaDefinition,
        query: &Query,
        scope: &schema_forge_backend::auth::CedarReadScope,
    ) -> Result<Option<QueryResult>, BackendError> {
        crate::cedar_read::query_compatible(self.pool(), expected_schema, query, scope).await
    }

    async fn count(&self, query: &Query) -> Result<usize, BackendError> {
        let schema_def = self.resolve_schema_for_query(&query.schema).await?;
        let table = schema_def.name.as_str();
        let compiled = count_to_sql(query, table);
        let args = Self::bind_params(&compiled.params)?;

        let row: PgRow = sqlx::query_with(&compiled.sql, args)
            .persistent(false)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| BackendError::QueryError {
                message: format!("failed to execute count query: {e}"),
            })?;

        let count: i64 = row.try_get("count").map_err(|e| BackendError::Internal {
            message: format!("failed to read count: {e}"),
        })?;

        Ok(count as usize)
    }

    async fn aggregate(
        &self,
        query: &AggregateQuery,
    ) -> Result<Vec<AggregateResult>, BackendError> {
        let schema_def = self.resolve_schema_for_query(&query.schema).await?;
        let table = schema_def.name.as_str();
        let compiled = aggregate_to_sql(query, table);
        let args = Self::bind_params(&compiled.params)?;

        let row: Option<PgRow> = sqlx::query_with(&compiled.sql, args)
            .persistent(false)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| BackendError::QueryError {
                message: format!("failed to execute aggregate query: {e}"),
            })?;

        let mut results = Vec::with_capacity(query.ops.len());
        match row {
            Some(row) => {
                for (i, op) in query.ops.iter().enumerate() {
                    let key = format!("agg_{i}");
                    let value: f64 = row
                        .try_get::<f64, _>(key.as_str())
                        .or_else(|_| row.try_get::<i64, _>(key.as_str()).map(|v| v as f64))
                        .unwrap_or(0.0);
                    results.push(AggregateResult {
                        op: op.clone(),
                        value,
                    });
                }
            }
            None => {
                for op in &query.ops {
                    results.push(AggregateResult {
                        op: op.clone(),
                        value: 0.0,
                    });
                }
            }
        }

        Ok(results)
    }
}

#[cfg(test)]
mod unique_constraint_tests {
    use super::extract_field_from_unique_constraint;

    #[test]
    fn extracts_field_from_well_formed_constraint() {
        assert_eq!(
            extract_field_from_unique_constraint("uq_Contact_email", "Contact"),
            Some("email".to_string())
        );
    }

    #[test]
    fn returns_none_for_unknown_naming_pattern() {
        assert_eq!(
            extract_field_from_unique_constraint("some_other_idx", "Contact"),
            None
        );
    }

    #[test]
    fn returns_none_when_table_does_not_match() {
        // Defensive: we use the constraint only when its `uq_{table}_` prefix
        // matches the table we just wrote to. A mismatched prefix points at
        // a constraint from a different table, so we cannot trust the suffix
        // as a field name.
        assert_eq!(
            extract_field_from_unique_constraint("uq_OtherTable_email", "Contact"),
            None
        );
    }
}

#[cfg(test)]
mod write_error_tests {
    use super::map_write_error;
    use schema_forge_backend::error::BackendError;

    #[test]
    fn transport_failures_are_not_reclassified_as_validation() {
        assert!(matches!(
            map_write_error(sqlx::Error::PoolTimedOut, "World", "save"),
            BackendError::QueryError { .. }
        ));
    }

    #[tokio::test]
    #[ignore = "requires SCHEMAFORGE_TEST_POSTGRES_URL with a disposable PostgreSQL database"]
    async fn native_check_violations_preserve_named_constraint_or_schema_and_reason() {
        let url =
            std::env::var("SCHEMAFORGE_TEST_POSTGRES_URL").expect("test PostgreSQL URL required");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        for (sql,field) in [
            ("DO $$ BEGIN RAISE EXCEPTION 'Organization storage is full. Remove unneeded data before saving.' USING ERRCODE='23514', CONSTRAINT='organization_payload_bytes'; END $$", "organization_payload_bytes"),
            ("DO $$ BEGIN RAISE EXCEPTION 'Organization storage is full. Remove unneeded data before saving.' USING ERRCODE='23514'; END $$", "World"),
        ] {
            let error=sqlx::query(sql).execute(&pool).await.unwrap_err();
            match map_write_error(error,"World","save") {
                BackendError::ValidationFailed {field:actual,reason} => {
                    assert_eq!(actual,field);
                    assert_eq!(reason,"Organization storage is full. Remove unneeded data before saving.");
                }
                other => panic!("expected validation failure, received {other:?}"),
            }
        }
        pool.close().await;
    }
}
