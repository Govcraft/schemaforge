//! SQLite record revisions (`record-revision-v1`).
//!
//! Entity mutations and revision marker updates always share one serialized
//! `BEGIN IMMEDIATE` write transaction, while versioned reads pin one WAL
//! `BEGIN DEFERRED` snapshot so the entity row, readiness flag, and revision
//! token are observed atomically.

use chrono::Utc;
use schema_forge_backend::conditional::{
    ConditionalMutationError, EntityRevision, VersionedEntity,
};
use schema_forge_backend::{BackendError, Entity};
use schema_forge_core::types::{EntityId, SchemaDefinition, SchemaName};
use sqlx::SqliteConnection;

use crate::backend::SqliteBackend;
use crate::ddl::quote_ident;
use crate::engine::finish_write;
use crate::error::map_query_error;
use crate::rebuild::table_exists;
use crate::value::{format_datetime, row_to_entity};

pub(crate) const REVISIONS: &str = "_schema_entity_revisions";
pub(crate) const READY: &str = "_schema_revision_ready";

fn revision_error(error: sqlx::Error) -> BackendError {
    map_query_error(error, "record revision storage failed")
}

async fn insert_fresh_revisions(
    conn: &mut SqliteConnection,
    schema: &SchemaName,
    ids: Vec<String>,
) -> Result<(), BackendError> {
    const INSERT_REV: &str = "INSERT INTO \"_schema_entity_revisions\" \
         (\"schema_name\", \"entity_id\", \"revision\") VALUES (?1, ?2, ?3);";
    for id in ids {
        let revision = EntityRevision::fresh();
        sqlx::query(INSERT_REV)
            .bind(schema.as_str())
            .bind(id)
            .bind(revision.as_str())
            .execute(&mut *conn)
            .await
            .map_err(revision_error)?;
    }
    Ok(())
}

impl SqliteBackend {
    pub(crate) async fn ensure_revision_tables_on(
        conn: &mut SqliteConnection,
    ) -> Result<(), BackendError> {
        for sql in [
            "CREATE TABLE IF NOT EXISTS \"_schema_entity_revisions\" (\
                \"schema_name\" TEXT NOT NULL, \
                \"entity_id\" TEXT NOT NULL, \
                \"revision\" TEXT NOT NULL, \
                PRIMARY KEY (\"schema_name\", \"entity_id\")\
             ) STRICT;",
            "CREATE TABLE IF NOT EXISTS \"_schema_revision_ready\" (\
                \"schema_name\" TEXT PRIMARY KEY NOT NULL, \
                \"prepared_at\" TEXT NOT NULL\
             ) STRICT;",
        ] {
            sqlx::query(sql)
                .execute(&mut *conn)
                .await
                .map_err(revision_error)?;
        }
        Ok(())
    }

    /// Explicit schema-apply checkpoint. Readers never backfill records.
    pub(crate) async fn prepare_revisions(&self, schema: &SchemaName) -> Result<(), BackendError> {
        let mut tx = self.engine().begin_write().await?;
        let outcome = async {
            let table_q = quote_ident(schema.as_str());
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT e.\"id\" \
                 FROM {table_q} e \
                 LEFT JOIN \"_schema_entity_revisions\" r \
                   ON r.\"schema_name\" = ?1 AND r.\"entity_id\" = e.\"id\" \
                 WHERE r.\"entity_id\" IS NULL;"
            ))
            .bind(schema.as_str())
            .fetch_all(&mut *tx)
            .await
            .map_err(revision_error)?;

            insert_fresh_revisions(&mut tx, schema, ids).await?;

