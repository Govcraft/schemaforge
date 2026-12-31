//! `schemaforge dev`: run the project and keep it in step with its files.
//!
//! This process supervises a `schemaforge serve` child. When a schema, policy,
//! or setting is saved, the files are checked against the running database
//! first. Schema changes are then applied inside the running server, so clients
//! stay connected. Anything the server reads only at startup restarts it.

mod check;
mod log;
#[cfg(feature = "postgres")]
mod postgres;
mod server;
mod state;
mod watch;

use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt as _, BufReader};

use self::check::{check, Changes};
use self::server::{Server, ServerCommand};
use self::watch::{WatchedPaths, Watcher};
use super::serve::resolve_custom_policies_dir;
use super::supervised::Outcome;
use crate::cli::{DevArgs, GlobalOpts};
use crate::config::{load_svc_config, resolve_db_params, DbParams};
use crate::error::CliError;
use crate::output::OutputContext;

/// How often to try again while the database cannot be reached.
const DATABASE_RETRY: Duration = Duration::from_secs(2);

pub async fn run(
    args: DevArgs,
    mut global: GlobalOpts,
    output: &OutputContext,
) -> Result<(), CliError> {
    tokio::select! {
        result = develop(&args, &mut global, output) => result,
        // Dropping `develop` stops the server, then the database.
        result = stop_requested() => {
            eprintln!();
            log::info("Stopping.");
            result
        }
    }
}

async fn develop(
    args: &DevArgs,
    global: &mut GlobalOpts,
    output: &OutputContext,
) -> Result<(), CliError> {
    ensure_project(args, global, output)?;
    let config = load_svc_config(global)?;
    let port = args.port.unwrap_or(config.service.port);
    ensure_port_is_free(port)?;

    let project = std::path::absolute(".").map_err(|source| CliError::Io {
        path: ".".into(),
        source,
    })?;
    let state_dir = state::project_state_dir(&project)?;
    let database = Database::open(args, global, &state_dir, output).await?;
    let admin_password = match &args.admin_password {
        Some(password) => password.clone(),
        None => state::admin_password(&state_dir)?,
    };

    let policies = resolve_custom_policies_dir(
        args.custom_dir.as_deref(),
        config
            .custom
            .schema_forge
            .authz
            .custom_policies_dir
            .as_deref(),
    )
    .unwrap_or_else(|| PathBuf::from("policies/custom"));
    let watcher = Watcher::new(WatchedPaths {
        schemas: args.schema_dir.clone(),
        policies,
        files: vec![
            args.role_ranks.clone(),
            global
                .config
                .clone()
                .unwrap_or_else(|| PathBuf::from("config.toml")),
        ],
    });

    let command = ServerCommand {
        program: std::env::current_exe().map_err(|error| CliError::Other(error.to_string()))?,
        args: serve_args(args, global, port),
        envs: serve_envs(args, global, &admin_password),
        port,
        verbose: global.verbose > 0,
    };
    Session {
        args,
        global,
        command,
        watcher,
        server: None,
        pending: None,
        database: &database,
        admin_password: &admin_password,
        announced: false,
        database_down: false,
        restart_needed: false,
        reported_orphans: Vec::new(),
    }
    .run()
    .await
}

/// Resolve on Ctrl+C or a request to terminate.
async fn stop_requested() -> Result<(), CliError> {
    let failed = |error: std::io::Error| CliError::Other(error.to_string());
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
        // Sent when the terminal window closes.
        let mut hangup = signal(SignalKind::hangup()).map_err(failed)?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.map_err(failed),
            _ = terminate.recv() => Ok(()),
            _ = hangup.recv() => Ok(()),
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let mut interrupt = windows::ctrl_c().map_err(failed)?;
        let mut terminate = windows::ctrl_break().map_err(failed)?;
        // Sent when the console window closes, and at sign-out.
        let mut close = windows::ctrl_close().map_err(failed)?;
        let mut shutdown = windows::ctrl_shutdown().map_err(failed)?;
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
            _ = close.recv() => {}
            _ = shutdown.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    tokio::signal::ctrl_c().await.map_err(failed)
}

/// The database the server runs on.
struct Database {
    description: String,
    /// Whether we created it, so its only accounts are ours.
    #[cfg(feature = "postgres")]
    _managed: Option<postgres::DevPostgres>,
    throwaway: bool,
}

