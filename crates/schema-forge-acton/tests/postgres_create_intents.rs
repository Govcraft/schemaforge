//! Durable create-intent reconciliation and tenant isolation on PostgreSQL.
use std::sync::Arc;

#[path = "support/create_intents.rs"]
pub mod create_intents;
#[path = "support/postgres.rs"]
mod postgres;

use create_intents::{
    exercise_create_intents_selected_membership, exercise_http_create_reconciliation,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a scoped disposable PostgreSQL URL and SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE=1"]
async fn postgres_http_create_reconciliation() {
    assert_eq!(
        std::env::var("SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE").as_deref(),
        Ok("1")
    );
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_CREATE_INTENTS_URL");
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("disposable test database connection failed")),
    );
    exercise_http_create_reconciliation(backend).await;
}

#[ignore = "requires a scoped disposable PostgreSQL namespace"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_create_intents_honor_selected_membership() {
    assert_eq!(
        std::env::var("SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE").as_deref(),
        Ok("1")
    );
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_CREATE_INTENTS_URL");
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("disposable test database connection failed")),
    );
    exercise_create_intents_selected_membership(backend).await;
}
