//! Persistent token revocation adapters for backends without a native
//! `acton-service` revocation provider (or where upstream needs a fix).

use acton_service::{
    error::Error,
    middleware::{revocation::RevocationNamespace, TokenRevocation},
};

fn token_expiry(ttl_secs: u64, context: &str) -> Result<i64, Error> {
    let ttl =
        i64::try_from(ttl_secs).map_err(|error| Error::Internal(format!("{context}: {error}")))?;
    chrono::Utc::now()
        .timestamp()
        .checked_add(ttl)
        .ok_or_else(|| Error::Internal("revocation expiration exceeds timestamp range".into()))
}

// ---------------------------------------------------------------------------
// SurrealDB
// ---------------------------------------------------------------------------

#[cfg(feature = "surrealdb")]
use acton_service::{
    middleware::revocation::SurrealTokenRevocation, surrealdb_backend::SurrealClient,
};
#[cfg(feature = "surrealdb")]
use std::sync::Arc;

/// Durable token and subject revocation on the SurrealDB entity connection.
///
/// The acton-service 0.47.0 writer evaluates its duplicate expression on the
/// first insert, when the existing stamp is absent. Use the supplied stamp as
/// that fallback.
#[cfg(feature = "surrealdb")]
pub struct SurrealRevocation {
    client: Arc<SurrealClient>,
    namespace: RevocationNamespace,
    native: SurrealTokenRevocation,
}

#[cfg(feature = "surrealdb")]
impl SurrealRevocation {
    /// Use an existing connection and a validated deployment namespace.
    pub fn new(client: Arc<SurrealClient>, namespace: RevocationNamespace) -> Self {
        Self {
            native: SurrealTokenRevocation::new(client.clone(), namespace.clone()),
            client,
            namespace,
        }
    }

    async fn read(&self, kind: &str, identifier: &str) -> Result<Option<i64>, Error> {
        let mut response = self
            .client
            .query(
                "LET $schema = (INFO FOR TABLE token_revocations); \
             IF $schema.fields.stamp IS NONE { THROW 'token revocation schema is unavailable'; }; \
             SELECT VALUE stamp FROM token_revocations \
             WHERE namespace=$namespace AND kind=$kind AND identifier=$identifier;",
            )
            .bind(("namespace", self.namespace.as_str().to_owned()))
            .bind(("kind", kind.to_owned()))
            .bind(("identifier", identifier.to_owned()))
            .await
            .map_err(surreal_storage_error)?
            .check()
            .map_err(surreal_storage_error)?;
        let rows: Vec<i64> = response.take(2).map_err(surreal_storage_error)?;
        Ok(rows.first().copied())
    }

    async fn write(&self, kind: &str, identifier: &str, stamp: i64) -> Result<(), Error> {
        self.client
            .query(
                "LET $schema = (INFO FOR TABLE token_revocations); \
             IF $schema.fields.stamp IS NONE { THROW 'token revocation schema is unavailable'; }; \
             INSERT INTO token_revocations (namespace,kind,identifier,stamp) \
             VALUES ($namespace,$kind,$identifier,$stamp) \
             ON DUPLICATE KEY UPDATE stamp = math::max([stamp ?? $stamp, $stamp]);",
            )
            .bind(("namespace", self.namespace.as_str().to_owned()))
            .bind(("kind", kind.to_owned()))
            .bind(("identifier", identifier.to_owned()))
            .bind(("stamp", stamp))
            .await
            .map_err(surreal_storage_error)?
            .check()
            .map_err(surreal_storage_error)?;
        Ok(())
    }
}

#[cfg(feature = "surrealdb")]
fn surreal_storage_error(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("SurrealDB revocation storage: {error}"))
}

#[cfg(feature = "surrealdb")]
#[async_trait::async_trait]
impl TokenRevocation for SurrealRevocation {
    async fn initialize(&self) -> Result<(), Error> {
        self.native.initialize().await
    }

    async fn cleanup_expired(&self) -> Result<(), Error> {
        self.native.cleanup_expired().await
    }

    async fn is_revoked(&self, jti: &str) -> Result<bool, Error> {
        Ok(self
            .read("token", jti)
            .await?
            .is_some_and(|stamp| stamp > chrono::Utc::now().timestamp()))
    }

    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), Error> {
        let stamp = token_expiry(ttl_secs, "SurrealDB revocation storage")?;
        self.write("token", jti, stamp).await
    }

    async fn subject_not_before(&self, subject: &str) -> Result<Option<i64>, Error> {
        self.read("subject", subject).await
    }

    async fn revoke_subject(&self, subject: &str, not_before: i64) -> Result<(), Error> {
        self.write("subject", subject, not_before).await
    }
}

