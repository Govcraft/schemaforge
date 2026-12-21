//! Committed CRUD and reconciled create-intent event projection on SQLite.
use std::sync::Arc;

#[path = "support/entity_events.rs"]
pub mod entity_events;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_crud_events_equal_authorized_get() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("events.db").display());
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    );
    entity_events::exercise_reconciled_create_intent_events(backend).await;
}
