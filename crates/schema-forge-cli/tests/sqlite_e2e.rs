//! End-to-end tests exercising the compiled `schemaforge` CLI binary against
//! real SQLite WAL databases, covering both offline command workflows and live
//! `schemaforge serve` HTTP + persistence + restart behavior.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as StdCommand, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use assert_cmd::Command;
use predicates::prelude::*;
use schema_forge_backend::entity::Entity;
use schema_forge_backend::traits::EntityStore;
use schema_forge_core::types::{DynamicValue, SchemaName};
use schema_forge_sqlite::sqlx;
use schema_forge_sqlite::SqliteBackend;
use serde_json::{json, Value};
use tempfile::TempDir;

fn schemaforge() -> Command {
    Command::new(env!("CARGO_BIN_EXE_schemaforge"))
}

fn toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn sqlite_url(path: &Path) -> String {
    format!("sqlite://{}", path.display())
}

fn write_sqlite_config(config_path: &Path, db_path: &Path, paseto_key: Option<&Path>) {
    let mut content = format!("[database]\nurl = {}\n", toml_string(&sqlite_url(db_path)));
    if let Some(key) = paseto_key {
        content.push_str(&format!(
            "\n[token]\nformat = \"paseto\"\nkey_path = {}\n",
            toml_string(&key.display().to_string())
        ));
    }
    fs::write(config_path, content).unwrap();
}

async fn assert_sqlite_healthy(db_path: &Path) {
    let ro = SqliteBackend::connect_read_only(&sqlite_url(db_path))
        .await
        .unwrap();
    let mut tx = ro.engine().begin_read().await.unwrap();
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check;")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(integrity, "ok", "SQLite PRAGMA integrity_check failed");

    let fk_violations: Vec<(String,)> = sqlx::query_as("PRAGMA foreign_key_check;")
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    assert!(
        fk_violations.is_empty(),
        "expected zero FK violations, found {fk_violations:?}"
    );
    let _ = tx.commit().await;
    ro.close().await;
}

/// RAII wrapper that guarantees a spawned `schemaforge serve` daemon is killed
/// and reaped even if a test assertion panics.
struct ServerProcess {
    child: Child,
    stdout_log: PathBuf,
    stderr_log: PathBuf,
}

impl ServerProcess {
    fn spawn(config_path: &Path, schemas_dir: &Path, port: u16, log_dir: &Path, tag: &str) -> Self {
        let stdout_log = log_dir.join(format!("serve_{tag}.stdout.log"));
        let stderr_log = log_dir.join(format!("serve_{tag}.stderr.log"));
        let stdout = File::create(&stdout_log).unwrap();
        let stderr = File::create(&stderr_log).unwrap();

        let child = StdCommand::new(env!("CARGO_BIN_EXE_schemaforge"))
            .current_dir(log_dir)
            .args(["--config"])
            .arg(config_path)
            .args([
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--schemas",
            ])
            .arg(schemas_dir)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("failed to spawn schemaforge serve");

        Self {
            child,
            stdout_log,
            stderr_log,
        }
    }

    fn dump_logs(&self) -> String {
        let out = fs::read_to_string(&self.stdout_log).unwrap_or_default();
        let err = fs::read_to_string(&self.stderr_log).unwrap_or_default();
        format!("--- stdout ---\n{out}\n--- stderr ---\n{err}")
    }