impl Database {
    /// Start or select the database and point `global` at it.
    async fn open(
        args: &DevArgs,
        global: &mut GlobalOpts,
        state_dir: &Path,
        output: &OutputContext,
    ) -> Result<Self, CliError> {
        #[cfg(feature = "postgres")]
        if global.db_url.is_none() {
            let storage = if args.keep {
                postgres::Storage::Kept(state_dir.join("postgres"))
            } else {
                postgres::Storage::Ephemeral
            };
            let server =
                postgres::DevPostgres::start(storage, args.postgres_bin.as_deref(), output).await?;
            global.db_url = Some(server.url());
            return Ok(Self {
                description: server.description(),
                throwaway: !args.keep,
                _managed: Some(server),
            });
        }
        let _ = (state_dir, output);

        #[cfg(feature = "postgres")]
        if args.keep {
            return Err(CliError::Config {
                message: "--keep applies to the database dev creates; remove it, or unset \
                          --db-url and SCHEMA_FORGE_DB_URL"
                    .into(),
            });
        }
        let params = resolve_db_params(&load_svc_config(global)?)?;
        if !is_local(&params) && !args.allow_remote_database {
            return Err(CliError::Config {
                message: format!(
                    "{} is not on this machine. `dev` changes the database every time you save \
                     a schema; pass --allow-remote-database if that is what you want.",
                    params.redacted_url()
                ),
            });
        }
        Ok(Self {
            description: params.redacted_url(),
            #[cfg(feature = "postgres")]
            _managed: None,
            throwaway: false,
        })
    }
}

/// Whether the connection certainly stays on this machine.
///
/// Anything that cannot be judged counts as remote: the cost is one flag,
/// against changing a shared database by accident.
fn is_local(params: &DbParams) -> bool {
    let host = match params {
        DbParams::Mssql(mssql) => mssql_host(&mssql.config.url),
        other => reqwest::Url::parse(other.url()).ok().and_then(|url| {
            // PostgreSQL lets a `host` parameter replace the one in the URL.
            let overridden = url
                .query_pairs()
                .any(|(key, _)| key.to_ascii_lowercase().starts_with("host"));
            (!overridden)
                .then(|| url.host_str().map(str::to_ascii_lowercase))
                .flatten()
        }),
    };
    host.is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

fn mssql_host(connection: &str) -> Option<String> {
    let mut hosts = connection.split(';').filter_map(|part| {
        let (key, value) = part.split_once('=')?;
        matches!(
            key.trim().to_ascii_lowercase().as_str(),
            "server" | "data source" | "addr" | "address" | "network address"
        )
        .then(|| value.trim().to_ascii_lowercase())
    });
    let server = hosts.next()?;
    if hosts.next().is_some() {
        return None;
    }
    let server = server.strip_prefix("tcp:").unwrap_or(&server);
    let host = server.split([',', '\\']).next()?.trim();
    Some(match host {
        "." | "(local)" => "localhost".into(),
        host => host.into(),
    })
}

fn ensure_port_is_free(port: u16) -> Result<(), CliError> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map(drop)
        .map_err(|error| CliError::Config {
            message: format!(
                "cannot use port {port}: {error}. Stop the program using it, or pick another \
                 with `schemaforge dev --port <port>`."
            ),
        })
}

/// Offer to scaffold a project when started in an empty directory.
fn ensure_project(
    args: &DevArgs,
    global: &GlobalOpts,
    output: &OutputContext,
) -> Result<(), CliError> {
    if global.config.is_some() || Path::new("config.toml").exists() || args.schema_dir.exists() {
        return Ok(());
    }
    let is_empty = std::fs::read_dir(".")
        .map_err(|source| CliError::Io {
            path: ".".into(),
            source,
        })?
        .flatten()
        .all(|entry| entry.file_name().to_string_lossy().starts_with('.'));
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !is_empty || !interactive {
        return Err(CliError::Config {
            message: "there is no SchemaForge project here. Run this in a folder containing \
                      config.toml and schemas/, or create one with `schemaforge init <name>`."
                .into(),
        });
    }
    let create = dialoguer::Confirm::new()
        .with_prompt("This folder is empty. Create a SchemaForge project here?")
        .default(true)
        .interact()
        .map_err(|error| CliError::Other(error.to_string()))?;
    if !create {
        return Err(CliError::Cancelled);
    }
    super::init::scaffold_current_dir()?;
    output.success("Created a project. Edit schemas/example.schema to make it yours.");
    Ok(())
}

