//! Conditional mutation, revision, authorization, and projection contracts on SQLite.
use axum::http::StatusCode;
use std::sync::Arc;

#[path = "support/conditional_entities.rs"]
pub mod conditional_entities;

use conditional_entities::{
    deployment_settings_patch_contract, exercise_exact_counts_and_malformed_row_fallback,
    exercise_http_revisions_after_trigger_check, fixture_with_backend, request, response_revision,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_http_revisions_guard_updates_noops_races_and_deletes() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("conditional.db").display());
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    );
    deployment_settings_patch_contract(backend.clone(), true).await;
    let (app, path) = fixture_with_backend(backend.clone(), "editor", &["editor"], true).await;

    let (status, headers, body) = request(&app, &path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "Original");
    let initial = response_revision(&headers);

    // An operator's transactional trigger refusal is validation, even after
    // before-change admission. Preserve its actionable reason and rollback.
    backend
        .engine()
        .execute_raw_write_sql(
            r#"CREATE TRIGGER storage_growth_ins BEFORE INSERT ON "Note"
               WHEN NEW."title" = 'Over quota'
               BEGIN
                   SELECT RAISE(ABORT, 'Organization storage is full. Remove unneeded data before saving.');
               END;
               CREATE TRIGGER storage_growth_upd BEFORE UPDATE ON "Note"
               WHEN NEW."title" = 'Over quota'
               BEGIN
                   SELECT RAISE(ABORT, 'Organization storage is full. Remove unneeded data before saving.');
               END;"#,
        )
        .await
        .unwrap();
    for method in ["PATCH", "PUT", "POST"] {
        let target = if method == "POST" {
            "/schemas/Note/entities"
        } else {
            &path
        };
        let (status, headers, body) = request(
            &app,
            target,
            method,
            if method == "POST" {
                None
            } else {
                Some(initial.as_str())
            },
            serde_json::json!({"title":"Over quota","owner":"editor"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "validation_failed");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or("")
                .contains("Organization storage is full. Remove unneeded data before saving."),
            "{body}"
        );
        assert!(!headers.contains_key("entity-revision"));
        let unchanged = request(&app, &path, "GET", None, serde_json::json!({})).await;
        assert_eq!(unchanged.0, StatusCode::OK);
        assert_eq!(unchanged.2["fields"]["title"], "Original");
        assert_eq!(response_revision(&unchanged.1), initial);
        let mut rtx = backend.engine().begin_read().await.unwrap();
        let count: i64 = schema_forge_sqlite::sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM "Note" WHERE "title" = 'Over quota'"#,
        )
        .fetch_one(&mut *rtx)
        .await
        .unwrap();
        rtx.commit().await.unwrap();
        assert_eq!(count, 0);
    }
    backend
        .engine()
        .execute_raw_write_sql("DROP TRIGGER storage_growth_ins; DROP TRIGGER storage_growth_upd;")
        .await
        .unwrap();

    exercise_http_revisions_after_trigger_check(backend, &app, &path, &initial).await;
}

/// The same route must preserve totals and projection whether storage can
/// certify all rows or a malformed required value forces Cedar scanning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_http_exact_counts_preserve_projection_and_malformed_row_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("counts.db").display());
    let backend = Arc::new(
        schema_forge_sqlite::SqliteBackend::connect(&url)
            .await
            .unwrap(),
    );
    exercise_exact_counts_and_malformed_row_fallback(backend).await;
}
