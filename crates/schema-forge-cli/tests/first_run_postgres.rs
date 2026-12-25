//! The documented first run, end to end: `init`, `serve`, sign in, use the API.
//!
//! The scaffold is used as generated. Only the database URL is replaced, so a
//! file or setting that `serve` requires and `init` omits fails here.
#![cfg(feature = "postgres")]

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SCAFFOLD_URL: &str = "postgres://postgres:postgres@localhost:5432/postgres";
const PASSWORD: &str = "first-run-password";

fn schemaforge(project: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_schemaforge"));
    command
        .current_dir(project)
        // Keep the developer's own configuration and cached token out of it.
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", project);
    command
}

fn run(project: &Path, args: &[&str]) -> (bool, String) {
    let output = schemaforge(project).args(args).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

struct Server {
    child: Child,
    log: std::path::PathBuf,
    url: String,
}

impl Server {
    fn start(project: &Path, extra: &[&str]) -> Self {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
            .to_string();
        let log = project.join("serve.log");
        let file = fs::File::create(&log).unwrap();
        let child = schemaforge(project)
            .args(["serve", "-p", &port])
            .args(extra)
            .stdout(file.try_clone().unwrap())
            .stderr(Stdio::from(file))
            .spawn()
            .unwrap();
        let mut server = Self {
            child,
            log,
            url: format!("http://127.0.0.1:{port}"),
        };
        server.wait_until_listening(&port);
        server
    }

    fn wait_until_listening(&mut self, port: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("serve exited with {status}:\n{}", self.output());
            }
            assert!(Instant::now() < deadline, "timed out:\n{}", self.output());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn output(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires an empty disposable PostgreSQL schema"]
fn scaffolded_project_starts_and_accepts_a_login() {
    let database = std::env::var("SCHEMAFORGE_TEST_POSTGRES_FIRST_RUN_URL")
        .expect("SCHEMAFORGE_TEST_POSTGRES_FIRST_RUN_URL");
    let dir = tempfile::tempdir().unwrap();
    let (ok, text) = run(dir.path(), &["init", "app"]);
    assert!(ok, "{text}");
    let project = dir.path().join("app");
    let config = project.join("config.toml");
    let scaffold = fs::read_to_string(&config).unwrap();
    assert!(scaffold.contains(SCAFFOLD_URL));
    fs::write(&config, scaffold.replace(SCAFFOLD_URL, &database)).unwrap();

    // A mistyped relation is refused without leaving anything behind.
    let task = project.join("schemas/task.schema");
    fs::write(&task, "schema Task { title: text owner: -> Contcat }").unwrap();
    for command in ["apply", "serve"] {
        let (ok, text) = run(&project, &[command]);
        assert!(!ok, "{command} accepted a missing relation target");
        assert!(text.contains("did you mean 'Contact'?"), "{text}");
    }
    fs::write(&task, "schema Task { title: text owner: -> Contact }").unwrap();
    let (ok, text) = run(&project, &["apply"]);
    assert!(ok, "correcting the typo must need no --force: {text}");

    let server = Server::start(&project, &[]);
    assert!(
        server.output().contains("No user accounts exist"),
        "{}",
        server.output()
    );
    drop(server);

    let server = Server::start(&project, &["--admin-password", PASSWORD]);
    let password = project.join("password");
    fs::write(&password, PASSWORD).unwrap();
    let login = schemaforge(&project)
        .args(["login", "--server", &server.url, "-u", "admin"])
        .arg("--password-stdin")
        .stdin(fs::File::open(&password).unwrap())
        .output()
        .unwrap();
    assert!(
        login.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&login.stderr),
        server.output()
    );
    let (ok, text) = run(
        &project,
        &[
            "entity",
            "create",
            "Contact",
            "--server",
            &server.url,
            "--set",
            "name=Ann",
            "--set",
            "email=ann@example.com",
        ],
    );
    assert!(ok, "{text}");
}
