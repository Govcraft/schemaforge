//! Durable create reconciliation (`create-intent-v1`) on SQLite.
//!
//! Entity creation, initial revision persistence, optional creator membership,
//! and receipt commitment share one serialized `BEGIN IMMEDIATE` transaction.
//! Server timestamps are always sampled *after* acquiring the write lock so
//! lock waits are followed by a fresh deadline check.

use chrono::{DateTime, TimeDelta, Utc};
use schema_forge_backend::create_intent::{
    CreateFingerprint, CreateIntentError as Error, CreateIntentId, CreateIntentReceipt,
    CreateIntentRequest, CreateIntentScope, ADMISSION_SECONDS, RECOVERY_SECONDS,
};
use schema_forge_backend::{BackendError, Entity};
use schema_forge_core::types::EntityId;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqliteConnection};

use crate::backend::SqliteBackend;
use crate::engine::finish_write;
use crate::rebuild::table_exists;
use crate::value::{canonical_json_string, format_datetime, parse_datetime};

pub(crate) const CREATE_INTENTS: &str = "_schema_create_intents";

fn storage(error: sqlx::Error) -> Error {
    BackendError::QueryError {
        message: format!("create receipt storage failed: {error}"),
    }
    .into()
}

fn receipt(row: &SqliteRow, created: bool) -> Result<CreateIntentReceipt, Error> {
    let id: String = row.try_get("id").map_err(storage)?;
    let expires_raw: String = row.try_get("expires_at").map_err(storage)?;
    let recover_raw: String = row.try_get("recover_until").map_err(storage)?;
    let fingerprint_raw: String = row.try_get("fingerprint").map_err(storage)?;
    let entity: Option<String> = row.try_get("entity_id").map_err(storage)?;

    Ok(CreateIntentReceipt {
        id: id.parse()?,
        expires_at: parse_datetime(&expires_raw)?,
        recover_until: parse_datetime(&recover_raw)?,
        fingerprint: CreateFingerprint::parse(fingerprint_raw)?,
        definition_matches: true,
        entity_id: entity
            .map(|value| EntityId::parse(&value).map_err(|_| Error::Invalid))
            .transpose()?,
        created,
    })
}

fn parse_stored_json(raw: &str) -> Result<serde_json::Value, Error> {
    serde_json::from_str(raw).map_err(|error| {
        BackendError::Internal {
            message: format!("failed to parse stored schema definition JSON: {error}"),
        }
        .into()
    })
}

