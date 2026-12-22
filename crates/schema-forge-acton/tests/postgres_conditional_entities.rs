//! Conditional mutation, revision, authorization and projection contracts on PostgreSQL.
use axum::http::StatusCode;
use std::sync::Arc;

#[path = "support/conditional_entities.rs"]
pub mod conditional_entities;
#[path = "support/postgres.rs"]
mod postgres;

use conditional_entities::{
    deployment_settings_patch_contract, exercise_exact_counts_and_malformed_row_fallback,
    exercise_http_revisions_after_trigger_check, fixture_with_backend, request, response_revision,
};

/// The caller supplies a URL whose search_path names a fresh disposable
/// namespace and drops it afterward, including on failure. Never use an
/// existing application's unscoped URL for this test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a scoped disposable PostgreSQL URL and SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE=1"]
async fn postgres_http_revisions_guard_updates_noops_races_and_deletes() {
    assert_eq!(
        std::env::var("SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE").as_deref(),
        Ok("1"),
        "explicit disposable database authorization is required",
    );
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_HTTP_URL");
    // Connection failures can carry the URL. Keep credentials out of test logs.
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("could not connect to the disposable PostgreSQL namespace")),
    );
    deployment_settings_patch_contract(backend.clone(), true).await;
    let (app, path) = fixture_with_backend(backend.clone(), "editor", &["editor"], true).await;

    let (status, headers, body) = request(&app, &path, "GET", None, serde_json::json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["fields"]["title"], "Original");
    let initial = response_revision(&headers);

    // An operator's transactional CHECK/trigger refusal is validation, even
    // after before-change admission. Preserve its actionable reason and rollback.
    fixture_sql(
        &url,
        r#"CREATE FUNCTION refuse_storage_growth() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.title='Over quota' THEN RAISE EXCEPTION 'Organization storage is full. Remove unneeded data before saving.' USING ERRCODE='23514', CONSTRAINT='organization_payload_bytes'; END IF; RETURN NEW; END $$; CREATE TRIGGER storage_growth BEFORE INSERT OR UPDATE ON "Note" FOR EACH ROW EXECUTE FUNCTION refuse_storage_growth();"#,
    );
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
        assert_eq!(body["message"], "validation failed: field 'organization_payload_bytes': Organization storage is full. Remove unneeded data before saving.");
        assert!(!headers.contains_key("entity-revision"));
        let unchanged = request(&app, &path, "GET", None, serde_json::json!({})).await;
        assert_eq!(unchanged.0, StatusCode::OK);
        assert_eq!(unchanged.2["fields"]["title"], "Original");
        assert_eq!(response_revision(&unchanged.1), initial);
        assert_eq!(
            fixture_sql(
                &url,
                r#"SELECT count(*) FROM "Note" WHERE title='Over quota'"#
            )
            .trim(),
            "0"
        );
    }
    fixture_sql(
        &url,
        r#"DROP TRIGGER storage_growth ON "Note"; DROP FUNCTION refuse_storage_growth();"#,
    );

    exercise_http_revisions_after_trigger_check(backend, &app, &path, &initial).await;
}

/// The same route must preserve totals and projection whether storage can
/// certify all rows or a malformed required value forces Cedar scanning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires a scoped disposable PostgreSQL URL and SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE=1"]
async fn postgres_http_exact_counts_preserve_projection_and_malformed_row_fallback() {
    assert_eq!(
        std::env::var("SCHEMAFORGE_TEST_POSTGRES_DISPOSABLE").as_deref(),
        Ok("1")
    );
    let url = postgres::isolated_url("SCHEMAFORGE_TEST_POSTGRES_HTTP_URL");
    let backend = Arc::new(
        schema_forge_postgres::PgBackend::connect(&url)
            .await
            .unwrap_or_else(|_| panic!("could not connect to disposable PostgreSQL")),
    );
    exercise_exact_counts_and_malformed_row_fallback(backend).await;
}

/// DDL belongs to the isolated native fixture, not the service's dependency
/// graph. CI already installs psql; keep its password out of argv and logs.
fn fixture_sql(target: &str, sql: &str) -> String {
    let url = reqwest::Url::parse(target).expect("isolated PostgreSQL URL required");
    assert!(
        matches!(url.host_str(), Some("localhost" | "127.0.0.1")),
        "fixture database must be loopback"
    );
    let options = url
        .query_pairs()
        .find(|(key, _)| key == "options")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let sslmode = url
        .query_pairs()
        .find(|(key, _)| key == "sslmode")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_else(|| "prefer".into());
    let output = std::process::Command::new("psql")
        .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c", sql])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("PGHOST", url.host_str().unwrap())
        .env("PGPORT", url.port().unwrap_or(5432).to_string())
        .env("PGUSER", url.username())
        .env("PGPASSWORD", url.password().unwrap_or_default())
        .env("PGDATABASE", url.path().trim_start_matches('/'))
        .env("PGOPTIONS", options)
        .env("PGSSLMODE", sslmode)
        .env("PGCONNECT_TIMEOUT", "5")
        .output()
        .expect("psql fixture must be installed");
    assert!(
        output.status.success(),
        "isolated fixture SQL failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("fixture result must be UTF-8")
}
