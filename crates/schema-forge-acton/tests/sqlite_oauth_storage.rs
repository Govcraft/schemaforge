//! External-identity uniqueness, password transitions, and atomic account erasure on SQLite.
use std::sync::Arc;

#[path = "support/conditional_entities.rs"]
pub mod conditional_entities;
#[path = "support/oauth_storage.rs"]
pub mod oauth_storage;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_identity_pair_is_unique_and_account_erasure_removes_dependants() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("oauth.db").display());
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    );
    oauth_storage::exercise(backend.clone()).await;
    conditional_entities::erase_populated_account_through_http(backend).await;
}
