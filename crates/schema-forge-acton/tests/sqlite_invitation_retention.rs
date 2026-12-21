//! Invitation retention and concurrent acceptance on SQLite.
use std::sync::Arc;

#[path = "support/invitation_retention.rs"]
mod invitation_retention;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_invitation_retention_and_concurrent_acceptance() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("invitations.db").display());
    invitation_retention::exercise(Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    ))
    .await;
}