            sqlx::query(
                "INSERT INTO \"_schema_revision_ready\" (\"schema_name\", \"prepared_at\") \
                 VALUES (?1, ?2) \
                 ON CONFLICT (\"schema_name\") DO NOTHING;",
            )
            .bind(schema.as_str())
            .bind(format_datetime(&Utc::now()))
            .execute(&mut *tx)
            .await
            .map_err(revision_error)?;
            Ok(())
        }
        .await;
        finish_write(tx, outcome).await
    }

    /// DDL/backfills can change stored values too. Invalidate old baselines in
    /// the same migration transaction; a dropped table loses readiness.
    pub(crate) async fn invalidate_schema_revisions(
        conn: &mut SqliteConnection,
        schema: &SchemaName,
    ) -> Result<(), BackendError> {
        if !table_exists(conn, REVISIONS).await? {
            return Ok(());
        }
        sqlx::query("DELETE FROM \"_schema_entity_revisions\" WHERE \"schema_name\" = ?1;")
            .bind(schema.as_str())
            .execute(&mut *conn)
            .await
            .map_err(revision_error)?;

        if table_exists(conn, schema.as_str()).await? {
            let table_q = quote_ident(schema.as_str());
            let ids: Vec<String> = sqlx::query_scalar(&format!("SELECT \"id\" FROM {table_q};"))
                .fetch_all(&mut *conn)
                .await
                .map_err(revision_error)?;
            insert_fresh_revisions(conn, schema, ids).await?;
        } else if table_exists(conn, READY).await? {
            sqlx::query("DELETE FROM \"_schema_revision_ready\" WHERE \"schema_name\" = ?1;")
                .bind(schema.as_str())
                .execute(&mut *conn)
                .await
                .map_err(revision_error)?;
        }
        Ok(())
    }

    pub(crate) async fn advance_revision(
        conn: &mut SqliteConnection,
        entity: &Entity,
    ) -> Result<EntityRevision, BackendError> {
        let revision = EntityRevision::fresh();
        sqlx::query(
            "INSERT INTO \"_schema_entity_revisions\" (\"schema_name\", \"entity_id\", \"revision\") \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (\"schema_name\", \"entity_id\") \
             DO UPDATE SET \"revision\" = excluded.\"revision\";",
        )
        .bind(entity.schema.as_str())
        .bind(entity.id.as_str())
        .bind(revision.as_str())
        .execute(&mut *conn)
        .await
        .map_err(revision_error)?;
        Ok(revision)
    }

    pub(crate) async fn remove_revision(
        conn: &mut SqliteConnection,
        schema: &SchemaName,
        id: &EntityId,
    ) -> Result<(), BackendError> {
        sqlx::query(
            "DELETE FROM \"_schema_entity_revisions\" \
             WHERE \"schema_name\" = ?1 AND \"entity_id\" = ?2;",
        )
        .bind(schema.as_str())
        .bind(id.as_str())
        .execute(&mut *conn)
        .await
        .map_err(revision_error)?;
        Ok(())
    }

    /// Cheap readiness check before loading metadata. Never cached in memory so
    /// preparation performed by a separate CLI process is observed immediately.
    pub(crate) async fn check_revision_readiness(
        &self,
        schema: &SchemaName,
    ) -> Result<(), ConditionalMutationError> {
        if self.engine().is_absent_read_only() {
            return Err(ConditionalMutationError::Unsupported);
        }
        let mut tx = self.engine().begin_read().await?;
        let res = async {
            if !table_exists(&mut tx, READY).await? {
                return Err(ConditionalMutationError::Unsupported);
            }
            Self::require_revision_ready(&mut tx, schema).await
        }
        .await;
        let _ = tx.commit().await;
        res
    }

    pub(crate) async fn require_revision_ready(
        conn: &mut SqliteConnection,
        schema: &SchemaName,
    ) -> Result<(), ConditionalMutationError> {
        let ready: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM \"_schema_revision_ready\" WHERE \"schema_name\" = ?1);",
        )
        .bind(schema.as_str())
        .fetch_one(&mut *conn)
        .await
        .map_err(revision_error)?;
        if ready != 0 {
            Ok(())
        } else {
            Err(ConditionalMutationError::Unsupported)
        }
    }

    async fn read_revision(
        conn: &mut SqliteConnection,
        schema: &SchemaName,
        id: &EntityId,
    ) -> Result<EntityRevision, ConditionalMutationError> {
        let marker: Option<String> = sqlx::query_scalar(
            "SELECT r.\"revision\" \
             FROM \"_schema_entity_revisions\" r \
             JOIN \"_schema_revision_ready\" ready ON ready.\"schema_name\" = r.\"schema_name\" \
             WHERE r.\"schema_name\" = ?1 AND r.\"entity_id\" = ?2;",
        )
        .bind(schema.as_str())
        .bind(id.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(revision_error)?;

        // Readiness must still hold in this snapshot. Missing markers are never
        // synthesized on reads or conditional writes.
        marker
            .ok_or(ConditionalMutationError::Unsupported)?
            .parse()
            .map_err(|_| {
                ConditionalMutationError::Backend(BackendError::Internal {
                    message: "invalid stored record revision".into(),
                })
            })
    }

    pub(crate) async fn read_versioned(
        &self,
        schema: &SchemaName,
        id: &EntityId,
        definition: Option<&SchemaDefinition>,
    ) -> Result<VersionedEntity, ConditionalMutationError> {
        if self.engine().is_absent_read_only() {
            return Err(ConditionalMutationError::Unsupported);
        }
        let mut tx = self.engine().begin_read().await?;
        let outcome = async {
            if !table_exists(&mut tx, READY).await? {
                return Err(ConditionalMutationError::Unsupported);
            }
            Self::require_revision_ready(&mut tx, schema).await?;
            let table_q = quote_ident(schema.as_str());
            let row = sqlx::query(&format!("SELECT * FROM {table_q} WHERE \"id\" = ?1;"))
                .bind(id.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(revision_error)?
                .ok_or_else(|| BackendError::EntityNotFound {
                    schema: schema.to_string(),
                    entity_id: id.to_string(),
                })?;
            let entity = row_to_entity(&row, schema, definition)?;
            let revision = Self::read_revision(&mut tx, schema, id).await?;
            Ok(VersionedEntity { entity, revision })
        }
        .await;

        let _ = tx.commit().await;
        outcome
    }

    /// Verify readiness, row existence, and expected revision inside an active
    /// serialized `BEGIN IMMEDIATE` write transaction.
    pub(crate) async fn verify_expected_in_write_tx(
        conn: &mut SqliteConnection,
        schema: &SchemaName,
        id: &EntityId,
        expected: &EntityRevision,
    ) -> Result<(), ConditionalMutationError> {
        Self::require_revision_ready(conn, schema).await?;
        let table_q = quote_ident(schema.as_str());
        let exists: Option<String> =
            sqlx::query_scalar(&format!("SELECT \"id\" FROM {table_q} WHERE \"id\" = ?1;"))
                .bind(id.as_str())
                .fetch_optional(&mut *conn)
                .await
                .map_err(revision_error)?;
        if exists.is_none() || Self::read_revision(conn, schema, id).await? != *expected {
            return Err(ConditionalMutationError::Conflict);
        }
        Ok(())
    }
}
