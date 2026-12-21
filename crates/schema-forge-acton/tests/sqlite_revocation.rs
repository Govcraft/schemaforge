//! Revocation API and shared HTTP authentication on a real SQLite database.
use acton_service::middleware::{revocation::RevocationNamespace, TokenRevocation};
use schema_forge_acton::revocation::SqliteTokenRevocation;
use std::sync::Arc;

#[path = "support/revocation.rs"]
mod revocation;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_revocation_persists_and_enforces_monotonic_cutoffs() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("revocation.db");
    let url = format!("sqlite://{}", db_path.display());

    let backend = schema_forge_sqlite::SqliteBackend::connect(&url)
        .await
        .unwrap();
    let namespace = RevocationNamespace::new(format!("test_{}", uuid::Uuid::new_v4())).unwrap();
    let provider = Arc::new(SqliteTokenRevocation::new(
        backend.engine().clone(),
        namespace.clone(),
    ));

    // Before initialization, reads fail closed rather than silently allowing tokens.
    assert!(provider.subject_not_before("user:revoked").await.is_err());

    provider.initialize().await.unwrap();
    // Re-running initialize is idempotent.
    provider.initialize().await.unwrap();

    // Token-ID revocation and expired-record cleanup.
    assert!(!provider.is_revoked("jti-active").await.unwrap());
    provider.revoke("jti-active", 300).await.unwrap();
    assert!(provider.is_revoked("jti-active").await.unwrap());
    provider.revoke("jti-expired", 0).await.unwrap();
    assert!(!provider.is_revoked("jti-expired").await.unwrap());
    provider.cleanup_expired().await.unwrap();
    assert!(provider.is_revoked("jti-active").await.unwrap());

    let (reconnected, cutoff) = revocation::exercise_http_revocation(provider, || async {
        // Reopen the SQLite file to verify durability across connections.
        let reopened = schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap();
        let same: Arc<dyn TokenRevocation> = Arc::new(SqliteTokenRevocation::new(
            reopened.engine().clone(),
            namespace.clone(),
        ));
        let another: Arc<dyn TokenRevocation> = Arc::new(SqliteTokenRevocation::new(
            reopened.engine().clone(),
            RevocationNamespace::new("unrelated_service").unwrap(),
        ));
        (same, another)
    })
    .await;

    // Cleanup preserves subject cutoffs while removing expired token IDs.
    reconnected.cleanup_expired().await.unwrap();
    assert_eq!(
        reconnected
            .subject_not_before("user:revoked")
            .await
            .unwrap(),
        Some(cutoff)
    );
}