fn serve_args(args: &DevArgs, global: &GlobalOpts, port: u16) -> Vec<OsString> {
    let mut list: Vec<OsString> = vec!["--format".into(), "plain".into()];
    let mut option = |name: &str, value: &Path| {
        list.push(name.into());
        list.push(value.into());
    };
    if let Some(config) = &global.config {
        option("--config", config);
    }
    if let Some(policy) = &global.trust_policy {
        option("--trust-policy", policy);
    }
    if global.no_verify {
        list.push("--no-verify".into());
    }
    list.push("serve".into());
    let mut option = |name: &str, value: OsString| {
        list.push(name.into());
        list.push(value);
    };
    option("--host", "127.0.0.1".into());
    option("--port", port.to_string().into());
    option("--schemas", args.schema_dir.clone().into());
    option("--role-ranks", args.role_ranks.clone().into());
    if let Some(dir) = &args.custom_dir {
        option("--custom-dir", dir.clone().into());
    }
    list.push("--supervised".into());
    list
}

/// Credentials travel in the environment, which other users cannot read.
fn serve_envs(
    args: &DevArgs,
    global: &GlobalOpts,
    admin_password: &str,
) -> Vec<(&'static str, String)> {
    let mut envs = vec![
        ("FORGE_ADMIN_USER", args.admin_user.clone()),
        ("FORGE_ADMIN_PASSWORD", admin_password.to_string()),
    ];
    let database = [
        ("SCHEMA_FORGE_DB_URL", &global.db_url),
        ("SCHEMA_FORGE_DB_NS", &global.db_ns),
        ("SCHEMA_FORGE_DB_NAME", &global.db_name),
    ];
    envs.extend(
        database
            .into_iter()
            .filter_map(|(name, value)| value.clone().map(|value| (name, value))),
    );
    envs
}

struct Session<'a> {
    args: &'a DevArgs,
    global: &'a GlobalOpts,
    command: ServerCommand,
    watcher: Watcher,
    server: Option<Server>,
    /// Destructive steps shown to the user and awaiting their answer.
    pending: Option<Vec<String>>,
    database: &'a Database,
    admin_password: &'a str,
    announced: bool,
    /// Whether the last attempt failed because the database was unreachable.
    database_down: bool,
    /// Whether a file other than a schema changed since the server started.
    restart_needed: bool,
    reported_orphans: Vec<String>,
}