async fn fetch_intent_row(
    conn: &mut SqliteConnection,
    scope: &CreateIntentScope,
    id: &CreateIntentId,
    now: DateTime<Utc>,
) -> Result<(CreateIntentReceipt, String), Error> {
    let row = sqlx::query(
        "SELECT * FROM \"_schema_create_intents\" \
         WHERE \"id\" = ?1 AND \"principal\" = ?2 AND \"tenant\" = ?3 \
           AND \"schema_name\" = ?4 AND \"schema_id\" = ?5;",
    )
    .bind(id.as_str())
    .bind(&scope.principal)
    .bind(&scope.tenant)
    .bind(scope.schema.name.as_str())
    .bind(scope.schema.id.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(storage)?
    .ok_or(Error::Unavailable)?;

    let mut outcome = receipt(&row, false)?;
    if outcome.recover_until <= now {
        return Err(Error::Unavailable);
    }

    let stored_def_raw: String = row.try_get("definition").map_err(storage)?;
    let expected_def = serde_json::to_value(&scope.schema).map_err(|_| Error::Invalid)?;
    outcome.definition_matches = parse_stored_json(&stored_def_raw)? == expected_def;

    let stored_fp: String = row.try_get("fingerprint").map_err(storage)?;
    Ok((outcome, stored_fp))
}

impl SqliteBackend {
    pub(crate) async fn ensure_create_intents_on(
        conn: &mut SqliteConnection,
    ) -> Result<(), BackendError> {
        for (sql, step) in [
            (
                "CREATE TABLE IF NOT EXISTS \"_schema_create_intents\" (\
                    \"id\" TEXT PRIMARY KEY NOT NULL, \
                    \"principal\" TEXT NOT NULL, \
                    \"tenant\" TEXT NOT NULL, \
                    \"schema_name\" TEXT NOT NULL, \
                    \"schema_id\" TEXT NOT NULL, \
                    \"definition\" TEXT NOT NULL, \
                    \"fingerprint\" TEXT NOT NULL, \
                    \"expires_at\" TEXT NOT NULL, \
                    \"recover_until\" TEXT NOT NULL, \
                    \"entity_id\" TEXT\
                 ) STRICT;",
                "create intent receipts",
            ),
            (
                "CREATE INDEX IF NOT EXISTS \"_schema_create_intents_expiry\" \
                 ON \"_schema_create_intents\" (\"recover_until\");",
                "create intent expiry index",
            ),
        ] {
            sqlx::query(sql).execute(&mut *conn).await.map_err(|e| {
                BackendError::MigrationFailed {
                    step: step.into(),
                    reason: e.to_string(),
                }
            })?;
        }
        Ok(())
    }

    async fn check_intent_schema(
        conn: &mut SqliteConnection,
        scope: &CreateIntentScope,
    ) -> Result<(), Error> {
        let definition =
            Self::load_schema_metadata_raw_on(conn, scope.schema.name.as_str()).await?;
        let expected = serde_json::to_value(&scope.schema).map_err(|_| Error::Invalid)?;
        let stored = definition.as_deref().map(parse_stored_json).transpose()?;
        if stored.as_ref() != Some(&expected) {
            return Err(Error::SchemaChanged);
        }
        Ok(())
    }

    pub(crate) async fn process_create_intent(
        &self,
        request: &CreateIntentRequest,
    ) -> Result<CreateIntentReceipt, Error> {
        self.process_create_intent_with_membership(request, None)
            .await
    }

    pub(crate) async fn process_create_intent_with_membership(
        &self,
        request: &CreateIntentRequest,
        membership: Option<&Entity>,
    ) -> Result<CreateIntentReceipt, Error> {
        // Read-only path uses a pinned WAL snapshot rather than blocking writers.
        if let CreateIntentRequest::Read { scope, id } = request {
            if self.engine().is_absent_read_only() {
                return Err(Error::Unavailable);
            }
            let mut tx = self.engine().begin_read().await?;
            let outcome = async {
                let now = Utc::now();
                if !table_exists(&mut tx, CREATE_INTENTS).await? {
                    return Err(Error::Unavailable);
                }
                let (outcome, _) = fetch_intent_row(&mut tx, scope, id, now).await?;
                if outcome.entity_id.is_none() && outcome.expires_at <= now {
                    return Err(Error::Unavailable);
                }
                Ok(outcome)
            }
            .await;
            let _ = tx.commit().await;
            return outcome;
        }

        // Reserve and Commit run inside one serialized BEGIN IMMEDIATE transaction.
        let mut tx = self.engine().begin_write().await?;
        let outcome = async {
            // Sample server time AFTER acquiring the BEGIN IMMEDIATE writer lock.
            let now = Utc::now();
            match request {
                CreateIntentRequest::Reserve { scope, fingerprint } => {
                    Self::check_intent_schema(&mut tx, scope).await?;
                    // Prune expired receipts in bounded batches.
                    sqlx::query(
                        "DELETE FROM \"_schema_create_intents\" \
                         WHERE \"id\" IN (\
                             SELECT \"id\" FROM \"_schema_create_intents\" \
                             WHERE \"recover_until\" <= ?1 \
                             LIMIT 100\
                         );",
                    )
                    .bind(format_datetime(&now))
                    .execute(&mut *tx)
                    .await
                    .map_err(storage)?;

                    let id = CreateIntentId::fresh();
                    let def_value =
                        serde_json::to_value(&scope.schema).map_err(|_| Error::Invalid)?;
                    let def_json = canonical_json_string(&def_value)?;

                    let row = sqlx::query(
                        "INSERT INTO \"_schema_create_intents\" \
                         (\"id\", \"principal\", \"tenant\", \"schema_name\", \"schema_id\", \
                          \"definition\", \"fingerprint\", \"expires_at\", \"recover_until\") \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                         RETURNING *;",
                    )
                    .bind(id.as_str())
                    .bind(&scope.principal)
                    .bind(&scope.tenant)
                    .bind(scope.schema.name.as_str())
                    .bind(scope.schema.id.as_str())
                    .bind(def_json)
                    .bind(fingerprint.as_str())
                    .bind(format_datetime(&(now + TimeDelta::seconds(ADMISSION_SECONDS))))
                    .bind(format_datetime(&(now + TimeDelta::seconds(RECOVERY_SECONDS))))
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(storage)?;

                    receipt(&row, false)
                }
                CreateIntentRequest::Commit {
                    scope,
                    id,
                    fingerprint,
                    entity,
                } => {
                    let (mut outcome, stored_fp) = fetch_intent_row(&mut tx, scope, id, now).await?;
                    if stored_fp != fingerprint.as_str() {
                        return Err(Error::ContentConflict);
                    }

                    if outcome.entity_id.is_none() {
                        if outcome.expires_at <= now {
                            return Err(Error::Unavailable);
                        }
                        if !outcome.definition_matches {
                            return Err(Error::SchemaChanged);
                        }
                        Self::check_intent_schema(&mut tx, scope).await?;
                        if entity.schema != scope.schema.name {
                            return Err(Error::Invalid);
                        }
                        if let Some(membership) = membership {
                            let user =
                                schema_forge_backend::onboarding::validate_creator_membership(
                                    entity, membership,
                                )?;
                            Self::require_membership_user(&mut tx, user).await?;
                        }
                        let created =
                            Self::insert_with_revision(&mut tx, entity, Some(&scope.schema))
                                .await?;
                        if let Some(membership) = membership {
                            let membership_def =
                                Self::load_schema_metadata_on(&mut tx, membership.schema.as_str())
                                    .await
                                    .map_err(|_| Error::Invalid)?;
                            Self::insert_with_revision(
                                &mut tx,
                                membership,
                                membership_def.as_ref(),
                            )
                            .await?;
                        }
                        sqlx::query(
                            "UPDATE \"_schema_create_intents\" SET \"entity_id\" = ?2 WHERE \"id\" = ?1;",
                        )
                        .bind(id.as_str())
                        .bind(created.entity.id.as_str())
                        .execute(&mut *tx)
                        .await
                        .map_err(storage)?;
                        outcome.entity_id = Some(created.entity.id);
                        outcome.created = true;
                    }

                    Ok(outcome)
                }
                CreateIntentRequest::Read { .. } => unreachable!("handled above"),
            }
        }
        .await;
        finish_write(tx, outcome).await
    }
}
