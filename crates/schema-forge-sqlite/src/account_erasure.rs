//! Atomic removal of a User account and its related system records in SQLite.

use schema_forge_backend::{AccountErasureCounts, BackendError};
use schema_forge_core::types::{EntityId, SchemaName};
use sqlx::{Row, SqliteConnection};

use crate::backend::SqliteBackend;
use crate::conditional::REVISIONS;
use crate::ddl::quote_ident;
use crate::engine::finish_write;
use crate::error::map_write_error;
use crate::rebuild::table_exists;

async fn delete_related(
    conn: &mut SqliteConnection,
    table: &str,
    column: &str,
    value: &str,
) -> Result<u64, BackendError> {
    if !table_exists(conn, table).await? {
        return Ok(0);
    }
    // SQLite does not support writable CTEs, so we delete with RETURNING "id"
    // and remove revision markers inside the same BEGIN IMMEDIATE transaction.
    let delete_sql = format!(
        "DELETE FROM {} WHERE {} = ?1 RETURNING \"id\"",
        quote_ident(table),
        quote_ident(column),
    );
    let ids: Vec<(String,)> = sqlx::query_as(&delete_sql)
        .bind(value)
        .fetch_all(&mut *conn)
        .await
        .map_err(|error| map_write_error(error, table, "erase account related records"))?;

    if !ids.is_empty() && table_exists(conn, REVISIONS).await? {
        const DELETE_REV: &str = "DELETE FROM \"_schema_entity_revisions\" \
             WHERE \"schema_name\" = ?1 AND \"entity_id\" = ?2";
        for (entity_id,) in &ids {
            sqlx::query(DELETE_REV)
                .bind(table)
                .bind(entity_id)
                .execute(&mut *conn)
                .await
                .map_err(|error| {
                    map_write_error(error, table, "remove erased related record revision")
                })?;
        }
    }

    Ok(ids.len() as u64)
}

impl SqliteBackend {
    pub(crate) async fn erase_account_transaction(
        &self,
        user: &EntityId,
    ) -> Result<AccountErasureCounts, BackendError> {
        let mut tx = self.engine().begin_write().await?;
        let outcome = async {
            let row = sqlx::query("SELECT \"email\" FROM \"User\" WHERE \"id\" = ?1")
                .bind(user.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(|error| map_write_error(error, "User", "lock account for erasure"))?;
            let Some(row) = row else {
                return Ok(AccountErasureCounts::default());
            };
            let email: String = row
                .try_get("email")
                .map_err(|error| map_write_error(error, "User", "read account email"))?;
            let counts = AccountErasureCounts {
                identities: delete_related(&mut tx, "OAuthIdentity", "user", user.as_str()).await?,
                memberships: delete_related(&mut tx, "TenantMembership", "user", user.as_str())
                    .await?,
                invitations: delete_related(&mut tx, "ForgeInvitation", "email", &email).await?,
            };
            let deleted = match sqlx::query("DELETE FROM \"User\" WHERE \"id\" = ?1")
                .bind(user.as_str())
                .execute(&mut *tx)
                .await
            {
                Ok(done) => done,
                Err(error) => {
                    let mapped = map_write_error(error, "User", "erase account");
                    return Err(Self::enrich_delete_fk_error(
                        &mut tx,
                        "User",
                        user.as_str(),
                        mapped,
                    )
                    .await);
                }
            };
            if deleted.rows_affected() != 1 {
                return Err(BackendError::ValidationFailed {
                    field: "User".into(),
                    reason: format!("account '{user}' deletion was suppressed"),
                });
            }
            let user_schema = SchemaName::new("User").map_err(|error| BackendError::Internal {
                message: error.to_string(),
            })?;
            Self::remove_revision(&mut tx, &user_schema, user).await?;
            Ok(counts)
        }
        .await;
        finish_write(tx, outcome).await
    }

    pub(crate) async fn delete_invitation_email(&self, email: &str) -> Result<u64, BackendError> {
        let mut tx = self.engine().begin_write().await?;
        let outcome = delete_related(&mut tx, "ForgeInvitation", "email", email).await;
        finish_write(tx, outcome).await
    }
}
