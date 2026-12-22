//! SQLite implementation of `SchemaBackend` and `EntityStore`.
//!
//! Wraps [`SqliteEngine`] with an in-memory `ArcSwap` schema metadata cache and
//! provides full feature parity with `PgBackend`: atomic transactional DDL via
//! coalesced 12-step shadow-table rebuilds, deferred/cyclic foreign-key
//! reconciliation, record revisions (`record-revision-v1`), durable create
//! reconciliation (`create-intent-v1`), atomic account erasure, invitation
//! transitions/pruning, and WAL-snapshot-certified Cedar read pushdown.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::Utc;
use schema_forge_backend::conditional::{
    ConditionalMutationError, EntityRevision, VersionedEntity,
};
use schema_forge_backend::entity::{Entity, QueryResult};
use schema_forge_backend::error::BackendError;
use schema_forge_backend::traits::{EntityStore, SchemaBackend};
use schema_forge_core::migration::{DiffEngine, MigrationStep};
use schema_forge_core::query::{AggregateQuery, AggregateResult, Query};
use schema_forge_core::types::{
    DynamicValue, EntityId, FieldName, SchemaDefinition, SchemaId, SchemaName, WidgetRepair,
};
use sqlx::sqlite::{SqliteArguments, SqliteRow};
use sqlx::{Arguments, Encode, Row, Sqlite, SqliteConnection, Type};

use crate::ddl::{quote_ident, TablePlan, TableSpec};
use crate::engine::{finish_write, SqliteEngine};
use crate::error::{map_migration_error, map_query_error, map_write_error};
use crate::query::{aggregate_to_sql, count_to_sql, query_to_sql};
use crate::rebuild::{
    ensure_no_table_name_collision, execute_table_plan, hydrate_live_table_spec,
    list_table_foreign_keys, needs_fk_reconciliation, reconcile_relation_constraints_on,
    table_exists,
};
use crate::value::{
    bind_dynamic_value, bind_sql_values, canonical_json_string, format_datetime, row_to_entity,
};

/// Schema metadata table name storing serialized `SchemaDefinition` records.
pub(crate) const SCHEMA_META_TABLE: &str = "_schema_metadata";

fn bind_arg<T>(args: &mut SqliteArguments<'static>, value: T) -> Result<(), BackendError>
where
    T: Encode<'static, Sqlite> + Type<Sqlite> + 'static,
{
    args.add(value).map_err(|e| BackendError::Internal {
        message: format!("failed to bind SQLite parameter: {e}"),
    })
}

/// Execute a compiled `COUNT(*)` query on an active SQLite connection/transaction.
pub(crate) async fn count_on(
    conn: &mut SqliteConnection,
    query: &Query,
    table: &str,
    schema: Option<&SchemaDefinition>,
) -> Result<usize, BackendError> {
    let compiled = count_to_sql(query, table, schema)?;
    let args = bind_sql_values(&compiled.params)?;
    let count: i64 = sqlx::query_scalar_with(&compiled.sql, args)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| map_query_error(e, "failed to execute count query"))?;
    usize::try_from(count).map_err(|e| BackendError::Internal {
        message: format!("count out of range: {e}"),
    })
}

