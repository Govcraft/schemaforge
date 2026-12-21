//! Revocation API and shared HTTP authentication on a real PostgreSQL connection.
#![cfg(feature = "postgres")]

use acton_service::middleware::{
    revocation::{PgTokenRevocation, RevocationNamespace},
    TokenRevocation,
};
use std::sync::Arc;

#[path = "support/postgres.rs"]
mod postgres;
#[path = "support/revocation.rs"]
mod revocation;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an isolated SCHEMAFORGE_TEST_POSTGRES_URL; creates token_revocations"]
async fn postgres_revocation_persists_and_enforces_monotonic_cutoffs() {
    let backend = schema_forge_postgres::PgBackend::connect(&postgres::isolated_url(
        "SCHEMAFORGE_TEST_POSTGRES_REVOCATION_URL",
    ))
    .await
    .unwrap();
    let namespace = RevocationNamespace::new(format!("test_{}", uuid::Uuid::new_v4())).unwrap();
    let provider = Arc::new(PgTokenRevocation::new(
        backend.pool().clone(),
        namespace.clone(),
    ));
    provider.initialize().await.unwrap();

    revocation::exercise_http_revocation(provider, || async {
        let same: Arc<dyn TokenRevocation> = Arc::new(PgTokenRevocation::new(
            backend.pool().clone(),
            namespace.clone(),
        ));
        let another: Arc<dyn TokenRevocation> = Arc::new(PgTokenRevocation::new(
            backend.pool().clone(),
            RevocationNamespace::new("unrelated_service").unwrap(),
        ));
        (same, another)
    })
    .await;
}