// ---------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------

/// Durable token and subject revocation sharing the entity backend's
/// [`SqliteEngine`](schema_forge_sqlite::SqliteEngine).
///
/// Sharing the engine keeps writes serialized under the same `BEGIN IMMEDIATE`
/// mutex as entity mutations and ensures `:memory:` and WAL file databases
/// observe a single consistent revocation table.
#[cfg(feature = "sqlite")]
#[derive(Clone)]
pub struct SqliteTokenRevocation {
    engine: schema_forge_sqlite::SqliteEngine,
    namespace: RevocationNamespace,
}

#[cfg(feature = "sqlite")]
impl SqliteTokenRevocation {
    /// Use an existing SQLite engine and a validated deployment namespace.
    pub fn new(engine: schema_forge_sqlite::SqliteEngine, namespace: RevocationNamespace) -> Self {
        Self { engine, namespace }
    }

    async fn read(&self, kind: &str, identifier: &str) -> Result<Option<i64>, Error> {
        let mut tx = self
            .engine
            .begin_read()
            .await
            .map_err(sqlite_storage_error)?;
        let value = schema_forge_sqlite::sqlx::query_scalar::<_, i64>(
            "SELECT value FROM token_revocations \
             WHERE namespace = ?1 AND kind = ?2 AND identifier = ?3",
        )
        .bind(self.namespace.as_str())
        .bind(kind)
        .bind(identifier)
        .fetch_optional(&mut *tx)
        .await
        .map_err(sqlite_storage_error)?;
        tx.commit().await.map_err(sqlite_storage_error)?;
        Ok(value)
    }

    async fn write(&self, kind: &str, identifier: &str, value: i64) -> Result<(), Error> {
        let mut tx = self
            .engine
            .begin_write()
            .await
            .map_err(sqlite_storage_error)?;
        schema_forge_sqlite::sqlx::query(
            "INSERT INTO token_revocations (namespace, kind, identifier, value) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (namespace, kind, identifier) \
             DO UPDATE SET value = MAX(token_revocations.value, excluded.value)",
        )
        .bind(self.namespace.as_str())
        .bind(kind)
        .bind(identifier)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(sqlite_storage_error)?;
        tx.commit().await.map_err(sqlite_storage_error)?;
        Ok(())
    }
}

#[cfg(feature = "sqlite")]
fn sqlite_storage_error(error: impl std::fmt::Display) -> Error {
    Error::Internal(format!("SQLite revocation storage: {error}"))
}

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl TokenRevocation for SqliteTokenRevocation {
    async fn initialize(&self) -> Result<(), Error> {
        let mut tx = self
            .engine
            .begin_write()
            .await
            .map_err(sqlite_storage_error)?;
        schema_forge_sqlite::sqlx::query(
            "CREATE TABLE IF NOT EXISTS token_revocations (\
             namespace TEXT NOT NULL, \
             kind TEXT NOT NULL CHECK (kind IN ('token', 'subject')), \
             identifier TEXT NOT NULL, \
             value INTEGER NOT NULL, \
             PRIMARY KEY (namespace, kind, identifier)\
             ) STRICT",
        )
        .execute(&mut *tx)
        .await
        .map_err(sqlite_storage_error)?;
        tx.commit().await.map_err(sqlite_storage_error)?;
        Ok(())
    }

    async fn cleanup_expired(&self) -> Result<(), Error> {
        let mut tx = self
            .engine
            .begin_write()
            .await
            .map_err(sqlite_storage_error)?;
        schema_forge_sqlite::sqlx::query(
            "DELETE FROM token_revocations \
             WHERE namespace = ?1 AND kind = 'token' AND value <= ?2",
        )
        .bind(self.namespace.as_str())
        .bind(chrono::Utc::now().timestamp())
        .execute(&mut *tx)
        .await
        .map_err(sqlite_storage_error)?;
        tx.commit().await.map_err(sqlite_storage_error)?;
        Ok(())
    }

    async fn is_revoked(&self, jti: &str) -> Result<bool, Error> {
        Ok(self
            .read("token", jti)
            .await?
            .is_some_and(|expiry| expiry > chrono::Utc::now().timestamp()))
    }

    async fn revoke(&self, jti: &str, ttl_secs: u64) -> Result<(), Error> {
        let stamp = token_expiry(ttl_secs, "SQLite revocation storage")?;
        self.write("token", jti, stamp).await
    }

    async fn subject_not_before(&self, subject: &str) -> Result<Option<i64>, Error> {
        self.read("subject", subject).await
    }

    async fn revoke_subject(&self, subject: &str, not_before: i64) -> Result<(), Error> {
        self.write("subject", subject, not_before).await
    }
}
