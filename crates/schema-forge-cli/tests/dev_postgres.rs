//! `schemaforge dev` against the PostgreSQL server it manages itself.
//!
//! Ignored by default: the first run downloads PostgreSQL, and PostgreSQL
//! refuses to run as root.
#![cfg(feature = "postgres")]

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_schemaforge"));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
        }
        let process = command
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
        assert!(request_stop(self.process.id()));
        let status = self.wait_for_exit().expect("dev did not stop");
        assert!(status.success(), "{}", self.log());
    }

    fn wait_for_exit(&mut self) -> Option<ExitStatus> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(status) = self.process.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for Dev {
    fn drop(&mut self) {
        // Only finds a live process when an assertion failed.
        if self.process.try_wait().is_ok_and(|status| status.is_none()) {
            request_stop(self.process.id());
            if self.wait_for_exit().is_none() {
                let _ = self.process.kill();
            }
        }
    }
}

#[cfg(unix)]
fn request_stop(pid: u32) -> bool {
    Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .is_ok_and(|status| status.success())
}

/// Ctrl+Break is the only console event that can target another process group.
#[cfg(windows)]
fn request_stop(pid: u32) -> bool {
    use windows_sys::Win32::System::Console::{GenerateConsoleCtrlEvent, CTRL_BREAK_EVENT};
    // SAFETY: takes plain integers. `pid` leads the group made in `Dev::start`.
    unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) != 0 }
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
    dev.wait_for_log("task.schema has a mistake");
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
    dev.wait_for_log("Task: renamed owner to assignee  live");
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads PostgreSQL and cannot run as root"]
async fn schemas_change_together_without_disconnecting_clients() {
    let parent = tempfile::tempdir().unwrap();
    let project = project(parent.path());
    let mut dev = Dev::start(&project, &[]);
    let token = token(&dev).await;
    create(&dev, &token, json!({ "title": "Ship it", "owner": "Ann" })).await;
    let mut changes = client()
        .get(format!("{}/api/v1/forge/schemas/events", dev.base))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Each schema refers to the other, so neither could be applied alone.
    fs::write(
        project.join("schemas/task.schema"),
        "schema Task { title: text required owner: text project: -> Project }\n\
         schema Project { name: text required tasks: -> Task[] }\n",
    )
    .unwrap();
    dev.wait_for_log("live in");
    let event = tokio::time::timeout(Duration::from_secs(10), async {
        let mut text = String::new();
        while !text.contains("schemas.changed") {
            let chunk = changes.chunk().await.unwrap().expect("stream closed");
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    });
    event.await.expect("no schema change was announced");
    let task = &entities(&dev, &token).await[0];
    assert_eq!(task["fields"]["title"], "Ship it");
    assert!(task["fields"].as_object().unwrap().contains_key("project"));

    // Existing rows cannot satisfy this, so the working version stays.
    create(&dev, &token, json!({ "title": "Ship it", "owner": "Bob" })).await;
    fs::write(
        project.join("schemas/task.schema"),
        "schema Task { title: text required unique owner: text project: -> Project extra: text }\n\
         schema Project { name: text required tasks: -> Task[] }\n",
    )
    .unwrap();
    dev.wait_for_log("Still running the last working version");
    let tasks = entities(&dev, &token).await;
    assert_eq!(tasks.len(), 2);
    assert!(!tasks[0]["fields"]
        .as_object()
        .unwrap()
        .contains_key("extra"));

    // Webhooks are set up at startup, so this one restarts.
    fs::write(
        project.join("schemas/task.schema"),
        "@webhook schema Task { title: text required owner: text project: -> Project }\n\
         schema Project { name: text required tasks: -> Task[] }\n",
    )
    .unwrap();
    dev.wait_for_log("restarted in");
    assert_eq!(entities(&dev, &token).await.len(), 2);
    dev.stop();
}