fn log_widget_repairs(schema: &str, repairs: Vec<WidgetRepair>) {
    for repair in repairs {
        match repair {
            WidgetRepair::Remapped { from, to } => tracing::warn!(
                schema,
                from = %from,
                to = %to,
                "schema metadata: remapped legacy @widget token; rerun `schemaforge apply` to persist the fix"
            ),
            WidgetRepair::Dropped { token } => tracing::warn!(
                schema,
                token = %token,
                "schema metadata: dropped unknown @widget token; rerun `schemaforge apply` to persist the fix"
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum SchemaOp<'a> {
    ApplyChange {
        name: &'a SchemaName,
        steps: &'a [MigrationStep],
        definition: Option<&'a SchemaDefinition>,
        finalizing: bool,
    },
    Finalize,
    Migrate {
        name: &'a SchemaName,
        steps: &'a [MigrationStep],
    },
    StoreMetadata(&'a SchemaDefinition),
}

#[derive(Debug)]
struct CachedSchemas {
    generation: u64,
    by_name: HashMap<String, (String, SchemaDefinition)>,
    id_to_name: HashMap<SchemaId, String>,
}

/// First-class SQLite backend for SchemaForge.
#[derive(Clone, Debug)]
pub struct SqliteBackend {
    engine: SqliteEngine,
    schema_cache: Arc<ArcSwap<Option<CachedSchemas>>>,
    cache_gen: Arc<AtomicU64>,
}

impl SqliteBackend {
    /// Connect to a SQLite database (file or `:memory:`) and initialize
    /// bookkeeping tables (`_schema_metadata`, revisions, create intents).
    pub async fn connect(url: &str) -> Result<Self, BackendError> {
        Self::init_writable(SqliteEngine::connect(url).await?).await
    }

    /// Connect for read-only inspection or migration planning without creating
    /// files or bookkeeping tables.
    pub async fn connect_read_only(url: &str) -> Result<Self, BackendError> {
        Ok(Self::from_engine(
            SqliteEngine::connect_read_only(url).await?,
        ))
    }

    /// Connect to an isolated, non-evicting in-memory SQLite database and
    /// initialize bookkeeping tables.
    pub async fn connect_in_memory() -> Result<Self, BackendError> {
        Self::init_writable(SqliteEngine::connect_in_memory().await?).await
    }

    async fn init_writable(engine: SqliteEngine) -> Result<Self, BackendError> {
        let backend = Self::from_engine(engine);
        if !backend.engine.is_read_only() {
            backend.ensure_bookkeeping_tables().await?;
        }
        Ok(backend)
    }

    pub(crate) fn from_engine(engine: SqliteEngine) -> Self {
        Self {
            engine,
            schema_cache: Arc::new(ArcSwap::from_pointee(None)),
            cache_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Borrow the underlying [`SqliteEngine`] (shared by `SqliteTokenRevocation`
    /// and integration tests so every writer shares one serialization mutex).
    pub fn engine(&self) -> &SqliteEngine {
        &self.engine
    }

    /// Gracefully close underlying SQLite pools.
    pub async fn close(&self) {
        self.engine.close().await;
    }

    fn invalidate_schema_cache(&self) {
        // Bump generation before clearing so any in-flight reader from an older
        // generation cannot pin stale schema definitions into the cache.
        self.cache_gen.fetch_add(1, Ordering::AcqRel);
        self.schema_cache.store(Arc::new(None));
    }

    async fn ensure_bookkeeping_tables(&self) -> Result<(), BackendError> {
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            sqlx::query(
                "CREATE TABLE IF NOT EXISTS \"_schema_metadata\" (\
                    \"name\" TEXT PRIMARY KEY NOT NULL, \
                    \"definition\" TEXT NOT NULL, \
                    \"updated_at\" TEXT NOT NULL\
                 ) STRICT;",
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| map_migration_error(e, "create _schema_metadata table"))?;

            Self::ensure_revision_tables_on(&mut tx).await?;
            Self::ensure_create_intents_on(&mut tx).await?;
            Ok(())
        }
        .await;
        finish_write(tx, outcome).await
    }

    pub(crate) fn deserialize_schema_definition(
        schema_label: &str,
        raw: &str,
    ) -> Result<SchemaDefinition, BackendError> {
        let mut json: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| BackendError::Internal {
                message: format!("failed to deserialize schema metadata: {e}"),
            })?;
        let label = json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(schema_label)
            .to_owned();
        log_widget_repairs(
            &label,
            schema_forge_core::types::sanitize_schema_metadata_json(&mut json),
        );
        serde_json::from_value(json).map_err(|e| BackendError::Internal {
            message: format!("failed to deserialize schema metadata: {e}"),
        })
    }

    pub(crate) async fn load_schema_metadata_raw_on(
        conn: &mut SqliteConnection,
        name: &str,
    ) -> Result<Option<String>, BackendError> {
        if !table_exists(conn, SCHEMA_META_TABLE).await? {
            return Ok(None);
        }
        sqlx::query_scalar("SELECT \"definition\" FROM \"_schema_metadata\" WHERE \"name\" = ?1;")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| map_query_error(e, "failed to load schema metadata"))
    }

    pub(crate) async fn load_schema_metadata_on(
        conn: &mut SqliteConnection,
        name: &str,
    ) -> Result<Option<SchemaDefinition>, BackendError> {
        Self::load_schema_metadata_raw_on(conn, name)
            .await?
            .as_deref()
            .map(|raw| Self::deserialize_schema_definition(name, raw))
            .transpose()
    }

    async fn fetch_metadata_on(
        conn: &mut SqliteConnection,
    ) -> Result<Vec<SchemaDefinition>, BackendError> {
        if !table_exists(conn, SCHEMA_META_TABLE).await? {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT \"name\", \"definition\" FROM \"_schema_metadata\" ORDER BY \"name\";",
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| map_query_error(e, "failed to list schema metadata"))?;

        rows.iter()
            .map(|(name, raw)| Self::deserialize_schema_definition(name, raw))
            .collect()
    }

    async fn upsert_metadata_on(
        conn: &mut SqliteConnection,
        definition: &SchemaDefinition,
    ) -> Result<(), BackendError> {
        let value = serde_json::to_value(definition).map_err(|e| BackendError::Internal {
            message: format!("failed to serialize schema metadata: {e}"),
        })?;
        let json = canonical_json_string(&value)?;
        let updated_at = format_datetime(&Utc::now());
        sqlx::query(
            "INSERT INTO \"_schema_metadata\" (\"name\", \"definition\", \"updated_at\") \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (\"name\") DO UPDATE SET \
               \"definition\" = excluded.\"definition\", \
               \"updated_at\" = excluded.\"updated_at\";",
        )
        .bind(definition.name.as_str())
        .bind(json)
        .bind(updated_at)
        .execute(&mut *conn)
        .await
        .map_err(|e| map_migration_error(e, "store schema metadata"))?;
        Ok(())
    }

    /// Resolve the schema registry against live `_schema_metadata` rows inside
    /// an active connection/transaction so out-of-process WAL writes (e.g. CLI
    /// `apply` running alongside `serve`) are observed immediately while
    /// unchanged schemas skip JSON deserialization and widget-repair logging.
    async fn resolve_schemas_on(
        &self,
        conn: &mut SqliteConnection,
    ) -> Result<Arc<Option<CachedSchemas>>, BackendError> {
        let observed_gen = self.cache_gen.load(Ordering::Acquire);
        let raw_rows: Vec<(String, String)> = if table_exists(conn, SCHEMA_META_TABLE).await? {
            sqlx::query_as(
                "SELECT \"name\", \"definition\" FROM \"_schema_metadata\" ORDER BY \"name\";",
            )
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| map_query_error(e, "failed to list schema metadata"))?
        } else {
            Vec::new()
        };

        let current = self.schema_cache.load_full();
        if let Some(cached) = current.as_ref() {
            if cached.generation == observed_gen
                && cached.by_name.len() == raw_rows.len()
                && raw_rows.iter().all(|(name, raw)| {
                    cached
                        .by_name
                        .get(name)
                        .is_some_and(|(prev_raw, _)| prev_raw == raw)
                })
            {
                return Ok(current);
            }
        }

        let mut by_name = HashMap::with_capacity(raw_rows.len());
        let mut id_to_name = HashMap::with_capacity(raw_rows.len());
        for (name, raw) in raw_rows {
            let def = if let Some((_, prev_def)) = current
                .as_ref()
                .as_ref()
                .and_then(|c| c.by_name.get(&name))
                .filter(|(prev_raw, _)| prev_raw == &raw)
            {
                prev_def.clone()
            } else {
                Self::deserialize_schema_definition(&name, &raw)?
            };
            id_to_name.insert(def.id.clone(), name.clone());
            by_name.insert(name, (raw, def));
        }

        let shared = Arc::new(Some(CachedSchemas {
            generation: observed_gen,
            by_name,
            id_to_name,
        }));
        if self.cache_gen.load(Ordering::Acquire) == observed_gen {
            self.schema_cache.rcu(|existing| {
                let replace = self.cache_gen.load(Ordering::Acquire) == observed_gen
                    && existing
                        .as_ref()
                        .as_ref()
                        .is_none_or(|prev| prev.generation <= observed_gen);
                if replace {
                    Arc::clone(&shared)
                } else {
                    Arc::clone(existing)
                }
            });
        }
        Ok(shared)
    }

    async fn resolve_schema_on(
        &self,
        conn: &mut SqliteConnection,
        schema_id: &SchemaId,
    ) -> Result<SchemaDefinition, BackendError> {
        // Fast O(1) path: look up the cached schema name by SchemaId and validate
        // that single `_schema_metadata` row via PK probe inside the active snapshot.
        let observed_gen = self.cache_gen.load(Ordering::Acquire);
        let current = self.schema_cache.load_full();
        if let Some(cached) = current.as_ref() {
            if cached.generation == observed_gen {
                if let Some(name) = cached.id_to_name.get(schema_id) {
                    if let Some((cached_raw, cached_def)) = cached.by_name.get(name) {
                        if let Ok(Some(live_raw)) = sqlx::query_scalar::<_, String>(
                            "SELECT \"definition\" FROM \"_schema_metadata\" WHERE \"name\" = ?1;",
                        )
                        .bind(name)
                        .fetch_optional(&mut *conn)
                        .await
                        {
                            if live_raw == *cached_raw {
                                return Ok(cached_def.clone());
                            }
                        }
                    }
                }
            }
        }

        // Fallback: cold cache, unknown SchemaId, or row mutated/dropped out of process.
        let schemas = self.resolve_schemas_on(conn).await?;
        schemas
            .as_ref()
            .as_ref()
            .and_then(|cached| {
                let name = cached.id_to_name.get(schema_id)?;
                cached.by_name.get(name).map(|(_, def)| def.clone())
            })
            .ok_or_else(|| BackendError::QueryError {
                message: format!("no schema found for id '{}'", schema_id.as_str()),
            })
    }

    /// Upgrade a generic SQLite `ForeignKeyViolation` from an INSERT/UPDATE into
    /// a concrete `fk_{schema}_{field}` constraint identifier by inspecting
    /// `PRAGMA foreign_key_list` inside the active transaction before rollback.
    pub(crate) async fn enrich_write_fk_error<'a>(
        conn: &mut SqliteConnection,
        schema: &str,
        find_value: impl Fn(&str) -> Option<&'a DynamicValue>,
        err: BackendError,
    ) -> BackendError {
        let BackendError::ForeignKeyViolation {
            schema: err_schema, ..
        } = err
        else {
            return err;
        };

        if let Ok(fks) = list_table_foreign_keys(conn, schema).await {
            for fk in fks {
                let ref_val = match find_value(&fk.from_col) {
                    Some(DynamicValue::Ref(id)) => Some(id.as_str()),
                    Some(DynamicValue::Text(s)) => Some(s.as_str()),
                    _ => None,
                };
                let Some(ref_val) = ref_val else {
                    continue;
                };
                let check_sql = format!(
                    "SELECT 1 FROM {} WHERE {} = ?1 LIMIT 1;",
                    quote_ident(&fk.target_table),
                    quote_ident(&fk.to_col),
                );
                match sqlx::query_scalar::<_, i64>(&check_sql)
                    .bind(ref_val)
                    .fetch_optional(&mut *conn)
                    .await
                {
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => {
                        return BackendError::ForeignKeyViolation {
                            schema: err_schema,
                            constraint: format!("fk_{schema}_{}", fk.from_col),
                        };
                    }
                }
            }
        }

        BackendError::ForeignKeyViolation {
            schema: err_schema,
            constraint: format!("fk_{schema}"),
        }
    }

    /// Upgrade a generic SQLite `ForeignKeyViolation` from a DELETE (`ON DELETE
    /// RESTRICT`) into a concrete `fk_{child_table}_{field}` constraint identifier
    /// inside the active transaction before rollback.
    pub(crate) async fn enrich_delete_fk_error(
        conn: &mut SqliteConnection,
        target_table: &str,
        deleted_id: &str,
        err: BackendError,
    ) -> BackendError {
        let BackendError::ForeignKeyViolation {
            schema: err_schema, ..
        } = err
        else {
            return err;
        };

        if let Ok(tables) = sqlx::query_scalar::<_, String>(
            "SELECT name FROM sqlite_schema \
             WHERE type = 'table' AND name NOT GLOB 'sqlite_*' AND name NOT GLOB '_schema_*' \
             ORDER BY name;",
        )
        .fetch_all(&mut *conn)
        .await
        {
            for child_table in tables {
                let Ok(fks) = list_table_foreign_keys(conn, &child_table).await else {
                    continue;
                };
                let child_q = quote_ident(&child_table);
                for fk in fks {
                    if !fk.target_table.eq_ignore_ascii_case(target_table) {
                        continue;
                    }
                    let from_q = quote_ident(&fk.from_col);
                    let probe_sql = if child_table.eq_ignore_ascii_case(target_table) {
                        format!(
                            "SELECT 1 FROM {child_q} WHERE {from_q} = ?1 AND {} != ?1 LIMIT 1;",
                            quote_ident(&fk.to_col),
                        )
                    } else {
                        format!("SELECT 1 FROM {child_q} WHERE {from_q} = ?1 LIMIT 1;")
                    };
                    if let Ok(Some(_)) = sqlx::query_scalar::<_, i64>(&probe_sql)
                        .bind(deleted_id)
                        .fetch_optional(&mut *conn)
                        .await
                    {
                        return BackendError::ForeignKeyViolation {
                            schema: err_schema,
                            constraint: format!("fk_{child_table}_{}", fk.from_col),
                        };
                    }
                }
            }
        }

        BackendError::ForeignKeyViolation {
            schema: err_schema,
            constraint: format!("fk_{target_table}"),
        }
    }

    pub(crate) async fn require_membership_user(
        conn: &mut SqliteConnection,
        user: &EntityId,
    ) -> Result<(), BackendError> {
        let exists: Option<String> =
            sqlx::query_scalar("SELECT \"id\" FROM \"User\" WHERE \"id\" = ?1;")
                .bind(user.as_str())
                .fetch_optional(&mut *conn)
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
        conn: &mut SqliteConnection,
        entity: &Entity,
        schema: Option<&SchemaDefinition>,
    ) -> Result<VersionedEntity, BackendError> {
        let (sql, args) = Self::build_insert(entity, schema)?;
        let row = match sqlx::query_with(&sql, args).fetch_one(&mut *conn).await {
            Ok(row) => row,
            Err(e) => {
                let mapped = map_write_error(e, entity.schema.as_str(), "create entity");
                return Err(Self::enrich_write_fk_error(
                    conn,
                    entity.schema.as_str(),
                    |col| entity.fields.get(col),
                    mapped,
                )
                .await);
            }
        };
        let entity = row_to_entity(&row, &entity.schema, schema)?;
        let revision = Self::advance_revision(conn, &entity).await?;
        Ok(VersionedEntity { entity, revision })
    }

    fn bind_entity_fields(
        entity: &Entity,
        schema_def: Option<&SchemaDefinition>,
    ) -> Result<SqliteArguments<'static>, BackendError> {
        let mut args = SqliteArguments::default();
        bind_arg(&mut args, entity.id.as_str().to_owned())?;
        for (col, val) in &entity.fields {
            let field_type = schema_def
                .and_then(|sd| sd.field(col))
                .map(|fd| &fd.field_type);
            bind_dynamic_value(&mut args, val, field_type)?;
        }
        Ok(args)
    }

    fn build_insert(
        entity: &Entity,
        schema_def: Option<&SchemaDefinition>,
    ) -> Result<(String, SqliteArguments<'static>), BackendError> {
        let table = quote_ident(entity.schema.as_str());
        let args = Self::bind_entity_fields(entity, schema_def)?;
        let mut columns = Vec::with_capacity(entity.fields.len() + 1);
        let mut placeholders = Vec::with_capacity(entity.fields.len() + 1);
        columns.push("\"id\"".to_owned());
        placeholders.push("?1".to_owned());
        for (i, col) in entity.fields.keys().enumerate() {
            columns.push(quote_ident(col));
            placeholders.push(format!("?{}", i + 2));
        }
        let sql = format!(
            "INSERT INTO {table} ({}) VALUES ({}) RETURNING *;",
            columns.join(", "),
            placeholders.join(", "),
        );
        Ok((sql, args))
    }

    fn build_update(
        entity: &Entity,
        schema_def: Option<&SchemaDefinition>,
    ) -> Result<(String, SqliteArguments<'static>), BackendError> {
        if entity.fields.is_empty() {
            return Err(BackendError::ValidationFailed {
                field: "fields".into(),
                reason: "update must contain at least one writable field".into(),
            });
        }
        let table = quote_ident(entity.schema.as_str());
        let args = Self::bind_entity_fields(entity, schema_def)?;
        let set_clauses: Vec<String> = entity
            .fields
            .keys()
            .enumerate()
            .map(|(i, col)| format!("{} = ?{}", quote_ident(col), i + 2))
            .collect();
        let sql = format!(
            "UPDATE {table} SET {} WHERE \"id\" = ?1 RETURNING *;",
            set_clauses.join(", "),
        );
        Ok((sql, args))
    }

    async fn execute_schema_op(
        conn: &mut SqliteConnection,
        op: SchemaOp<'_>,
        allow_rebuild: bool,
    ) -> Result<bool, BackendError> {
        match op {
            SchemaOp::ApplyChange {
                name,
                steps,
                definition,
                finalizing,
            } => {
                Self::run_schema_change_on(conn, name, steps, definition, finalizing, allow_rebuild)
                    .await
            }
            SchemaOp::Finalize => {
                let definitions = Self::fetch_metadata_on(conn).await?;
                if needs_fk_reconciliation(conn, &definitions, true).await? {
                    if !allow_rebuild {
                        return Ok(false);
                    }
                    reconcile_relation_constraints_on(conn, &definitions, true).await?;
                }
                Ok(true)
            }
            SchemaOp::Migrate { name, steps } => {
                ensure_no_table_name_collision(conn, name).await?;
                let definitions = Self::fetch_metadata_on(conn).await?;
                let stored = definitions.iter().find(|s| &s.name == name);
                let base = hydrate_live_table_spec(conn, name, stored).await?;
                let plan = TableSpec::apply_steps(name, base, steps)?;
                if matches!(plan, TablePlan::RebuildTable { .. }) && !allow_rebuild {
                    return Ok(false);
                }
                execute_table_plan(conn, &plan, &definitions).await?;
                if !steps.is_empty() {
                    Self::invalidate_schema_revisions(conn, name).await?;
                }
                Ok(true)
            }
            SchemaOp::StoreMetadata(definition) => {
                ensure_no_table_name_collision(conn, &definition.name).await?;
                let mut definitions = Self::fetch_metadata_on(conn).await?;
                if let Some(existing) = definitions.iter().find(|s| s.name == definition.name) {
                    DiffEngine::validate_transition(existing, definition).map_err(|error| {
                        BackendError::MigrationFailed {
                            step: "validate schema transition".into(),
                            reason: error.to_string(),
                        }
                    })?;
                }
                definitions.retain(|s| s.name != definition.name);
                definitions.push(definition.clone());
                if needs_fk_reconciliation(conn, &definitions, false).await? {
                    if !allow_rebuild {
                        return Ok(false);
                    }
                    reconcile_relation_constraints_on(conn, &definitions, false).await?;
                }
                Self::upsert_metadata_on(conn, definition).await?;
                Ok(true)
            }
        }
    }

    async fn run_schema_change_on(
        conn: &mut SqliteConnection,
        name: &SchemaName,
        steps: &[MigrationStep],
        definition: Option<&SchemaDefinition>,
        finalizing: bool,
        allow_rebuild: bool,
    ) -> Result<bool, BackendError> {
        ensure_no_table_name_collision(conn, name).await?;
        let mut definitions = Self::fetch_metadata_on(conn).await?;
        let existing = definitions.iter().find(|s| &s.name == name).cloned();

        if let Some(def) = definition {
            if &def.name != name {
                return Err(BackendError::MigrationFailed {
                    step: "atomic schema change".into(),
                    reason: "schema name does not match metadata".into(),
                });
            }
            if let Some(ref existing) = existing {
                DiffEngine::validate_transition(existing, def).map_err(|error| {
                    BackendError::MigrationFailed {
                        step: "validate schema transition".into(),
                        reason: error.to_string(),
                    }
                })?;
            }
        }

        let base = hydrate_live_table_spec(conn, name, existing.as_ref()).await?;
        let plan = TableSpec::apply_steps(name, base, steps)?;
        if matches!(plan, TablePlan::RebuildTable { .. }) && !allow_rebuild {
            return Ok(false);
        }

        definitions.retain(|s| &s.name != name);
        if let Some(def) = definition {
            definitions.push(def.clone());
        }

        execute_table_plan(conn, &plan, &definitions).await?;
        if !steps.is_empty() {
            Self::invalidate_schema_revisions(conn, name).await?;
        }

        if let Some(def) = definition {
            Self::upsert_metadata_on(conn, def).await?;
        } else {
            sqlx::query("DELETE FROM \"_schema_metadata\" WHERE \"name\" = ?1;")
                .bind(name.as_str())
                .execute(&mut *conn)
                .await
                .map_err(|e| map_migration_error(e, "delete schema metadata"))?;
        }

        if needs_fk_reconciliation(conn, &definitions, finalizing).await? {
            if !allow_rebuild {
                return Ok(false);
            }
            reconcile_relation_constraints_on(conn, &definitions, finalizing).await?;
        }
        Ok(true)
    }

    /// Run a schema operation in-place (`PRAGMA foreign_keys = ON`) first,
    /// rolling back and re-running inside `begin_rebuild` only when a 12-step
    /// table rebuild or FK repair is needed.
    async fn run_schema_op(
        &self,
        op: SchemaOp<'_>,
        invalidate_cache: bool,
    ) -> Result<(), BackendError> {
        let mut tx = self.engine.begin_write().await?;
        match Self::execute_schema_op(&mut tx, op, false).await {
            Ok(true) => {
                tx.commit().await?;
                if invalidate_cache {
                    self.invalidate_schema_cache();
                }
                return Ok(());
            }
            Ok(false) => tx.rollback().await?,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error);
            }
        }

        let mut rtx = self.engine.begin_rebuild().await?;
        match Self::execute_schema_op(&mut rtx, op, true).await {
            Ok(completed) => {
                debug_assert!(completed);
                rtx.commit().await?;
                if invalidate_cache {
                    self.invalidate_schema_cache();
                }
                Ok(())
            }
            Err(error) => {
                let _ = rtx.rollback().await;
                Err(error)
            }
        }
    }
}

