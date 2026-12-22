//! External-identity uniqueness and password transition contract on PostgreSQL.
use std::sync::Arc;

#[path = "support/conditional_entities.rs"]
pub mod conditional_entities;
#[path = "support/oauth_storage.rs"]
pub mod oauth_storage;
#[path = "support/postgres.rs"]
mod postgres;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated SCHEMAFORGE_TEST_POSTGRES_URL; creates User and OAuthIdentity tables"]
async fn postgres_identity_pair_is_unique_and_account_erasure_removes_dependants() {
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_IDENTITY_URL");
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("could not connect to the isolated PostgreSQL namespace")),
    );
    oauth_storage::exercise(backend.clone()).await;
    conditional_entities::erase_populated_account_through_http(backend).await;
}