impl Session<'_> {
    async fn run(mut self) -> Result<(), CliError> {
        let mut answers = BufReader::new(tokio::io::stdin()).lines();
        let mut interactive = can_ask();
        self.reload(&[], None).await?;
        loop {
            tokio::select! {
                changed = self.watcher.changed() => {
                    self.pending = None;
                    self.reload(&changed, None).await?;
                }
                // Always read, so that keys pressed before a question was shown
                // are discarded rather than taken as its answer.
                line = answers.next_line(), if interactive => {
                    let Ok(Some(answer)) = line else {
                        interactive = false;
                        continue;
                    };
                    if self.pending.is_none() {
                        continue;
                    }
                    match answer.trim().to_ascii_lowercase().as_str() {
                        "y" | "yes" => {
                            let approved = self.pending.take();
                            self.reload(&[], approved).await?;
                        }
                        "" => {}
                        _ => {
                            self.pending = None;
                            log::info(&format!("Not applied. {}", self.standing()));
                        }
                    }
                }
                () = tokio::time::sleep(DATABASE_RETRY), if self.database_down => {
                    self.reload(&[], None).await?;
                }
                status = exited(&mut self.server) => {
                    self.server = None;
                    log::error(&format!(
                        "The server stopped unexpectedly ({}). Save a file to start it again.",
                        status.map_or("unknown status".into(), |status| status.to_string())
                    ));
                }
            }
        }
    }

    /// Run the current files if they are valid and lose no unapproved data.
    async fn reload(
        &mut self,
        changed: &[PathBuf],
        approved: Option<Vec<String>>,
    ) -> Result<(), CliError> {
        let started = Instant::now();
        self.restart_needed |= changed.iter().any(|path| {
            path.extension()
                .is_none_or(|extension| extension != "schema")
        });
        let changes = match check(self.args, self.global).await {
            Ok(changes) => {
                self.database_down = false;
                changes
            }
            Err(CliError::Backend(schema_forge_backend::BackendError::ConnectionError {
                message,
            })) => {
                if !self.database_down {
                    self.database_down = true;
                    log::warning(&message);
                    log::detail("Trying again until the database answers.");
                }
                return Ok(());
            }
            Err(error) => {
                self.database_down = false;
                self.report_invalid(&error);
                return Ok(());
            }
        };
        let destructive = !changes.destructive.is_empty();
        // An approval covers only the steps that were on screen.
        if destructive
            && !self.args.allow_destructive_migrations
            && approved.as_ref() != Some(&changes.destructive)
        {
            self.ask_about_data_loss(&changes);
            self.pending = Some(changes.destructive);
            return Ok(());
        }

        if let (Some(server), false) = (&mut self.server, self.restart_needed) {
            match server.update_schemas(destructive).await {
                Outcome::Applied => {
                    log::info(&format!(
                        "{}  live in {:.1}s",
                        headline(&changes, changed),
                        started.elapsed().as_secs_f32()
                    ));
                    self.report_orphans(&changes);
                    return Ok(());
                }
                Outcome::Refused { message } => {
                    log::error(&message);
                    log::detail(self.standing());
                    return Ok(());
                }
                Outcome::RestartNeeded => {}
            }
        }

        if let Some(server) = self.server.take() {
            server.stop().await;
        }
        self.server = self.command.start(destructive).await?;
        if self.server.is_none() {
            log::detail("Nothing is running. Fix the problem above and save.");
            return Ok(());
        }
        self.restart_needed = false;
        if self.announced {
            log::info(&format!(
                "{}  restarted in {:.1}s",
                headline(&changes, changed),
                started.elapsed().as_secs_f32()
            ));
        } else {
            self.announce(&changes).await;
        }
        self.report_orphans(&changes);
        Ok(())
    }

    fn standing(&self) -> &'static str {
        if self.server.is_some() {
            "Still running the last working version."
        } else {
            "Nothing is running yet. Fix it and save."
        }
    }

    fn report_invalid(&self, error: &CliError) {
        if let CliError::Parse { failures } = error {
            for failure in failures {
                log::error(&format!("{} has a mistake.", failure.file.display()));
                for report in crate::diagnostic::render_diagnostics(
                    &failure.errors,
                    &failure.source_text,
                    &failure.file.display().to_string(),
                ) {
                    eprintln!("{report:?}");
                }
            }
        } else if let CliError::Config { message } = error {
            log::error(message);
        } else {
            log::error(&error.to_string());
        }
        log::detail(self.standing());
    }

    fn ask_about_data_loss(&self, changes: &Changes) {
        log::warning("This change deletes data:");
        for step in &changes.destructive {
            log::detail(&format!("  {step}"));
        }
        for hint in &changes.rename_hints {
            log::detail(hint);
        }
        log::detail(if can_ask() {
            "Type y and press Enter to apply it, or edit the file and save again."
        } else {
            "Edit the file and save again, or restart dev with --allow-destructive-migrations."
        });
        log::detail(self.standing());
    }

    /// The server keeps schemas it already has, so say so once for each.
    fn report_orphans(&mut self, changes: &Changes) {
        for name in &changes.orphaned {
            if self.reported_orphans.contains(name) {
                continue;
            }
            log::warning(&format!(
                "{name} is not in your schema files, but the database still has it.{}",
                if self.database.throwaway {
                    " Restart dev to clear it."
                } else {
                    ""
                }
            ));
        }
        self.reported_orphans.clone_from(&changes.orphaned);
    }

    async fn announce(&mut self, changes: &Changes) {
        self.announced = true;
        let base = format!("http://127.0.0.1:{}", self.command.port);
        let console = cfg!(feature = "embedded-console").then(|| format!("{base}/console"));
        let sign_in = if self.can_sign_in(&base).await {
            format!("{} / {}", self.args.admin_user, self.admin_password)
        } else {
            "with an account this database already has".into()
        };
        eprintln!();
        match &console {
            Some(url) => eprintln!("  Console   {url}"),
            None => eprintln!("  Server    {base}"),
        }
        eprintln!("  Sign in   {sign_in}");
        eprintln!("  Database  {}", self.database.description);
        eprintln!("  Schemas   {}", changes.schema_count);
        eprintln!();
        eprintln!(
            "  Watching {}, policies, and settings. Press Ctrl+C to stop.",
            self.args.schema_dir.display()
        );
        eprintln!();
        if let Some(url) = console.filter(|_| !self.args.no_open) {
            open_browser(&url);
        }
    }

    /// An existing database keeps its own accounts, so test ours rather than
    /// print a password that does not work.
    async fn can_sign_in(&self, base: &str) -> bool {
        let Ok(client) = server::local_client() else {
            return false;
        };
        client
            .post(format!("{base}/api/v1/forge/auth/login"))
            .json(&serde_json::json!({
                "username": self.args.admin_user,
                "password": self.admin_password,
            }))
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }
}