    async fn wait_ready(&mut self, client: &reqwest::Client, base_url: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let ready_url = format!("{base_url}/ready");
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!(
                    "schemaforge serve exited prematurely with {status}\n{}",
                    self.dump_logs()
                );
            }
            if let Ok(resp) = client.get(&ready_url).send().await {
                if resp.status() == reqwest::StatusCode::OK {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "timed out waiting for GET {ready_url} == 200\n{}",
            self.dump_logs()
        );
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    listener.local_addr().unwrap().port()
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn sqlite_cli_lifecycle_e2e() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("forge-app");

    // 1. Initialize project and confirm SQLite config snippet is documented.
    schemaforge()
        .args(["init", project.to_str().unwrap(), "-t", "minimal", "-y"])
        .assert()
        .success();
    let init_config = fs::read_to_string(project.join("config.toml")).unwrap();
    assert!(
        init_config.contains("sqlite://"),
        "init config.toml should document SQLite URL"
    );

    // Create explicit role hierarchy file required by bootstrap-admin / serve.
    fs::create_dir_all(project.join("policies")).unwrap();
    fs::write(project.join("policies/role_ranks.toml"), "[roles]\n").unwrap();

    // Replace example schema with realistic multi-schema project (tenancy,
    // relations, enums, unique/indexed/required modifiers).
    let schemas_dir = project.join("schemas");
    let _ = fs::remove_file(schemas_dir.join("example.schema"));
    fs::write(
        schemas_dir.join("organization.schema"),
        r#"@tenant(root)
schema Organization {
    name: text(max: 120) required unique
    tier: enum("free", "pro", "enterprise") default("free") required
}
"#,
    )
    .unwrap();
    fs::write(
        schemas_dir.join("contact.schema"),
        r#"@tenant(parent: "Organization")
schema Contact {
    email: text(max: 255) required unique indexed
    full_name: text(max: 200) required
    age: integer(min: 0, max: 100)
    status: enum("draft", "active", "archived") default("draft") required
    legacy_note: text
    org: -> Organization
}
"#,
    )
    .unwrap();

    let db_path = tmp.path().join("lifecycle.db");
    let config_path = project.join("config.toml");
    write_sqlite_config(&config_path, &db_path, None);

    // 2. Absent DB read-only planning & inspection must create ZERO files on disk.
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "apply", "--dry-run"])
        .arg(&schemas_dir)
        .assert()
        .success();
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "inspect"])
        .assert()
        .success();
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "migrate"])
        .arg(&schemas_dir)
        .assert()
        .success();

    assert!(
        !db_path.exists(),
        "dry-run/inspect/migrate must not create missing SQLite file"
    );
    assert!(!PathBuf::from(format!("{}-wal", db_path.display())).exists());
    assert!(!PathBuf::from(format!("{}-shm", db_path.display())).exists());

    // 3. Apply schemas with --prepare-record-revisions and verify WAL + readiness.
    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "apply",
            "--prepare-record-revisions",
        ])
        .arg(&schemas_dir)
        .assert()
        .success();
    assert!(db_path.exists());
    assert_sqlite_healthy(&db_path).await;

    {
        let ro = SqliteBackend::connect_read_only(&sqlite_url(&db_path))
            .await
            .unwrap();
        let mut tx = ro.engine().begin_read().await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode;")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        let ready: Vec<String> = sqlx::query_scalar(
            "SELECT \"schema_name\" FROM \"_schema_revision_ready\" ORDER BY \"schema_name\";",
        )
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert!(ready.contains(&"Organization".to_owned()));
        assert!(ready.contains(&"Contact".to_owned()));
        let _ = tx.commit().await;
        ro.close().await;
    }

    // 4. bootstrap-admin must succeed and be idempotent on repeated invocations.
    for _ in 0..2 {
        schemaforge()
            .current_dir(&project)
            .args([
                "-c",
                config_path.to_str().unwrap(),
                "bootstrap-admin",
                "--username",
                "admin",
                "--password",
                "LifecyclePass123!",
                "--display-name",
                "Lifecycle Admin",
            ])
            .assert()
            .success();
    }
    {
        let ro = SqliteBackend::connect_read_only(&sqlite_url(&db_path))
            .await
            .unwrap();
        let mut tx = ro.engine().begin_read().await.unwrap();
        let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM \"User\";")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            user_count, 1,
            "bootstrap-admin must not create duplicate users"
        );
        let _ = tx.commit().await;
        ro.close().await;
    }

    // 5. Inspect (all, single + detail/counts, JSON), migrate no-op, and export OpenAPI.
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "inspect"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Organization").and(predicate::str::contains("Contact")));

    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "inspect",
            "Contact",
            "--detail",
            "--counts",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("full_name").and(predicate::str::contains("email")));

    let inspect_json = schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "--format",
            "json",
            "inspect",
            "Contact",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed_inspect: Value = serde_json::from_slice(&inspect_json).unwrap();
    assert_eq!(parsed_inspect["name"], "Contact");

    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "migrate"])
        .arg(&schemas_dir)
        .assert()
        .success();

    let openapi_out = tmp.path().join("openapi.json");
    schemaforge()
        .current_dir(&project)
        .args([
            "export",
            "openapi",
            "--base-path",
            "/api/v1/forge",
            "-o",
            openapi_out.to_str().unwrap(),
        ])
        .arg(&schemas_dir)
        .assert()
        .success();
    let openapi: Value = serde_json::from_slice(&fs::read(&openapi_out).unwrap()).unwrap();
    assert!(openapi["paths"]
        .get("/api/v1/forge/schemas/contact/entities")
        .is_none());
    assert!(openapi["paths"]["/api/v1/forge/schemas/Contact/entities"].is_object());
    let contact_item = &openapi["paths"]["/api/v1/forge/schemas/Contact/entities/{id}"];
    assert!(contact_item["patch"]["responses"]["200"].is_object());
    assert_eq!(contact_item["patch"]["requestBody"]["required"], true);
    let patch_fields = &contact_item["patch"]["requestBody"]["content"]["application/json"]
        ["schema"]["properties"]["fields"];
    assert_eq!(patch_fields["type"], "object");
    assert_eq!(patch_fields["properties"]["email"]["type"], "string");
    assert!(patch_fields.get("required").is_none());
    let contact_id_param = contact_item["parameters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "id")
        .expect("exported OpenAPI item path must declare {id}");
    assert_eq!(contact_id_param["in"], "path");
    assert_eq!(contact_id_param["required"], true);

    // 6. Seed live rows, then evolve schemas (rename, enum narrow, required default,
    //    new FK target, drop column) and verify dry migrate vs forced apply.
    let (org_id, contact_id) = {
        let rw = SqliteBackend::connect(&sqlite_url(&db_path)).await.unwrap();
        let org = rw
            .create(&Entity::new(
                SchemaName::new("Organization").unwrap(),
                BTreeMap::from([
                    ("name".into(), DynamicValue::Text("Acme Corp".into())),
                    ("tier".into(), DynamicValue::Enum("pro".into())),
                ]),
            ))
            .await
            .unwrap();
        let contact = rw
            .create(&Entity::new(
                SchemaName::new("Contact").unwrap(),
                BTreeMap::from([
                    ("_tenant".into(), DynamicValue::Text(org.id.to_string())),
                    (
                        "email".into(),
                        DynamicValue::Text("ada@acme.example".into()),
                    ),
                    (
                        "full_name".into(),
                        DynamicValue::Text("Ada Lovelace".into()),
                    ),
                    ("age".into(), DynamicValue::Integer(42)),
                    ("status".into(), DynamicValue::Enum("active".into())),
                    ("legacy_note".into(), DynamicValue::Text("drop me".into())),
                    ("org".into(), DynamicValue::Ref(org.id.clone())),
                ]),
            ))
            .await
            .unwrap();
        rw.close().await;
        (org.id, contact.id)
    };

    fs::write(
        schemas_dir.join("department.schema"),
        r#"@tenant(parent: "Organization")
schema Department {
    code: text(max: 32) required unique
}
"#,
    )
    .unwrap();
    fs::write(
        schemas_dir.join("contact.schema"),
        r#"@tenant(parent: "Organization")
schema Contact {
    email: text(max: 255) required unique indexed
    display_name: text(max: 200) required @renamed_from("full_name")
    age: integer(min: 0, max: 100)
    status: enum("active", "archived") default("active") required
    priority: integer default(1) required
    org: -> Organization
    department: -> Department
}
"#,
    )
    .unwrap();

    // Dry migrate plans without mutating the database.
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "migrate"])
        .arg(&schemas_dir)
        .assert()
        .success();
    {
        let ro = SqliteBackend::connect_read_only(&sqlite_url(&db_path))
            .await
            .unwrap();
        let mut tx = ro.engine().begin_read().await.unwrap();
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('Contact');")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert!(cols.contains(&"full_name".to_owned()));
        assert!(cols.contains(&"legacy_note".to_owned()));
        assert!(!cols.contains(&"display_name".to_owned()));
        let _ = tx.commit().await;
        ro.close().await;
    }

    // Non-TTY apply without --force must refuse destructive changes (drop column / enum narrow).
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "apply"])
        .arg(&schemas_dir)
        .assert()
        .failure();

    // Forced apply executes the coalesced rebuild + FK reconciliation + revision prep atomically.
    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "apply",
            "--force",
            "--prepare-record-revisions",
        ])
        .arg(&schemas_dir)
        .assert()
        .success();
    assert_sqlite_healthy(&db_path).await;

    // Verify migrated entity data, dropped column, FK targets, and revision readiness.
    {
        let ro = SqliteBackend::connect_read_only(&sqlite_url(&db_path))
            .await
            .unwrap();
        let loaded = ro
            .get(&SchemaName::new("Contact").unwrap(), &contact_id)
            .await
            .unwrap();
        assert_eq!(
            loaded.field("display_name"),
            Some(&DynamicValue::Text("Ada Lovelace".into()))
        );
        assert_eq!(loaded.field("priority"), Some(&DynamicValue::Integer(1)));
        assert_eq!(loaded.field("age"), Some(&DynamicValue::Integer(42)));
        assert_eq!(
            loaded.field("status"),
            Some(&DynamicValue::Enum("active".into()))
        );
        assert_eq!(
            loaded.field("org"),
            Some(&DynamicValue::Ref(org_id.clone()))
        );
        assert!(loaded.field("legacy_note").is_none());
        assert!(loaded.field("full_name").is_none());

        let mut tx = ro.engine().begin_read().await.unwrap();
        let fk_targets: Vec<String> =
            sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_list('Contact');")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert!(fk_targets.contains(&"Organization".to_owned()));
        assert!(fk_targets.contains(&"Department".to_owned()));
        let ready: Vec<String> =
            sqlx::query_scalar("SELECT \"schema_name\" FROM \"_schema_revision_ready\";")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert!(ready.contains(&"Department".to_owned()));
        let _ = tx.commit().await;
        ro.close().await;
    }

    // 6b. Widening an integer constraint (`0..=100` -> `0..=1000`) must be Safe
    //     (succeed WITHOUT --force), preserve stored values, and allow wider writes.
    fs::write(
        schemas_dir.join("contact.schema"),
        r#"@tenant(parent: "Organization")
schema Contact {
    email: text(max: 255) required unique indexed
    display_name: text(max: 200) required
    age: integer(min: 0, max: 1000)
    status: enum("active", "archived") default("active") required
    priority: integer default(1) required
    org: -> Organization
    department: -> Department
}
"#,
    )
    .unwrap();
    schemaforge()
        .current_dir(&project)
        .args(["-c", config_path.to_str().unwrap(), "apply"])
        .arg(&schemas_dir)
        .assert()
        .success();
    assert_sqlite_healthy(&db_path).await;
    {
        let rw = SqliteBackend::connect(&sqlite_url(&db_path)).await.unwrap();
        let loaded = rw
            .get(&SchemaName::new("Contact").unwrap(), &contact_id)
            .await
            .unwrap();
        assert_eq!(
            loaded.field("age"),
            Some(&DynamicValue::Integer(42)),
            "widening integer bounds must preserve stored values instead of clearing to NULL"
        );
        let widened = rw
            .create(&Entity::new(
                SchemaName::new("Contact").unwrap(),
                BTreeMap::from([
                    ("_tenant".into(), DynamicValue::Text(org_id.to_string())),
                    (
                        "email".into(),
                        DynamicValue::Text("grace@acme.example".into()),
                    ),
                    (
                        "display_name".into(),
                        DynamicValue::Text("Grace Hopper".into()),
                    ),
                    ("age".into(), DynamicValue::Integer(500)),
                    ("status".into(), DynamicValue::Enum("active".into())),
                    ("priority".into(), DynamicValue::Integer(2)),
                    ("org".into(), DynamicValue::Ref(org_id)),
                ]),
            ))
            .await
            .unwrap();
        assert_eq!(widened.field("age"), Some(&DynamicValue::Integer(500)));
        rw.close().await;
    }

    // Also verify config.toml with [token] parses cleanly with SQLite.
    let key_path = tmp.path().join("lifecycle_paseto.key");
    schemaforge()
        .current_dir(&project)
        .args(["token", "init-key", "--output", key_path.to_str().unwrap()])
        .assert()
        .success();
    let token_config_path = project.join("config_with_token.toml");
    write_sqlite_config(&token_config_path, &db_path, Some(&key_path));
    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            token_config_path.to_str().unwrap(),
            "inspect",
            "Contact",
        ])
        .assert()
        .success();

    // 7. URL schemes, percent-encoded paths with spaces, mode=rw, and credential redaction.
    let upper_url = format!("SQLITE://{}", db_path.display());
    schemaforge()
        .current_dir(&project)
        .args(["--db-url", &upper_url, "inspect", "Contact"])
        .assert()
        .success()
        .stdout(predicate::str::contains("display_name"));

    let file_url = format!("file:{}", db_path.display());
    schemaforge()
        .current_dir(&project)
        .args(["--db-url", &file_url, "inspect", "Department"])
        .assert()
        .success()
        .stdout(predicate::str::contains("code"));

    let encoded_url = format!("file:{}/project%20data.db", tmp.path().display());
    let decoded_path = tmp.path().join("project data.db");
    let raw_percent_path = tmp.path().join("project%20data.db");
    schemaforge()
        .current_dir(&project)
        .args(["--db-url", &encoded_url, "apply"])
        .arg(&schemas_dir)
        .assert()
        .success();
    assert!(
        decoded_path.exists(),
        "percent-encoded SQLite path must create decoded file with space"
    );
    assert!(
        !raw_percent_path.exists(),
        "percent-encoded SQLite path must not create literal %20 file"
    );
    schemaforge()
        .current_dir(&project)
        .args(["--db-url", &encoded_url, "inspect", "Contact"])
        .assert()
        .success();

    let missing_rw_path = tmp.path().join("must_already_exist.db");
    let missing_rw_url = format!("file:{}?mode=rw", missing_rw_path.display());
    schemaforge()
        .current_dir(&project)
        .args(["--db-url", &missing_rw_url, "apply"])
        .arg(&schemas_dir)
        .assert()
        .failure();
    assert!(
        !missing_rw_path.exists(),
        "mode=rw must fail without creating missing database file"
    );

    for secret_url in [
        format!(
            "file://admin:SUPER_SECRET_TOKEN_999@{}/absent_secret.db",
            tmp.path().display()
        ),
        "sqlite://admin:SUPER_SECRET_TOKEN_999@./absent_secret.db".to_owned(),
    ] {
        let out = schemaforge()
            .current_dir(&project)
            .args(["--db-url", &secret_url, "inspect"])
            .output()
            .unwrap();
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !combined.contains("SUPER_SECRET_TOKEN_999"),
            "CLI output leaked credentials for {secret_url}: {combined}"
        );
    }
}