impl SchemaBackend for SqliteBackend {
    async fn apply_schema_change(
        &self,
        name: &SchemaName,
        steps: &[MigrationStep],
        definition: Option<&SchemaDefinition>,
    ) -> Result<(), BackendError> {
        self.run_schema_op(
            SchemaOp::ApplyChange {
                name,
                steps,
                definition,
                finalizing: true,
            },
            true,
        )
        .await
    }

    async fn apply_schema_change_deferred(
        &self,
        name: &SchemaName,
        steps: &[MigrationStep],
        definition: Option<&SchemaDefinition>,
    ) -> Result<(), BackendError> {
        self.run_schema_op(
            SchemaOp::ApplyChange {
                name,
                steps,
                definition,
                finalizing: false,
            },
            true,
        )
        .await
    }

    async fn finalize_schema_migrations(&self) -> Result<(), BackendError> {
        self.run_schema_op(SchemaOp::Finalize, false).await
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
        if steps.is_empty() {
            return Ok(());
        }
        self.run_schema_op(
            SchemaOp::Migrate {
                name: schema_name,
                steps,
            },
            true,
        )
        .await
    }

    async fn store_schema_metadata(
        &self,
        definition: &SchemaDefinition,
    ) -> Result<(), BackendError> {
        self.run_schema_op(SchemaOp::StoreMetadata(definition), true)
            .await
    }