/// Whether someone can answer a question here. Reading the terminal from a
/// background job (`schemaforge dev &`) would suspend this process.
fn can_ask() -> bool {
    let stdin = std::io::stdin();
    #[cfg(unix)]
    if rustix::termios::tcgetpgrp(&stdin).ok() != Some(rustix::process::getpgrp()) {
        return false;
    }
    stdin.is_terminal()
}

/// Resolve when the running server exits; never while there is none.
async fn exited(server: &mut Option<Server>) -> Option<std::process::ExitStatus> {
    match server {
        Some(server) => server.wait().await,
        None => std::future::pending().await,
    }
}

fn headline(changes: &Changes, changed: &[PathBuf]) -> String {
    const SHOWN: usize = 3;
    let items: Vec<String> = if changes.summary.is_empty() {
        changed
            .iter()
            .map(|path| format!("{} saved", path.display()))
            .collect()
    } else {
        changes.summary.clone()
    };
    let mut text = items[..items.len().min(SHOWN)].join("; ");
    if items.len() > SHOWN {
        text.push_str(&format!("; and {} more", items.len() - SHOWN));
    }
    text
}

/// Best effort: the address is printed as well.
fn open_browser(url: &str) {
    let has_display = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // Over SSH or without a display, an opener could take over the terminal.
    if !std::io::stderr().is_terminal() || has_display("SSH_CONNECTION") {
        return;
    }
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut command = std::process::Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if has_display("DISPLAY") || has_display("WAYLAND_DISPLAY") {
        std::process::Command::new("xdg-open")
    } else {
        return;
    };
    let null = std::process::Stdio::null;
    let spawned = command
        .arg(url)
        .stdin(null())
        .stdout(null())
        .stderr(null())
        .spawn();
    if let Ok(mut opener) = spawned {
        std::thread::spawn(move || opener.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PostgresParams;

    fn postgres(url: &str) -> DbParams {
        DbParams::Postgres(PostgresParams { url: url.into() })
    }

    #[test]
    fn only_loopback_databases_are_local() {
        for url in [
            "postgres://u:p@localhost:5432/db",
            "postgres://u:p@127.0.0.1/db?sslmode=disable",
            "postgres://u:p@[::1]/db",
        ] {
            assert!(is_local(&postgres(url)), "{url}");
        }
        for url in [
            "postgres://u:p@db.example.com/db",
            "postgres://u:p@localhost.example.com/db",
            "postgres://u:p@localhost/db?host=db.example.com",
            "postgres://u:p@localhost/db?hostaddr=10.0.0.1",
            "postgres:///db",
            "not a url",
        ] {
            assert!(!is_local(&postgres(url)), "{url}");
        }
    }

    #[test]
    fn sql_server_host_is_extracted() {
        let host = |text: &str| mssql_host(text);
        assert_eq!(host("Server=localhost;Database=x").unwrap(), "localhost");
        assert_eq!(host("Server=tcp:127.0.0.1,1433").unwrap(), "127.0.0.1");
        assert_eq!(host("Data Source=.\\SQLEXPRESS").unwrap(), "localhost");
        assert_eq!(host("server=db.example.com").unwrap(), "db.example.com");
        assert_eq!(host("Server=localhost;Data Source=remote"), None);
        assert_eq!(host("Database=x"), None);
    }

    #[test]
    fn headline_prefers_schema_changes_and_stays_short() {
        let saved = [PathBuf::from("policies/custom/a.cedar")];
        let mut changes = Changes::default();
        assert_eq!(headline(&changes, &saved), "policies/custom/a.cedar saved");
        changes.summary = ["A", "B", "C", "D", "E"].map(String::from).to_vec();
        assert_eq!(headline(&changes, &saved), "A; B; C; and 2 more");
    }

    #[test]
    fn busy_port_names_the_flag_that_fixes_it() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = ensure_port_is_free(port).unwrap_err().to_string();
        assert!(error.contains("--port"), "{error}");
    }
}