#[tokio::test]
async fn sqlite_serve_live_http_e2e() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("live-serve");
    let schemas_dir = project.join("schemas");
    fs::create_dir_all(&schemas_dir).unwrap();
    fs::create_dir_all(project.join("policies")).unwrap();
    fs::write(
        project.join("policies/role_ranks.toml"),
        "[roles]\nmember = 10\n",
    )
    .unwrap();

    fs::write(
        schemas_dir.join("item.schema"),
        r#"schema Item {
    title: text(max: 200) required unique
    count: integer default(0)
    status: enum("open", "closed") default("open") required
}
"#,
    )
    .unwrap();
    fs::write(
        schemas_dir.join("memo.schema"),
        r#"schema Memo {
    body: text(max: 200) required
}
"#,
    )
    .unwrap();

    let db_path = tmp.path().join("serve.db");
    let key_path = tmp.path().join("paseto.key");
    let config_path = project.join("config.toml");
    write_sqlite_config(&config_path, &db_path, Some(&key_path));

    // Pre-apply schemas with revision readiness, mint PASETO key, bootstrap admin.
    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "apply",
            "--prepare-record-revisions",
        ])
        .arg(&schemas_dir)
        .assert()
        .success();
    schemaforge()
        .current_dir(&project)
        .args(["token", "init-key", "--output", key_path.to_str().unwrap()])
        .assert()
        .success();
    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "bootstrap-admin",
            "--username",
            "admin",
            "--password",
            "ServeE2ePassword123!",
            "--display-name",
            "Serve Admin",
        ])
        .assert()
        .success();

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();

    // 1. Start live `schemaforge serve` instance #1 on an ephemeral loopback port.
    let port1 = free_loopback_port();
    let base1 = format!("http://127.0.0.1:{port1}");
    let mut server1 = ServerProcess::spawn(&config_path, &schemas_dir, port1, &project, "run1");
    server1.wait_ready(&client, &base1).await;

    // 2. Verify unauthenticated probes, meta posture, and auth enforcement.
    let health: Value = client
        .get(format!("{base1}/health"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(health["version"].as_str().is_some_and(|v| !v.is_empty()));

    let meta: Value = client
        .get(format!("{base1}/api/v1/forge/meta"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(meta["backend"], "sqlite");
    assert_eq!(
        meta["capabilities"]["create_reconciliation"]["backend_supported"],
        true
    );
    assert_eq!(
        meta["capabilities"]["conditional_entity_mutations"]["backend_supported"],
        true
    );

    let unauth = client
        .get(format!("{base1}/api/v1/forge/schemas"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 3. Login as bootstrapped admin and verify /auth/me.
    let login: Value = client
        .post(format!("{base1}/api/v1/forge/auth/login"))
        .json(&json!({
            "username": "admin",
            "password": "ServeE2ePassword123!"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_token = login["token"].as_str().unwrap().to_owned();
    assert!(admin_token.starts_with("v4.local."));

    let me: Value = client
        .get(format!("{base1}/api/v1/forge/auth/me"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["email"], "admin");

    // 4. CRUD + conditional mutation (If-Entity-Revision) + unsupported If-Match rejection.
    let create_resp = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/entities"))
        .bearer_auth(&admin_token)
        .json(&json!({
            "fields": {
                "title": "Widget A",
                "count": 5,
                "status": "open"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let created: Value = create_resp.json().await.unwrap();
    let item_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["fields"]["title"], "Widget A");
    assert_eq!(created["fields"]["count"], 5);

    let get_resp = client
        .get(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(get_resp.status(), reqwest::StatusCode::OK);
    let rev1 = get_resp
        .headers()
        .get("entity-revision")
        .expect("Entity-Revision header on GET")
        .to_str()
        .unwrap()
        .to_owned();
    let fetched: Value = get_resp.json().await.unwrap();
    assert_eq!(fetched["fields"]["title"], "Widget A");
    assert_eq!(fetched["fields"]["count"], 5);

    // Fresh If-Entity-Revision succeeds and advances revision.
    let patch_resp = client
        .patch(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .header("If-Entity-Revision", &rev1)
        .json(&json!({ "fields": { "count": 42 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), reqwest::StatusCode::OK);
    let rev2 = patch_resp
        .headers()
        .get("entity-revision")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev1, rev2);
    let patched: Value = patch_resp.json().await.unwrap();
    assert_eq!(patched["fields"]["title"], "Widget A");
    assert_eq!(patched["fields"]["count"], 42);

    // Stale If-Entity-Revision returns 409 revision_conflict.
    let stale_resp = client
        .patch(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .header("If-Entity-Revision", &rev1)
        .json(&json!({ "fields": { "count": 99 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), reqwest::StatusCode::CONFLICT);
    let stale_body: Value = stale_resp.json().await.unwrap();
    assert_eq!(stale_body["reason"], "revision_conflict");

    // Unsupported If-Match fails cleanly with 400.
    let if_match_resp = client
        .patch(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .header("If-Match", format!("\"{rev2}\""))
        .json(&json!({ "fields": { "count": 100 } }))
        .send()
        .await
        .unwrap();
    assert_eq!(if_match_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // 5. Durable create reconciliation (create-intent-v1).
    let intent_fields = json!({
        "fields": {
            "title": "Reconciled Item",
            "count": 7,
            "status": "open"
        }
    });
    let reserve_resp = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/create-intents"))
        .bearer_auth(&admin_token)
        .json(&intent_fields)
        .send()
        .await
        .unwrap();
    assert_eq!(reserve_resp.status(), reqwest::StatusCode::CREATED);
    let reserve_body: Value = reserve_resp.json().await.unwrap();
    assert_eq!(reserve_body["state"], "pending");
    let intent_id = reserve_body["id"].as_str().unwrap().to_owned();

    let commit_resp = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/entities"))
        .bearer_auth(&admin_token)
        .header("Create-Intent", &intent_id)
        .json(&intent_fields)
        .send()
        .await
        .unwrap();
    assert_eq!(commit_resp.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        commit_resp
            .headers()
            .get("create-intent")
            .unwrap()
            .to_str()
            .unwrap(),
        intent_id
    );
    let commit_rev = commit_resp
        .headers()
        .get("entity-revision")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let committed: Value = commit_resp.json().await.unwrap();
    let reconciled_id = committed["id"].as_str().unwrap().to_owned();

    let replay_resp = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/entities"))
        .bearer_auth(&admin_token)
        .header("Create-Intent", &intent_id)
        .json(&intent_fields)
        .send()
        .await
        .unwrap();
    assert_eq!(replay_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        replay_resp
            .headers()
            .get("entity-revision")
            .unwrap()
            .to_str()
            .unwrap(),
        commit_rev
    );
    let replayed: Value = replay_resp.json().await.unwrap();
    assert_eq!(replayed["id"], reconciled_id);

    let conflict_resp = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/entities"))
        .bearer_auth(&admin_token)
        .header("Create-Intent", &intent_id)
        .json(&json!({
            "fields": {
                "title": "Different Payload",
                "count": 7,
                "status": "open"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict_resp.status(), reqwest::StatusCode::CONFLICT);
    let conflict_body: Value = conflict_resp.json().await.unwrap();
    assert_eq!(conflict_body["reason"], "create_intent_content_conflict");

    // Conditional DELETE + 404 verification.
    let tmp_create = client
        .post(format!("{base1}/api/v1/forge/schemas/Item/entities"))
        .bearer_auth(&admin_token)
        .json(&json!({
            "fields": { "title": "Delete Me", "count": 1, "status": "open" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(tmp_create.status(), reqwest::StatusCode::CREATED);
    let tmp_id = tmp_create.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tmp_get = client
        .get(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{tmp_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(tmp_get.status(), reqwest::StatusCode::OK);
    let tmp_rev = tmp_get
        .headers()
        .get("entity-revision")
        .expect("Entity-Revision header on GET before conditional delete")
        .to_str()
        .unwrap()
        .to_owned();

    let del_resp = client
        .delete(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{tmp_id}"
        ))
        .bearer_auth(&admin_token)
        .header("If-Entity-Revision", &tmp_rev)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), reqwest::StatusCode::NO_CONTENT);
    let gone_resp = client
        .get(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{tmp_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(gone_resp.status(), reqwest::StatusCode::NOT_FOUND);

    // 6. Out-of-process CLI `apply` adding a schema + column while `serve` is running
    //    against the SAME WAL file (zero SQLITE_BUSY / pSchema errors).
    fs::write(
        schemas_dir.join("tag.schema"),
        r#"schema Tag {
    name: text(max: 64) required unique
}
"#,
    )
    .unwrap();
    fs::write(
        schemas_dir.join("item.schema"),
        r#"schema Item {
    title: text(max: 200) required unique
    count: integer default(0)
    status: enum("open", "closed") default("open") required
    summary: text
}
"#,
    )
    .unwrap();

    schemaforge()
        .current_dir(&project)
        .args([
            "-c",
            config_path.to_str().unwrap(),
            "apply",
            "--prepare-record-revisions",
        ])
        .arg(&schemas_dir)
        .assert()
        .success();

    // Live server #1 continues reading & writing Item cleanly after out-of-process DDL.
    let live_after_ddl = client
        .get(format!(
            "{base1}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(live_after_ddl.status(), reqwest::StatusCode::OK);
    let live_rev = live_after_ddl
        .headers()
        .get("entity-revision")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let live_body: Value = live_after_ddl.json().await.unwrap();
    assert_eq!(live_body["fields"]["count"], 42);

    // 7. Create a second user, login, revoke their tokens, and verify 401.
    let create_user = client
        .post(format!("{base1}/api/v1/forge/users"))
        .bearer_auth(&admin_token)
        .json(&json!({
            "username": "alice",
            "password": "AlicePassword123!",
            "roles": ["member"],
            "display_name": "Alice"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_user.status(), reqwest::StatusCode::CREATED);

    let alice_login: Value = client
        .post(format!("{base1}/api/v1/forge/auth/login"))
        .json(&json!({
            "username": "alice",
            "password": "AlicePassword123!"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let alice_old_token = alice_login["token"].as_str().unwrap().to_owned();

    assert_eq!(
        client
            .get(format!("{base1}/api/v1/forge/auth/me"))
            .bearer_auth(&alice_old_token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    let cutoff = now_unix_secs();
    let revoke_resp = client
        .post(format!("{base1}/api/v1/forge/auth/revocations"))
        .bearer_auth(&admin_token)
        .json(&json!({
            "subject": "user:alice",
            "not_before": cutoff
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), reqwest::StatusCode::OK);

    assert_eq!(
        client
            .get(format!("{base1}/api/v1/forge/auth/me"))
            .bearer_auth(&alice_old_token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // Reserve a pending create-intent on unchanged schema `Memo` BEFORE restarting
    // serve #1 to prove startup preserves stored SchemaId and receipt recovery survives restarts.
    let pre_restart_fields = json!({
        "fields": {
            "body": "Survived Restart Intent"
        }
    });
    let pre_restart_reserve = client
        .post(format!("{base1}/api/v1/forge/schemas/Memo/create-intents"))
        .bearer_auth(&admin_token)
        .json(&pre_restart_fields)
        .send()
        .await
        .unwrap();
    assert_eq!(pre_restart_reserve.status(), reqwest::StatusCode::CREATED);
    let pre_restart_intent_id = pre_restart_reserve.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 8. Stop server #1 and start server #2 against the exact same WAL file & key.
    server1.stop();

    let port2 = free_loopback_port();
    let base2 = format!("http://127.0.0.1:{port2}");
    let mut server2 = ServerProcess::spawn(&config_path, &schemas_dir, port2, &project, "run2");
    server2.wait_ready(&client, &base2).await;

    // Pre-restart create-intent receipt must still be readable and committable in server #2.
    let recovered_read = client
        .get(format!(
            "{base2}/api/v1/forge/schemas/Memo/create-intents/{pre_restart_intent_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(recovered_read.status(), reqwest::StatusCode::OK);
    let recovered_receipt: Value = recovered_read.json().await.unwrap();
    assert_eq!(recovered_receipt["state"], "pending");

    let recovered_commit = client
        .post(format!("{base2}/api/v1/forge/schemas/Memo/entities"))
        .bearer_auth(&admin_token)
        .header("Create-Intent", &pre_restart_intent_id)
        .json(&pre_restart_fields)
        .send()
        .await
        .unwrap();
    assert_eq!(recovered_commit.status(), reqwest::StatusCode::CREATED);
    let recovered_entity: Value = recovered_commit.json().await.unwrap();
    assert_eq!(
        recovered_entity["fields"]["body"],
        "Survived Restart Intent"
    );

    // Verify out-of-process Tag schema & Item.summary are live in server #2.
    let schemas_body: Value = client
        .get(format!("{base2}/api/v1/forge/schemas"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let schema_names: Vec<&str> = schemas_body["schemas"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(schema_names.contains(&"Item"));
    assert!(schema_names.contains(&"Tag"));

    // Verify persisted entities survived restart and new `summary` column works.
    let persisted_resp = client
        .get(format!(
            "{base2}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let persisted_rev = persisted_resp
        .headers()
        .get("entity-revision")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(persisted_rev, live_rev);
    let persisted: Value = persisted_resp.json().await.unwrap();
    assert_eq!(persisted["fields"]["title"], "Widget A");
    assert_eq!(persisted["fields"]["count"], 42);

    let summary_patch = client
        .patch(format!(
            "{base2}/api/v1/forge/schemas/Item/entities/{item_id}"
        ))
        .bearer_auth(&admin_token)
        .header("If-Entity-Revision", &persisted_rev)
        .json(&json!({ "fields": { "summary": "migrated live" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(summary_patch.status(), reqwest::StatusCode::OK);
    let summary_body: Value = summary_patch.json().await.unwrap();
    assert_eq!(summary_body["fields"]["summary"], "migrated live");

    let persisted_reconciled: Value = client
        .get(format!(
            "{base2}/api/v1/forge/schemas/Item/entities/{reconciled_id}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(persisted_reconciled["fields"]["title"], "Reconciled Item");

    let tag_create = client
        .post(format!("{base2}/api/v1/forge/schemas/Tag/entities"))
        .bearer_auth(&admin_token)
        .json(&json!({ "fields": { "name": "release-v1" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(tag_create.status(), reqwest::StatusCode::CREATED);

    // Revoked token MUST remain 401 across full server restart; fresh login after cutoff succeeds.
    assert_eq!(
        client
            .get(format!("{base2}/api/v1/forge/auth/me"))
            .bearer_auth(&alice_old_token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let alice_fresh: Value = client
        .post(format!("{base2}/api/v1/forge/auth/login"))
        .json(&json!({
            "username": "alice",
            "password": "AlicePassword123!"
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let alice_new_token = alice_fresh["token"].as_str().unwrap();
    assert_eq!(
        client
            .get(format!("{base2}/api/v1/forge/auth/me"))
            .bearer_auth(alice_new_token)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    server2.stop();
    assert_sqlite_healthy(&db_path).await;
}
