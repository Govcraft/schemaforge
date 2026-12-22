//! Durable create-intent reconciliation and tenant isolation on SQLite.
use std::sync::Arc;

#[path = "support/create_intents.rs"]
pub mod create_intents;

use create_intents::{
    exercise_create_intents_selected_membership, exercise_http_create_reconciliation,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_http_create_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite://{}",
        dir.path().join("create_intents.db").display()
    );
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    );
    exercise_http_create_reconciliation(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_create_intents_honor_selected_membership() {
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect_in_memory()
            .await
            .unwrap(),
    );
    exercise_create_intents_selected_membership(backend).await;
}
