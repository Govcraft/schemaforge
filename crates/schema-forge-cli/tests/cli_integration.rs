use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

/// Helper to get the schema-forge binary command.
fn schema_forge() -> Command {
    assert_cmd::cargo::cargo_bin_cmd!("schemaforge")
}

// ---------------------------------------------------------------------------
// Help and version tests
// ---------------------------------------------------------------------------

#[test]
fn help_exits_zero() {
    schema_forge()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Adaptive Object Model"));
}

#[test]
fn version_exits_zero() {
    schema_forge()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("schemaforge"));
}

#[test]
fn init_help() {
    schema_forge()
        .args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Initialize a new SchemaForge project",
        ));
}

#[test]
fn parse_help() {
    schema_forge()
        .args(["parse", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Parse and validate"));
}

#[cfg(feature = "server")]
#[test]
fn apply_help() {
    schema_forge()
        .args(["apply", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Apply .schema files"));
}

#[cfg(feature = "server")]
#[test]
fn migrate_help() {
    schema_forge()
        .args(["migrate", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Plan and execute"));
}

#[cfg(feature = "server")]
#[test]
fn inspect_help() {
    schema_forge()
        .args(["inspect", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Inspect registered schemas"));
}

#[cfg(feature = "server")]
#[test]
fn serve_help() {
    schema_forge()
        .args(["serve", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Start acton-service"));
}

#[cfg(feature = "server")]
#[test]
fn export_openapi_help() {
    schema_forge()
        .args(["export", "openapi", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Export OpenAPI"));
}

#[cfg(feature = "server")]
#[test]
fn policies_list_help() {
    schema_forge()
        .args(["policies", "list", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("List generated Cedar"));
}

#[test]
fn completions_help() {
    schema_forge()
        .args(["completions", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("shell completion"));
}

// ---------------------------------------------------------------------------
// Completions tests
// ---------------------------------------------------------------------------

#[test]
fn completions_bash() {
    schema_forge()
        .args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn completions_zsh() {
    schema_forge()
        .args(["completions", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn completions_fish() {
    schema_forge()
        .args(["completions", "fish"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn completions_powershell() {
    schema_forge()
        .args(["completions", "powershell"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn completions_elvish() {
    schema_forge()
        .args(["completions", "elvish"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty().not());
}

#[test]
fn completions_invalid_shell_rejected() {
    schema_forge()
        .args(["completions", "tcsh"])
        .assert()
        .failure();
}

// ---------------------------------------------------------------------------
// Init command tests
// ---------------------------------------------------------------------------

#[test]
fn init_creates_project_directory() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("my-project");

    schema_forge()
        .args([
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "minimal",
            "-y",
        ])
        .assert()
        .success();

    assert!(project_name.join("schemas").exists());
    assert!(project_name.join("schemas/example.schema").exists());
    assert!(project_name.join("config.toml").exists());
}

#[test]
fn init_full_template() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("full-project");

    schema_forge()
        .args(["init", project_name.to_str().unwrap(), "-t", "full", "-y"])
        .assert()
        .success();

    assert!(project_name.join("schemas").exists());
    assert!(project_name.join("policies/generated").exists());
    assert!(project_name.join("policies/custom").exists());
    assert!(project_name.join("Dockerfile").exists());
    assert!(project_name.join("k8s").exists());
}

#[test]
fn init_api_only_template() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("api-project");

    schema_forge()
        .args([
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "api-only",
            "-y",
        ])
        .assert()
        .success();

    assert!(project_name.join("schemas").exists());
    assert!(project_name.join("policies/generated").exists());
    assert!(!project_name.join("Dockerfile").exists());
}

#[test]
fn init_fails_if_directory_exists_without_force() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("existing-project");
    fs::create_dir_all(&project_name).unwrap();

    schema_forge()
        .args([
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "minimal",
            "-y",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists"));
}

#[test]
fn init_succeeds_with_force_over_existing() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("force-project");
    fs::create_dir_all(&project_name).unwrap();

    schema_forge()
        .args([
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "minimal",
            "-y",
            "--force",
        ])
        .assert()
        .success();
}

#[test]
fn init_invalid_template_rejected() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("bad-template");

    schema_forge()
        .args([
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "nonexistent",
            "-y",
        ])
        .assert()
        .failure();
}

#[test]
fn init_json_output() {
    let dir = TempDir::new().unwrap();
    let project_name = dir.path().join("json-project");

    schema_forge()
        .args([
            "--format",
            "json",
            "init",
            project_name.to_str().unwrap(),
            "-t",
            "minimal",
            "-y",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"template\""));
}

// ---------------------------------------------------------------------------
// Parse command tests
// ---------------------------------------------------------------------------

#[test]
fn parse_warns_about_undefined_relation_target() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("task.schema");
    fs::write(
        &file,
        "schema Task { owner: -> Persn }\nschema Person { name: text }",
    )
    .unwrap();

    schema_forge()
        .args(["parse", file.to_str().unwrap()])
        .assert()
        .success()
        .stderr(predicate::str::contains("did you mean 'Person'?"));
    schema_forge()
        .args(["--format", "json", "parse", file.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("did you mean 'Person'?"));
}

#[test]
fn parse_valid_schema_file() {
    let dir = TempDir::new().unwrap();
    let schema_path = dir.path().join("test.schema");
    fs::write(
        &schema_path,
        "schema Contact {\n    name: text(max: 255) required\n    email: text required indexed\n}\n",
    )
    .unwrap();

    schema_forge()
        .args(["parse", schema_path.to_str().unwrap()])
        .assert()
        .success();
}

#[test]
fn parse_invalid_schema_file() {
    let dir = TempDir::new().unwrap();
    let schema_path = dir.path().join("bad.schema");
    fs::write(&schema_path, "schema contact {\n    name: text\n}\n").unwrap();

    schema_forge()
        .args(["parse", schema_path.to_str().unwrap()])
        .assert()
        .failure();
}

#[test]
fn parse_missing_file() {
    schema_forge()
        .args(["parse", "/nonexistent/path.schema"])
        .assert()
        .failure();
}

#[test]
fn parse_with_print_flag() {
    let dir = TempDir::new().unwrap();
    let schema_path = dir.path().join("round-trip.schema");
    fs::write(
        &schema_path,
        "schema Contact {\n    name: text(max: 255) required\n}\n",
    )
    .unwrap();

    schema_forge()
        .args(["parse", "--print", schema_path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("schema Contact"));
}

#[test]
fn parse_json_format() {
    let dir = TempDir::new().unwrap();
    let schema_path = dir.path().join("json-test.schema");
    fs::write(
        &schema_path,
        "schema Contact {\n    name: text required\n}\n",
    )
    .unwrap();

    schema_forge()
        .args(["--format", "json", "parse", schema_path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"schemas\""));
}

/// One mistake in each of two files must come back complete from a single run.
#[test]
fn mistakes_are_reported_with_position_and_fix_for_every_file() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("a.schema"),
        "schema Task {\n    title: string required @require(\"title != ''\", \"Needed\")\n    done: bool\n}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("b.schema"),
        "schema Note {\n    body: text optional\n}\n",
    )
    .unwrap();
    let path = dir.path().to_str().unwrap();

    let output = schema_forge()
        .args(["--format", "json", "parse", path])
        .assert()
        .failure()
        .code(3)
        .get_output()
        .stdout
        .clone();
    let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["errors"], 3, "{report}");
    let first = &report["results"][0]["errors"][0];
    assert_eq!(first["line"], 2);
    assert_eq!(first["column"], 12);
    assert_eq!(first["suggestion"], "Use `text`.");

    // Commands that use the schemas say the same instead of only naming a file.
    let site = |format: &str| {
        let out = dir.path().join("site");
        let output = schema_forge()
            .args(["--format", format, "site", "generate", "--schema-dir", path])
            .args(["--out-dir", out.to_str().unwrap()])
            .assert()
            .failure()
            .code(3)
            .get_output()
            .stderr
            .clone();
        String::from_utf8(output).unwrap()
    };
    let human = site("human");
    assert!(human.contains("a.schema:2:12"), "{human}");
    assert!(human.contains("b.schema:2:16"), "{human}");
    let json = site("json");
    assert!(json.contains("Use `boolean`."), "{json}");
    assert!(json.contains("b.schema"), "{json}");
}

#[test]
fn parse_directory_with_schema_files() {
    let dir = TempDir::new().unwrap();
    let schemas_dir = dir.path().join("schemas");
    fs::create_dir_all(&schemas_dir).unwrap();
    fs::write(
        schemas_dir.join("a.schema"),
        "schema Alpha {\n    name: text required\n}\n",
    )
    .unwrap();
    fs::write(
        schemas_dir.join("b.schema"),
        "schema Beta {\n    value: integer required\n}\n",
    )
    .unwrap();

    schema_forge()
        .args(["parse", schemas_dir.to_str().unwrap()])
        .assert()
        .success();
}

#[test]
fn parse_empty_directory_fails() {
    let dir = TempDir::new().unwrap();
    let empty_dir = dir.path().join("empty");
    fs::create_dir_all(&empty_dir).unwrap();

    schema_forge()
        .args(["parse", empty_dir.to_str().unwrap()])
        .assert()
        .failure();
}

// ---------------------------------------------------------------------------
// Global flag tests
// ---------------------------------------------------------------------------

#[test]
fn verbose_flag_accepted() {
    schema_forge().args(["-v", "--help"]).assert().success();
}

#[test]
fn quiet_flag_accepted() {
    schema_forge().args(["-q", "--help"]).assert().success();
}

#[test]
fn no_color_flag_accepted() {
    schema_forge()
        .args(["--no-color", "--help"])
        .assert()
        .success();
}

#[test]
fn format_json_flag_accepted() {
    schema_forge()
        .args(["--format", "json", "--help"])
        .assert()
        .success();
}

#[test]
fn format_plain_flag_accepted() {
    schema_forge()
        .args(["--format", "plain", "--help"])
        .assert()
        .success();
}

#[test]
fn invalid_format_rejected() {
    schema_forge()
        .args(["--format", "xml", "completions", "bash"])
        .assert()
        .failure();
}

#[test]
fn verbose_and_quiet_conflict() {
    schema_forge()
        .args(["-v", "-q", "completions", "bash"])
        .assert()
        .failure();
}

// ---------------------------------------------------------------------------
// No subcommand shows help
// ---------------------------------------------------------------------------

#[test]
fn no_subcommand_shows_error() {
    schema_forge()
        .assert()
        .failure()
        .stderr(predicate::str::contains("Usage"));
}

// ---------------------------------------------------------------------------
// Issue #44: a malformed `[schema_forge.storage.backends.*]` section in the
// shared `config.toml` used to be swallowed by `serve.rs`'s
// `.unwrap_or_default()` and surface as a misleading "undeclared storage
// backends" error. After the fix the underlying Figment error must reach
// the operator with the file path, key path, and root cause intact.
// ---------------------------------------------------------------------------

#[cfg(feature = "server")]
#[test]
fn serve_surfaces_underlying_figment_error_on_malformed_storage_config() {
    let tmp = TempDir::new().unwrap();

    // The CLI's own `load_config` reads the same `./config.toml` first via
    // serde+toml. It only deserializes the CLI's narrow schema, so the
    // `[schema_forge.*]` block is invisible to it; only the acton-service
    // load below trips. `BackendConfig.bucket` is required (no
    // `#[serde(default)]`), so omitting it is a reliable deserialize
    // failure regardless of figment version drift.
    let bad = r#"
[schema_forge.storage.backends.docs]
region = "us-east-1"
"#;
    fs::write(tmp.path().join("config.toml"), bad).unwrap();

    let assert = schema_forge()
        .current_dir(tmp.path())
        .args([
            "serve",
            "--schemas",
            tmp.path().to_str().unwrap(),
            // Bind to :0 so we never accidentally collide on a port if we
            // somehow get past the config load.
            "--port",
            "0",
            // No DB args; if we ever get past the config load the connect
            // step is what would fail — and the assertions below would
            // still pass on the wrong error string. Keep the assertion
            // tight so a regression here surfaces immediately.
        ])
        .assert()
        .failure();

    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).to_string();
    assert!(
        stderr.to_lowercase().contains("bucket"),
        "stderr must name the missing field (`bucket`) so the operator can fix it. got:\n{stderr}"
    );
    assert!(
        !stderr.contains("undeclared storage backends"),
        "stderr must NOT surface the downstream `undeclared storage backends` error — \
         issue #44 is exactly about that misleading message. got:\n{stderr}"
    );
}

#[test]
fn no_color_environment_accepts_arbitrary_nonempty_values() {
    for value in ["1", "false", "disable-colors"] {
        assert_cmd::cargo::cargo_bin_cmd!("schemaforge")
            .env("NO_COLOR", value)
            .args(["completions", "fish"])
            .assert()
            .success();
    }
}

#[cfg(feature = "server")]
#[test]
fn entity_file_clear_dry_run_describes_delete_without_credentials() {
    schema_forge()
        .env_remove("SCHEMAFORGE_TOKEN")
        .args([
            "--format",
            "json",
            "entity",
            "file",
            "clear",
            "Document",
            "document_test",
            "attachment",
            "--server",
            "http://127.0.0.1:1",
            "--dry-run",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("DELETE"))
        .stdout(predicate::str::contains(
            "/schemas/Document/entities/document_test/fields/attachment",
        ));
}

#[cfg(feature = "server")]
#[test]
fn entity_file_clear_help_explains_retention_and_script_flags() {
    schema_forge()
        .args(["entity", "file", "clear", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("retain object bytes"))
        .stdout(predicate::str::contains("--yes"))
        .stdout(predicate::str::contains("--dry-run"));
}

#[cfg(feature = "server")]
#[test]
fn entity_file_clear_sends_authenticated_delete_and_reports_retention() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "CLI never sent the clear request"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        // macOS and Windows sockets inherit the listener's non-blocking mode.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
            assert!(request.len() < 16384);
        }
        let request = String::from_utf8(request).unwrap();
        assert!(request.starts_with("DELETE /api/v1/forge/schemas/Document/entities/document_test/fields/attachment HTTP/1.1\r\n"));
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer test-clear-token\r\n"));
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    schema_forge()
        .env("SCHEMAFORGE_TOKEN", "test-clear-token")
        .args([
            "--format",
            "json",
            "entity",
            "file",
            "clear",
            "Document",
            "document_test",
            "attachment",
            "--server",
            &format!("http://{address}"),
            "--yes",
        ])
        .timeout(std::time::Duration::from_secs(15))
        .assert()
        .success()
        .stdout(predicate::str::contains("\"cleared\": true"))
        .stdout(predicate::str::contains(
            "\"object_disposition\": \"retained\"",
        ));
    server.join().unwrap();
}

#[cfg(feature = "server")]
#[test]
fn entity_file_clear_requires_yes_in_scripts() {
    schema_forge()
        .env("SCHEMAFORGE_TOKEN", "test-clear-token")
        .args([
            "entity",
            "file",
            "clear",
            "Document",
            "document_test",
            "attachment",
            "--server",
            "http://127.0.0.1:1",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("requires --yes"));
}

#[cfg(feature = "server")]
#[test]
fn help_does_not_disclose_secret_environment_values() {
    for args in [
        vec!["--help"],
        vec!["parse", "--help"],
        vec!["serve", "--help"],
        vec!["bootstrap-admin", "--help"],
        vec!["entity", "list", "--help"],
    ] {
        schema_forge()
            .env(
                "SCHEMA_FORGE_DB_URL",
                "postgres://operator:HELP_SECRET_DB@localhost/test",
            )
            .env("FORGE_ADMIN_PASSWORD", "HELP_SECRET_SERVE")
            .env(
                "SCHEMA_FORGE_BOOTSTRAP_ADMIN_PASSWORD",
                "HELP_SECRET_BOOTSTRAP",
            )
            .env(
                "SCHEMAFORGE_SERVER",
                "https://operator:HELP_SECRET_SERVER@localhost",
            )
            .args(args)
            .assert()
            .success()
            .stdout(predicate::str::contains("SCHEMA_FORGE_DB_URL"))
            .stdout(predicate::str::contains("HELP_SECRET").not())
            .stderr(predicate::str::contains("HELP_SECRET").not());
    }
}

#[cfg(feature = "server")]
#[test]
fn serve_rejects_invalid_host_before_connecting() {
    schema_forge()
        .args(["serve", "--host", "not-an-ip-address"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("invalid IP address syntax"));
}

#[test]
fn parse_reports_ambiguous_inverse_relations_across_files() {
    let dir = TempDir::new().unwrap();
    fs::write(
        dir.path().join("team.schema"),
        "schema Team { members: -> Person[] }",
    )
    .unwrap();
    fs::write(
        dir.path().join("person.schema"),
        "schema Person { home: -> Team backup_for: -> Team }",
    )
    .unwrap();
    schema_forge()
        .args(["--format", "json", "parse", dir.path().to_str().unwrap()])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "ambiguous inverse relation for Team.members",
        ))
        .stdout(predicate::str::contains("\"errors\": 1"));
}

// ---------------------------------------------------------------------------
// Policies validate tests
// ---------------------------------------------------------------------------

/// The tenant-owner invitation policy recommended in
/// `docs/invitations-reference.md`. It targets the built-in `User` schema and
/// the `InviteUser` action the daemon generates only for that schema.
#[cfg(feature = "server")]
const INVITE_USER_POLICY: &str = r#"permit (
    principal in Forge::Group::"owner",
    action == Action::"InviteUser",
    resource is User
) when {
    resource has "_tenant" && principal in resource["_tenant"]
};
"#;

/// A tenant owner may read the memberships of their own tenant. It targets
/// the built-in `TenantMembership` schema.
#[cfg(feature = "server")]
const TENANT_MEMBERSHIP_POLICY: &str = r#"permit (
    principal in Forge::Group::"owner",
    action in [Action::"ReadTenantMembership", Action::"ListTenantMembership"],
    resource is TenantMembership
) when {
    resource has "_tenant" && principal in resource["_tenant"]
};
"#;

/// Lay out a project the way `schemaforge init` does: one user schema (a
/// tenant root) under `schemas/`, a role hierarchy, and `policy` as the only
/// file under `policies/custom/`. The project deliberately defines no system
/// schema, as a real project never does.
#[cfg(feature = "server")]
fn scaffold_policy_project(policy: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let schemas = dir.path().join("schemas");
    let custom = dir.path().join("policies").join("custom");
    fs::create_dir_all(&schemas).unwrap();
    fs::create_dir_all(&custom).unwrap();
    fs::write(
        schemas.join("organization.schema"),
        "@tenant(root)\nschema Organization {\n    name: text required\n}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("policies").join("role_ranks.toml"),
        "[roles]\nowner = 100\nmember = 10\n",
    )
    .unwrap();
    fs::write(custom.join("custom.cedar"), policy).unwrap();
    dir
}

/// Run `policies validate` in `project` exactly as the bug report did, with
/// the operator's user config directory pointed into the project so a
/// developer's own configuration cannot leak in.
#[cfg(feature = "server")]
fn validate_policies(project: &std::path::Path) -> assert_cmd::assert::Assert {
    schema_forge()
        .current_dir(project)
        .env("XDG_CONFIG_HOME", project)
        .args([
            "--format",
            "json",
            "policies",
            "validate",
            "schemas",
            "--custom-dir",
            "policies/custom",
            "--role-ranks",
            "policies/role_ranks.toml",
        ])
        .assert()
}

/// Parse the JSON success document `policies validate --format json` prints.
#[cfg(feature = "server")]
fn validate_report(assert: &assert_cmd::assert::Assert) -> serde_json::Value {
    serde_json::from_slice(&assert.get_output().stdout).expect("validate prints JSON on stdout")
}

#[test]
#[cfg(feature = "server")]
fn policies_validate_accepts_custom_invite_user_policy() {
    let project = scaffold_policy_project(INVITE_USER_POLICY);

    let assert = validate_policies(project.path()).success();

    let report = validate_report(&assert);
    assert_eq!(report["ok"], true);
    // The count still describes the operator's schemas, not the built-ins
    // the bundle adds alongside them.
    assert_eq!(report["schema_count"], 1);
}

#[test]
#[cfg(feature = "server")]
fn policies_validate_accepts_custom_tenant_membership_policy() {
    let project = scaffold_policy_project(TENANT_MEMBERSHIP_POLICY);

    let assert = validate_policies(project.path()).success();

    let report = validate_report(&assert);
    assert_eq!(report["ok"], true);
    assert_eq!(report["schema_count"], 1);
}

#[test]
#[cfg(feature = "server")]
fn policies_validate_still_rejects_an_action_no_schema_declares() {
    let project = scaffold_policy_project(
        r#"permit (
    principal in Forge::Group::"owner",
    action == Action::"InviteGhost",
    resource is User
);
"#,
    );

    let assert = validate_policies(project.path()).failure();

    let error: serde_json::Value = serde_json::from_slice(&assert.get_output().stderr)
        .expect("validate prints a JSON error document on stderr");
    let message = error["message"]
        .as_str()
        .expect("error message is a string");
    assert!(
        message.contains(r#"unrecognized action `Action::"InviteGhost"`"#),
        "the undeclared action must still be reported. got:\n{message}"
    );
    // `User` itself is a known entity type: only the action is wrong.
    assert!(
        !message.contains("unrecognized entity type"),
        "the built-in User schema must be part of the bundle. got:\n{message}"
    );
}

#[cfg(not(feature = "server"))]
#[test]
fn tooling_build_exposes_generation_and_excludes_server_commands() {
    let mut command = schema_forge();
    command
        .arg("--help")
        .assert()
        .success()
        .stdout(predicates::str::contains("site"))
        .stdout(predicates::str::contains("hooks"))
        .stdout(predicates::str::contains("--db-url").not());
    let mut command = schema_forge();
    command
        .arg("serve")
        .assert()
        .failure()
        .stderr(predicates::str::contains("unrecognized subcommand"));
}

#[test]
#[cfg(feature = "server")]
fn offline_commands_ignore_missing_oauth_provider_credentials() {
    let project = TempDir::new().unwrap();
    fs::create_dir(project.path().join("schemas")).unwrap();
    fs::create_dir(project.path().join("policies")).unwrap();
    fs::write(project.path().join("policies/role_ranks.toml"), "[roles]\n").unwrap();
    fs::write(
        project.path().join("schemas/contact.schema"),
        r#"@hook(before_change) """normalize fields""" schema Contact { name: text required }"#,
    )
    .unwrap();
    let config = project.path().join("config.toml");
    fs::write(
        &config,
        "[auth.oauth.providers.github]\nredirect_uri = 'https://app/oauth/callback'\n",
    )
    .unwrap();
    for arguments in [
        vec!["policies", "validate", "schemas"],
        vec!["policies", "regenerate"],
        vec!["hooks", "generate", "--all"],
    ] {
        schema_forge()
            .current_dir(project.path())
            .env("XDG_CONFIG_HOME", project.path())
            .arg("--config")
            .arg(&config)
            .args(arguments)
            .assert()
            .success();
    }
    assert!(project
        .path()
        .join("policies/generated/contact.cedar")
        .is_file());
    assert!(project.path().join("hooks-service/Cargo.toml").is_file());
    #[cfg(feature = "oauth")]
    schema_forge()
        .current_dir(project.path())
        .env("XDG_CONFIG_HOME", project.path())
        .arg("--config")
        .arg(&config)
        .arg("serve")
        .assert()
        .failure()
        .stderr(predicate::str::contains("client_id"));
}
