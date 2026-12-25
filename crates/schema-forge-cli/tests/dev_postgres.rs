//! `schemaforge dev` against the PostgreSQL server it manages itself.
//!
//! Ignored by default: the first run downloads PostgreSQL, and PostgreSQL
//! refuses to run as root.
#![cfg(all(unix, feature = "postgres"))]

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const PASSWORD: &str = "dev-test-password";

struct Dev {
    process: Child,
    base: String,
    log: std::path::PathBuf,
}

impl Dev {
    fn start(project: &Path, flags: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = project.join("dev.log");
        let process = Command::new(env!("CARGO_BIN_EXE_schemaforge"))
            .args(["dev", "--port", &port.to_string()])
            .args(["--admin-password", PASSWORD])
            .args(flags)
            .env_remove("SCHEMA_FORGE_DB_URL")
            .current_dir(project)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut dev = Self {
            process,
            base: format!("http://127.0.0.1:{port}"),
            log,
        };
        dev.wait_for_log("Press Ctrl+C to stop");
        dev
    }

    fn wait_for_log(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(90);
        while !self.log().contains(text) {
            assert!(Instant::now() < deadline, "no {text:?} in:\n{}", self.log());
            assert!(
                self.process.try_wait().unwrap().is_none(),
                "dev exited:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }

    /// Stop as a terminal or process manager would, letting it clean up.
    fn stop(mut self) {
        let signalled = Command::new("kill")
            .args(["-TERM", &self.process.id().to_string()])
            .status()
            .unwrap();
        assert!(signalled.success());
        assert!(self.process.wait().unwrap().success(), "{}", self.log());
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        // Only reached with a live process when an assertion failed.
        let _ = Command::new("kill")
            .args(["-TERM", &self.process.id().to_string()])
            .stderr(Stdio::null())
            .status();
        let _ = self.process.wait();
    }
}

async fn token(dev: &Dev) -> String {
    let body: Value = client()
        .post(format!("{}/api/v1/forge/auth/login", dev.base))
        .json(&json!({ "username": "admin", "password": PASSWORD }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    body["token"].as_str().unwrap().to_owned()
}

async fn entities(dev: &Dev, token: &str) -> Vec<Value> {
    let body: Value = client()
        .get(format!("{}/api/v1/forge/schemas/Task/entities", dev.base))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    body["entities"].as_array().unwrap().clone()
}

async fn create(dev: &Dev, token: &str, fields: Value) {
    client()
        .post(format!("{}/api/v1/forge/schemas/Task/entities", dev.base))
        .bearer_auth(token)
        .json(&json!({ "fields": fields }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
}

fn client() -> reqwest::Client {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn project(parent: &Path) -> std::path::PathBuf {
    let status = Command::new(env!("CARGO_BIN_EXE_schemaforge"))
        .args(["init", "app"])
        .current_dir(parent)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let project = parent.join("app");
    fs::remove_file(project.join("schemas/example.schema")).unwrap();
    save(&project, "title: text required owner: text");
    project
}

fn save(project: &Path, fields: &str) {
    fs::write(
        project.join("schemas/task.schema"),
        format!("schema Task {{ {fields} }}\n"),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads PostgreSQL and cannot run as root"]
async fn saved_changes_migrate_live_data_and_bad_saves_leave_the_server_running() {
    let parent = tempfile::tempdir().unwrap();
    let project = project(parent.path());
    let mut dev = Dev::start(&project, &[]);
    let token = token(&dev).await;
    create(&dev, &token, json!({ "title": "Ship it", "owner": "Ann" })).await;

    save(&project, "title: text required owner: txet");
    dev.wait_for_log("schemas/task.schema has a mistake");
    assert_eq!(entities(&dev, &token).await.len(), 1);

    // Dropping a field needs an answer, which nobody can give here.
    save(&project, "title: text required assignee: text");
    dev.wait_for_log("This change deletes data");
    dev.wait_for_log("add @renamed_from(\"owner\") to assignee");
    assert_eq!(entities(&dev, &token).await[0]["fields"]["owner"], "Ann");

    // The earlier token still works because the signing key is unchanged.
    save(
        &project,
        "title: text required assignee: text @renamed_from(\"owner\")",
    );
    dev.wait_for_log("Task: renamed owner to assignee  reloaded");
    assert_eq!(entities(&dev, &token).await[0]["fields"]["assignee"], "Ann");
    assert!(!dev.log().contains("ForgeInvitation"), "{}", dev.log());
    dev.stop();

    let dev = Dev::start(&project, &[]);
    assert!(entities(&dev, &token).await.is_empty());
    dev.stop();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads PostgreSQL and cannot run as root"]
async fn kept_database_survives_a_restart() {
    let parent = tempfile::tempdir().unwrap();
    let project = project(parent.path());
    let dev = Dev::start(&project, &["--keep"]);
    let token = token(&dev).await;
    create(&dev, &token, json!({ "title": "Kept", "owner": null })).await;
    dev.stop();

    let dev = Dev::start(&project, &["--keep"]);
    assert_eq!(entities(&dev, &token).await[0]["fields"]["title"], "Kept");
    dev.stop();
}
