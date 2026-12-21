//! Committed CRUD and reconciled create-intent event projection on PostgreSQL.
use std::sync::Arc;

#[path = "support/entity_events.rs"]
pub mod entity_events;
#[path = "support/postgres.rs"]
mod postgres;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated SCHEMAFORGE_TEST_POSTGRES_URL; creates Note and User tables"]
async fn postgres_crud_events_equal_authorized_get() {
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_EVENTS_URL");
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("could not connect to the isolated PostgreSQL namespace")),
    );
    entity_events::exercise_reconciled_create_intent_events(backend).await;
}