    async fn load_schema_metadata(
        &self,
        name: &SchemaName,
    ) -> Result<Option<SchemaDefinition>, BackendError> {
        if self.engine.is_absent_read_only() {
            return Ok(None);
        }
        let mut tx = self.engine.begin_read().await?;
        let outcome = Self::load_schema_metadata_on(&mut tx, name.as_str()).await;
        let _ = tx.commit().await;
        outcome
    }

    async fn list_schema_metadata(&self) -> Result<Vec<SchemaDefinition>, BackendError> {
        if self.engine.is_absent_read_only() {
            return Ok(Vec::new());
        }
        let mut tx = self.engine.begin_read().await?;
        let schemas = self.resolve_schemas_on(&mut tx).await;
        let _ = tx.commit().await;
        let schemas = schemas?;
        let mut list: Vec<SchemaDefinition> = schemas
            .as_ref()
            .as_ref()
            .map(|cached| {
                cached
                    .by_name
                    .values()
                    .map(|(_, def)| def.clone())
                    .collect()
            })
            .unwrap_or_default();
        list.sort_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
        Ok(list)
    }
}

impl EntityStore for SqliteBackend {
    async fn transition_invitation(
        &self,
        transition: &schema_forge_backend::InvitationTransition,
    ) -> Result<bool, BackendError> {
        transition.validate()?;
        let schema =
            SchemaName::new("ForgeInvitation").map_err(|error| BackendError::Internal {
                message: error.to_string(),
            })?;

        let mut args = SqliteArguments::default();
        let mut sql = String::from("UPDATE \"ForgeInvitation\" SET \"status\" = ?1");
        bind_arg(&mut args, transition.status.as_str().to_owned())?;
        let mut next_param = 2usize;

        if transition.status == schema_forge_backend::InviteStatus::Consumed {
            sql.push_str(&format!(", \"consumed_at\" = ?{next_param}"));
            bind_arg(&mut args, transition.at.to_rfc3339())?;
            next_param += 1;
        }

        sql.push_str(&format!(
            " WHERE \"id\" = ?{next_param} AND \"status\" = 'pending'"
        ));
        bind_arg(&mut args, transition.id.as_str().to_owned())?;
        next_param += 1;

        if let Some(expiry) = &transition.expected_expires_at {
            sql.push_str(&format!(" AND \"expires_at\" = ?{next_param}"));
            bind_arg(&mut args, expiry.clone())?;
        }
        sql.push_str(" RETURNING *;");

        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let row = sqlx::query_with(&sql, args)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| {
                    map_write_error(error, "ForgeInvitation", "transition invitation")
                })?;
            if let Some(row) = &row {
                let definition = Self::load_schema_metadata_on(&mut tx, schema.as_str()).await?;
                let entity = row_to_entity(row, &schema, definition.as_ref())?;
                Self::advance_revision(&mut tx, &entity).await?;
            }
            Ok(row.is_some())
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn prune_invitations(
        &self,
        candidates: &[schema_forge_backend::invite_store::InvitationPruneCandidate],
    ) -> Result<u64, BackendError> {
        if candidates.is_empty() {
            return Ok(0);
        }
        let schema =
            SchemaName::new("ForgeInvitation").map_err(|error| BackendError::Internal {
                message: error.to_string(),
            })?;

        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let mut removed = 0u64;
            for chunk in candidates.chunks(250) {
                let mut sql = String::from("DELETE FROM \"ForgeInvitation\" WHERE ");
                let mut args = SqliteArguments::default();
                let mut param_idx = 1usize;

                for (index, candidate) in chunk.iter().enumerate() {
                    if index != 0 {
                        sql.push_str(" OR ");
                    }
                    let ts_col = quote_ident(candidate.timestamp_field());
                    sql.push_str(&format!(
                        "(\"id\" = ?{} AND \"status\" = ?{} AND {ts_col} = ?{})",
                        param_idx,
                        param_idx + 1,
                        param_idx + 2,
                    ));
                    param_idx += 3;
                    bind_arg(&mut args, candidate.id().as_str().to_owned())?;
                    bind_arg(&mut args, candidate.status().as_str().to_owned())?;
                    bind_arg(&mut args, candidate.timestamp().to_owned())?;
                }
                sql.push_str(" RETURNING \"id\";");

                let ids: Vec<(String,)> = sqlx::query_as_with(&sql, args)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(|e| map_write_error(e, "ForgeInvitation", "prune invitations"))?;

                for (id_str,) in &ids {
                    let id = EntityId::parse(id_str).map_err(|e| BackendError::Internal {
                        message: e.to_string(),
                    })?;
                    Self::remove_revision(&mut tx, &schema, &id).await?;
                }
                removed += ids.len() as u64;
            }
            Ok(removed)
        }
        .await;
        finish_write(tx, outcome).await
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

        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let schema = Self::load_schema_metadata_on(&mut tx, entity.schema.as_str()).await?;
            let membership_schema =
                Self::load_schema_metadata_on(&mut tx, membership.schema.as_str()).await?;
            Self::require_membership_user(&mut tx, user).await?;
            let created = Self::insert_with_revision(&mut tx, entity, schema.as_ref())
                .await?
                .entity;
            Self::insert_with_revision(&mut tx, membership, membership_schema.as_ref()).await?;
            Ok(created)
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn create(&self, entity: &Entity) -> Result<Entity, BackendError> {
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let schema_def = Self::load_schema_metadata_on(&mut tx, entity.schema.as_str()).await?;
            Self::insert_with_revision(&mut tx, entity, schema_def.as_ref())
                .await
                .map(|v| v.entity)
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn get(&self, schema: &SchemaName, id: &EntityId) -> Result<Entity, BackendError> {
        if self.engine.is_absent_read_only() {
            return Err(BackendError::EntityNotFound {
                schema: schema.to_string(),
                entity_id: id.to_string(),
            });
        }
        let table_q = quote_ident(schema.as_str());
        let sql = format!("SELECT * FROM {table_q} WHERE \"id\" = ?1;");

        let mut tx = self.engine.begin_read().await?;
        let outcome = async {
            let schema_def = Self::load_schema_metadata_on(&mut tx, schema.as_str()).await?;
            let row: Option<SqliteRow> = sqlx::query(&sql)
                .bind(id.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| map_query_error(e, "failed to get entity"))?;
            match row {
                None => Err(BackendError::EntityNotFound {
                    schema: schema.to_string(),
                    entity_id: id.to_string(),
                }),
                Some(row) => row_to_entity(&row, schema, schema_def.as_ref()),
            }
        }
        .await;
        let _ = tx.commit().await;
        outcome
    }

    async fn update(&self, entity: &Entity) -> Result<Entity, BackendError> {
        if entity.fields.is_empty() {
            return Err(BackendError::ValidationFailed {
                field: "fields".into(),
                reason: "update must contain at least one writable field".into(),
            });
        }
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let schema_def = Self::load_schema_metadata_on(&mut tx, entity.schema.as_str()).await?;
            let (sql, args) = Self::build_update(entity, schema_def.as_ref())?;
            let row = match sqlx::query_with(&sql, args).fetch_optional(&mut *tx).await {
                Ok(row) => row,
                Err(e) => {
                    let mapped =
                        map_write_error(e, entity.schema.as_str(), "failed to update entity");
                    return Err(Self::enrich_write_fk_error(
                        &mut tx,
                        entity.schema.as_str(),
                        |col| entity.fields.get(col),
                        mapped,
                    )
                    .await);
                }
            }
            .ok_or_else(|| BackendError::EntityNotFound {
                schema: entity.schema.to_string(),
                entity_id: entity.id.to_string(),
            })?;
            let updated = row_to_entity(&row, &entity.schema, schema_def.as_ref())?;
            Self::advance_revision(&mut tx, &updated).await?;
            Ok(updated)
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn update_field_if_matches(
        &self,
        schema: &SchemaName,
        id: &EntityId,
        field: &FieldName,
        expected: &DynamicValue,
        value: &DynamicValue,
    ) -> Result<bool, BackendError> {
        let table_q = quote_ident(schema.as_str());
        let col_q = quote_ident(field.as_str());
        // SQLite `IS` matches Postgres `IS NOT DISTINCT FROM` (NULL IS NULL is true).
        let sql = format!(
            "UPDATE {table_q} SET {col_q} = ?3 WHERE \"id\" = ?1 AND {col_q} IS ?2 RETURNING *;"
        );

        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let definition = Self::load_schema_metadata_on(&mut tx, schema.as_str()).await?;
            let field_type = definition
                .as_ref()
                .and_then(|s| s.field(field.as_str()))
                .map(|f| &f.field_type);

            let mut args = SqliteArguments::default();
            bind_arg(&mut args, id.as_str().to_owned())?;
            bind_dynamic_value(&mut args, expected, field_type)?;
            bind_dynamic_value(&mut args, value, field_type)?;

            let row = match sqlx::query_with(&sql, args).fetch_optional(&mut *tx).await {
                Ok(row) => row,
                Err(error) => {
                    let mapped =
                        map_write_error(error, schema.as_str(), "conditionally update field");
                    return Err(Self::enrich_write_fk_error(
                        &mut tx,
                        schema.as_str(),
                        |col| (col == field.as_str()).then_some(value),
                        mapped,
                    )
                    .await);
                }
            };
            if let Some(row) = &row {
                let updated = row_to_entity(row, schema, definition.as_ref())?;
                Self::advance_revision(&mut tx, &updated).await?;
            }
            Ok(row.is_some())
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn delete(&self, schema: &SchemaName, id: &EntityId) -> Result<(), BackendError> {
        let table_q = quote_ident(schema.as_str());
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            let deleted = match sqlx::query(&format!("DELETE FROM {table_q} WHERE \"id\" = ?1;"))
                .bind(id.as_str())
                .execute(&mut *tx)
                .await
            {
                Ok(done) => done,
                Err(e) => {
                    let mapped = map_write_error(e, schema.as_str(), "failed to delete entity");
                    return Err(Self::enrich_delete_fk_error(
                        &mut tx,
                        schema.as_str(),
                        id.as_str(),
                        mapped,
                    )
                    .await);
                }
            };
            if deleted.rows_affected() == 0 {
                return Err(BackendError::EntityNotFound {
                    schema: schema.to_string(),
                    entity_id: id.to_string(),
                });
            }
            Self::remove_revision(&mut tx, schema, id).await?;
            Ok(())
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn get_versioned(
        &self,
        schema: &SchemaName,
        id: &EntityId,
    ) -> Result<VersionedEntity, ConditionalMutationError> {
        self.read_versioned(schema, id).await
    }

    async fn update_if(
        &self,
        entity: &Entity,
        expected: &EntityRevision,
    ) -> Result<VersionedEntity, ConditionalMutationError> {
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            Self::verify_expected_in_write_tx(&mut tx, &entity.schema, &entity.id, expected)
                .await?;
            let definition = Self::load_schema_metadata_on(&mut tx, entity.schema.as_str()).await?;
            // Equal-value / empty-field conditional patches must still advance revision.
            let fetched = if entity.fields.is_empty() {
                let table_q = quote_ident(entity.schema.as_str());
                sqlx::query(&format!("SELECT * FROM {table_q} WHERE \"id\" = ?1;"))
                    .bind(entity.id.as_str())
                    .fetch_one(&mut *tx)
                    .await
            } else {
                let (sql, args) = Self::build_update(entity, definition.as_ref())?;
                sqlx::query_with(&sql, args).fetch_one(&mut *tx).await
            };
            let row = match fetched {
                Ok(row) => row,
                Err(e) => {
                    let mapped = map_write_error(e, entity.schema.as_str(), "conditional update");
                    return Err(Self::enrich_write_fk_error(
                        &mut tx,
                        entity.schema.as_str(),
                        |col| entity.fields.get(col),
                        mapped,
                    )
                    .await
                    .into());
                }
            };
            let updated = row_to_entity(&row, &entity.schema, definition.as_ref())?;
            let revision = Self::advance_revision(&mut tx, &updated).await?;
            Ok(VersionedEntity {
                entity: updated,
                revision,
            })
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn delete_if(
        &self,
        schema: &SchemaName,
        id: &EntityId,
        expected: &EntityRevision,
    ) -> Result<(), ConditionalMutationError> {
        let mut tx = self.engine.begin_write().await?;
        let outcome = async {
            Self::verify_expected_in_write_tx(&mut tx, schema, id, expected).await?;
            let table_q = quote_ident(schema.as_str());
            let deleted = match sqlx::query(&format!("DELETE FROM {table_q} WHERE \"id\" = ?1;"))
                .bind(id.as_str())
                .execute(&mut *tx)
                .await
            {
                Ok(done) => done,
                Err(e) => {
                    let mapped = map_write_error(e, schema.as_str(), "conditional delete");
                    return Err(Self::enrich_delete_fk_error(
                        &mut tx,
                        schema.as_str(),
                        id.as_str(),
                        mapped,
                    )
                    .await
                    .into());
                }
            };
            if deleted.rows_affected() != 1 {
                return Err(BackendError::ValidationFailed {
                    field: schema.to_string(),
                    reason: format!("conditional delete of '{schema}/{id}' was suppressed"),
                }
                .into());
            }
            Self::remove_revision(&mut tx, schema, id).await?;
            Ok(())
        }
        .await;
        finish_write(tx, outcome).await
    }

    async fn query(&self, query: &Query) -> Result<QueryResult, BackendError> {
        if self.engine.is_absent_read_only() {
            return Err(BackendError::QueryError {
                message: format!("no schema found for id '{}'", query.schema.as_str()),
            });
        }
        // Resolve schema metadata, SELECT rows, and optional COUNT(*) inside ONE
        // pinned WAL read snapshot so metadata, rows, and total_count are
        // mutually consistent even under concurrent out-of-process migrations.
        let mut tx = self.engine.begin_read().await?;
        let outcome = async {
            let schema_def = self.resolve_schema_on(&mut tx, &query.schema).await?;
            let table = schema_def.name.as_str();
            let compiled = query_to_sql(query, table, Some(&schema_def))?;
            let args = bind_sql_values(&compiled.params)?;

            let rows: Vec<SqliteRow> = sqlx::query_with(&compiled.sql, args)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| map_query_error(e, "failed to execute query"))?;

            let total = if query.include_total {
                Some(count_on(&mut tx, query, table, Some(&schema_def)).await?)
            } else {
                None
            };

            let mut entities = Vec::with_capacity(rows.len());
            for row in &rows {
                entities.push(row_to_entity(row, &schema_def.name, Some(&schema_def))?);
            }
            Ok(QueryResult::new(entities, total))
        }
        .await;

        let _ = tx.commit().await;
        outcome
    }

    async fn query_cedar_compatible(
        &self,
        expected_schema: &SchemaDefinition,
        query: &Query,
        scope: &schema_forge_backend::auth::CedarReadScope,
    ) -> Result<Option<QueryResult>, BackendError> {
        crate::cedar_read::query_compatible(&self.engine, expected_schema, query, scope).await
    }

    async fn count(&self, query: &Query) -> Result<usize, BackendError> {
        if self.engine.is_absent_read_only() {
            return Err(BackendError::QueryError {
                message: format!("no schema found for id '{}'", query.schema.as_str()),
            });
        }
        let mut tx = self.engine.begin_read().await?;
        let outcome = async {
            let schema_def = self.resolve_schema_on(&mut tx, &query.schema).await?;
            count_on(&mut tx, query, schema_def.name.as_str(), Some(&schema_def)).await
        }
        .await;
        let _ = tx.commit().await;
        outcome
    }

    async fn aggregate(
        &self,
        query: &AggregateQuery,
    ) -> Result<Vec<AggregateResult>, BackendError> {
        if query.ops.is_empty() {
            return Ok(Vec::new());
        }
        if self.engine.is_absent_read_only() {
            return Err(BackendError::QueryError {
                message: format!("no schema found for id '{}'", query.schema.as_str()),
            });
        }
        let mut tx = self.engine.begin_read().await?;
        let outcome = async {
            let schema_def = self.resolve_schema_on(&mut tx, &query.schema).await?;
            let table = schema_def.name.as_str();
            let compiled = aggregate_to_sql(query, table, Some(&schema_def))?;
            let args = bind_sql_values(&compiled.params)?;

            let row: Option<SqliteRow> = sqlx::query_with(&compiled.sql, args)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| map_query_error(e, "failed to execute aggregate query"))?;

            let results = query
                .ops
                .iter()
                .enumerate()
                .map(|(i, op)| {
                    let key = format!("agg_{i}");
                    let value = row
                        .as_ref()
                        .and_then(|r| {
                            r.try_get::<f64, _>(key.as_str())
                                .or_else(|_| r.try_get::<i64, _>(key.as_str()).map(|v| v as f64))
                                .ok()
                        })
                        .unwrap_or(0.0);
                    AggregateResult {
                        op: op.clone(),
                        value,
                    }
                })
                .collect();
            Ok(results)
        }
        .await;
        let _ = tx.commit().await;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use schema_forge_core::types::{Cardinality, FieldDefinition, FieldType, TextConstraints};

    fn text_field(name: &str) -> FieldDefinition {
        FieldDefinition::new(
            FieldName::new(name).unwrap(),
            FieldType::Text(TextConstraints::unconstrained()),
        )
    }

    fn rel_one(name: &str, target: &str) -> FieldDefinition {
        FieldDefinition::new(
            FieldName::new(name).unwrap(),
            FieldType::Relation {
                target: SchemaName::new(target).unwrap(),
                cardinality: Cardinality::One,
            },
        )
    }

    fn schema(name: &str, fields: Vec<FieldDefinition>) -> SchemaDefinition {
        SchemaDefinition::new(
            SchemaId::new(),
            SchemaName::new(name).unwrap(),
            fields,
            vec![],
        )
        .unwrap()
    }

    async fn install(backend: &SqliteBackend, def: &SchemaDefinition) {
        backend
            .apply_schema_change(&def.name, &DiffEngine::create_new(def).steps, Some(def))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stale_cache_snapshot_cannot_pin_after_invalidation() {
        let backend = SqliteBackend::connect_in_memory().await.unwrap();
        let v1 = schema("Item", vec![text_field("title")]);
        install(&backend, &v1).await;

        let listed = backend.list_schema_metadata().await.unwrap();
        assert_eq!(listed[0].fields.len(), 1);
        let stale = backend.schema_cache.load_full();
        let stale_gen = stale.as_ref().as_ref().unwrap().generation;

        let mut v2 = v1.clone();
        v2.fields.push(text_field("extra"));
        let diff = DiffEngine::diff(&v1, &v2);
        backend
            .apply_schema_change(&v2.name, &diff.steps, Some(&v2))
            .await
            .unwrap();
        assert!(backend.cache_gen.load(Ordering::Acquire) > stale_gen);

        // Simulate a slow concurrent reader publishing its older snapshot after invalidation.
        backend.schema_cache.store(stale);

        let fresh = backend.list_schema_metadata().await.unwrap();
        assert_eq!(fresh[0].fields.len(), 2);
        assert!(fresh[0].field("extra").is_some());
        let current = backend.schema_cache.load_full();
        assert_eq!(
            current.as_ref().as_ref().unwrap().generation,
            backend.cache_gen.load(Ordering::Acquire)
        );
    }

    #[tokio::test]
    async fn out_of_process_metadata_evolution_is_observed_immediately_by_existing_backend() {
        use schema_forge_core::query::{FieldPath, Filter};

        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("shared.db").display());
        let instance_a = SqliteBackend::connect(&url).await.unwrap();
        let instance_b = SqliteBackend::connect(&url).await.unwrap();

        let item_v1 = schema("Item", vec![text_field("title")]);
        install(&instance_a, &item_v1).await;

        // Warm instance_a's cache on v1.
        let initial = instance_a.list_schema_metadata().await.unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(
            instance_a
                .query(&Query::new(item_v1.id.clone()))
                .await
                .unwrap()
                .entities
                .len(),
            0
        );

        // Out-of-process instance_b evolves Item (preserving SchemaId) and adds Invoice.
        let mut item_v2 = item_v1.clone();
        item_v2.fields.push(FieldDefinition::new(
            FieldName::new("active").unwrap(),
            FieldType::Boolean,
        ));
        item_v2.fields.push(FieldDefinition::new(
            FieldName::new("tags").unwrap(),
            FieldType::Array(Box::new(FieldType::Text(TextConstraints::unconstrained()))),
        ));
        let diff = DiffEngine::diff(&item_v1, &item_v2);
        instance_b
            .apply_schema_change(&item_v2.name, &diff.steps, Some(&item_v2))
            .await
            .unwrap();
        let invoice = schema("Invoice", vec![text_field("code")]);
        install(&instance_b, &invoice).await;

        instance_b
            .create(&Entity::new(
                item_v2.name.clone(),
                BTreeMap::from([
                    ("title".into(), DynamicValue::Text("Beta".into())),
                    ("active".into(), DynamicValue::Boolean(true)),
                    (
                        "tags".into(),
                        DynamicValue::Array(vec![
                            DynamicValue::Text("rust".into()),
                            DynamicValue::Text("sqlite".into()),
                        ]),
                    ),
                ]),
            ))
            .await
            .unwrap();

        // instance_a must observe both Invoice and Item v2 immediately without manual invalidation.
        let listed = instance_a.list_schema_metadata().await.unwrap();
        let names: Vec<&str> = listed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Invoice", "Item"]);
        let item_meta = listed.iter().find(|s| s.name.as_str() == "Item").unwrap();
        assert!(item_meta.field("active").is_some());
        assert!(item_meta.field("tags").is_some());

        // Query on instance_a must compile Array contains via json_each and decode Boolean/Array properly.
        let res = instance_a
            .query(
                &Query::new(item_v1.id.clone())
                    .with_filter(Filter::contains(FieldPath::single("tags"), "sqlite")),
            )
            .await
            .unwrap();
        assert_eq!(res.entities.len(), 1);
        assert_eq!(
            res.entities[0].field("active"),
            Some(&DynamicValue::Boolean(true))
        );
        assert_eq!(
            res.entities[0].field("tags"),
            Some(&DynamicValue::Array(vec![
                DynamicValue::Text("rust".into()),
                DynamicValue::Text("sqlite".into()),
            ]))
        );

        instance_a.close().await;
        instance_b.close().await;
    }

    #[tokio::test]
    async fn delete_if_rolls_back_and_preserves_revision_when_trigger_ignores_delete() {
        let backend = SqliteBackend::connect_in_memory().await.unwrap();
        let def = schema("Item", vec![text_field("title")]);
        install(&backend, &def).await;
        backend.prepare_record_revisions(&def.name).await.unwrap();

        let created = backend
            .create(&Entity::new(
                def.name.clone(),
                BTreeMap::from([("title".into(), DynamicValue::Text("keep".into()))]),
            ))
            .await
            .unwrap();
        let v1 = backend.get_versioned(&def.name, &created.id).await.unwrap();

        backend
            .engine()
            .execute_raw_write_sql(
                "CREATE TRIGGER ignore_item_delete BEFORE DELETE ON \"Item\" \
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .await
            .unwrap();

        let err = backend
            .delete_if(&def.name, &created.id, &v1.revision)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ConditionalMutationError::Backend(BackendError::ValidationFailed { .. })
        ));

        let still = backend.get_versioned(&def.name, &created.id).await.unwrap();
        assert_eq!(still.revision, v1.revision);
        assert_eq!(
            still.entity.field("title"),
            Some(&DynamicValue::Text("keep".into()))
        );
    }

    #[tokio::test]
    async fn erase_account_rolls_back_dependents_when_trigger_ignores_user_delete() {
        let backend = SqliteBackend::connect_in_memory().await.unwrap();
        let user_def = schema("User", vec![text_field("email")]);
        let membership_def = schema("TenantMembership", vec![rel_one("user", "User")]);
        let invite_def = schema("ForgeInvitation", vec![text_field("email")]);
        for def in [&user_def, &membership_def, &invite_def] {
            install(&backend, def).await;
        }

        let user = backend
            .create(&Entity::new(
                user_def.name.clone(),
                BTreeMap::from([("email".into(), DynamicValue::Text("u@example.org".into()))]),
            ))
            .await
            .unwrap();
        let membership = backend
            .create(&Entity::new(
                membership_def.name.clone(),
                BTreeMap::from([("user".into(), DynamicValue::Ref(user.id.clone()))]),
            ))
            .await
            .unwrap();
        let invite = backend
            .create(&Entity::new(
                invite_def.name.clone(),
                BTreeMap::from([("email".into(), DynamicValue::Text("u@example.org".into()))]),
            ))
            .await
            .unwrap();

        backend
            .engine()
            .execute_raw_write_sql(
                "CREATE TRIGGER ignore_user_delete BEFORE DELETE ON \"User\" \
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .await
            .unwrap();

        let err = backend.erase_account(&user.id).await.unwrap_err();
        assert!(matches!(
            err,
            BackendError::ValidationFailed { ref field, .. } if field == "User"
        ));

        // User and all dependent rows must remain intact after rollback.
        assert!(backend.get(&user_def.name, &user.id).await.is_ok());
        assert!(backend
            .get(&membership_def.name, &membership.id)
            .await
            .is_ok());
        assert!(backend.get(&invite_def.name, &invite.id).await.is_ok());
    }

    #[tokio::test]
    async fn foreign_key_violations_report_exact_constraint_name_on_write_and_delete() {
        let backend = SqliteBackend::connect_in_memory().await.unwrap();
        let user_def = schema("User", vec![text_field("email")]);
        let membership_def = schema("TenantMembership", vec![rel_one("user", "User")]);
        let project_def = schema("Project", vec![rel_one("lead", "User")]);
        let owner_def = schema("Owner", vec![text_field("label")]);
        let pet_def = schema("Pet", vec![text_field("label"), rel_one("owner", "Owner")]);
        for def in [
            &user_def,
            &membership_def,
            &project_def,
            &owner_def,
            &pet_def,
        ] {
            install(&backend, def).await;
        }
        backend
            .prepare_record_revisions(&owner_def.name)
            .await
            .unwrap();
        backend
            .prepare_record_revisions(&pet_def.name)
            .await
            .unwrap();

        let missing_owner = EntityId::new("owner");
        let err = backend
            .create(&Entity::new(
                pet_def.name.clone(),
                BTreeMap::from([
                    ("label".into(), DynamicValue::Text("stray".into())),
                    ("owner".into(), DynamicValue::Ref(missing_owner.clone())),
                ]),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::ForeignKeyViolation { ref schema, ref constraint }
                if schema == "Pet" && constraint == "fk_Pet_owner"
        ));

        let owner = backend
            .create(&Entity::new(
                owner_def.name.clone(),
                BTreeMap::from([("label".into(), DynamicValue::Text("alice".into()))]),
            ))
            .await
            .unwrap();
        let pet = backend
            .create(&Entity::new(
                pet_def.name.clone(),
                BTreeMap::from([
                    ("label".into(), DynamicValue::Text("fido".into())),
                    ("owner".into(), DynamicValue::Ref(owner.id.clone())),
                ]),
            ))
            .await
            .unwrap();

        let err = backend
            .update(&Entity::with_id(
                pet.id.clone(),
                pet_def.name.clone(),
                BTreeMap::from([("owner".into(), DynamicValue::Ref(missing_owner.clone()))]),
            ))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::ForeignKeyViolation { ref schema, ref constraint }
                if schema == "Pet" && constraint == "fk_Pet_owner"
        ));

        let err = backend
            .update_field_if_matches(
                &pet_def.name,
                &pet.id,
                &FieldName::new("owner").unwrap(),
                &DynamicValue::Ref(owner.id.clone()),
                &DynamicValue::Ref(missing_owner),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::ForeignKeyViolation { ref schema, ref constraint }
                if schema == "Pet" && constraint == "fk_Pet_owner"
        ));

        let err = backend
            .delete(&owner_def.name, &owner.id)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::ForeignKeyViolation { ref schema, ref constraint }
                if schema == "Owner" && constraint == "fk_Pet_owner"
        ));

        let owner_v = backend
            .get_versioned(&owner_def.name, &owner.id)
            .await
            .unwrap();
        let err = backend
            .delete_if(&owner_def.name, &owner.id, &owner_v.revision)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ConditionalMutationError::Backend(BackendError::ForeignKeyViolation {
                ref schema,
                ref constraint
            }) if schema == "Owner" && constraint == "fk_Pet_owner"
        ));

        // Account erasure referencing Project.lead reports fk_Project_lead and rolls back.
        let user = backend
            .create(&Entity::new(
                user_def.name.clone(),
                BTreeMap::from([(
                    "email".into(),
                    DynamicValue::Text("lead@example.org".into()),
                )]),
            ))
            .await
            .unwrap();
        let membership = backend
            .create(&Entity::new(
                membership_def.name.clone(),
                BTreeMap::from([("user".into(), DynamicValue::Ref(user.id.clone()))]),
            ))
            .await
            .unwrap();
        backend
            .create(&Entity::new(
                project_def.name.clone(),
                BTreeMap::from([("lead".into(), DynamicValue::Ref(user.id.clone()))]),
            ))
            .await
            .unwrap();

        let err = backend.erase_account(&user.id).await.unwrap_err();
        assert!(matches!(
            err,
            BackendError::ForeignKeyViolation { ref schema, ref constraint }
                if schema == "User" && constraint == "fk_Project_lead"
        ));
        assert!(backend
            .get(&membership_def.name, &membership.id)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn case_insensitive_schema_collision_rejected_across_all_ddl_paths() {
        let backend = SqliteBackend::connect_in_memory().await.unwrap();
        let canonical = schema("ApiKey", vec![text_field("label")]);
        install(&backend, &canonical).await;

        let colliding = schema("APIKey", vec![text_field("label")]);
        let create_steps = DiffEngine::create_new(&colliding).steps;

        assert!(matches!(
            backend
                .apply_schema_change(&colliding.name, &create_steps, Some(&colliding))
                .await,
            Err(BackendError::MigrationFailed { .. })
        ));
        assert!(matches!(
            backend
                .apply_migration(&colliding.name, &create_steps)
                .await,
            Err(BackendError::MigrationFailed { .. })
        ));
        assert!(matches!(
            backend.store_schema_metadata(&colliding).await,
            Err(BackendError::MigrationFailed { .. })
        ));

        // Canonical schema remains intact.
        let listed = backend.list_schema_metadata().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name.as_str(), "ApiKey");
    }
}
