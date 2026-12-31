//! Run `serve` as a child process and turn its output into short lines.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::log;
use crate::commands::supervised::{Outcome, UpdateSchemas, REPLY_PREFIX};
use crate::error::CliError;

const START_TIMEOUT: Duration = Duration::from_secs(60);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Clients may hold event streams open; do not wait for them for long.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Everything needed to start `serve` again after a change.
pub struct ServerCommand {
    /// Resolved once: rebuilding this binary replaces the file while we run.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub envs: Vec<(&'static str, String)>,
    pub port: u16,
    pub verbose: bool,
}

pub struct Server {
    child: Child,
    /// Carries requests, and asks the server to stop when closed. Kept apart
    /// from `child`, whose `wait` would close it.
    lifeline: Option<ChildStdin>,
    replies: mpsc::UnboundedReceiver<String>,
    /// Set for a deliberate stop, during which the server logs only noise.
    muted: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
}

impl ServerCommand {
    /// Start the server and wait until it answers. On failure the reason has
    /// already been printed, because the child reports it.
    pub async fn start(&self, allow_destructive: bool) -> Result<Option<Server>, CliError> {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        if allow_destructive {
            command.arg("--allow-destructive-migrations");
        }
        let mut child = command
            .envs(self.envs.iter().map(|(name, value)| (name, value)))
            // The child stops when this pipe closes, even if we are killed.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| CliError::Io {
                path: self.program.clone(),
                source,
            })?;
        let lifeline = child.stdin.take();
        let muted = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        let (sender, replies) = mpsc::unbounded_channel();
        if let Some(stdout) = child.stdout.take() {
            readers.push(forward(stdout, self.verbose, muted.clone(), Some(sender)));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(forward(stderr, self.verbose, muted.clone(), None));
        }
        let mut server = Server {
            child,
            lifeline,
            replies,
            muted,
            readers,
        };

        let ready = tokio::time::timeout(START_TIMEOUT, async {
            tokio::select! {
                () = self.answers() => true,
                _ = server.child.wait() => false,
            }
        })
        .await;
        match ready {
            Ok(true) => Ok(Some(server)),
            Ok(false) => {
                server.finish_output().await;
                Ok(None)
            }
            Err(_) => {
                log::error("The server did not answer within 60 seconds.");
                server.stop().await;
                Ok(None)
            }
        }
    }

    async fn answers(&self) {
        let url = format!("http://127.0.0.1:{}/health", self.port);
        // A proxy from the environment must not intercept loopback requests.
        let Ok(client) = local_client() else {
            return std::future::pending().await;
        };
        loop {
            if client
                .get(&url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Client for our own server on the loopback interface.
pub fn local_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        // Requests are plain HTTP. Loading the system's certificates would fail
        // on machines that have none.
        .tls_certs_only([])
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
}

impl Server {
    /// Have the running server apply its schema files again. A server that
    /// does not answer needs a restart.
    pub async fn update_schemas(&mut self, allow_destructive: bool) -> Outcome {
        let answer = tokio::time::timeout(UPDATE_TIMEOUT, async {
            let mut request = serde_json::to_string(&UpdateSchemas { allow_destructive }).ok()?;
            request.push('\n');
            let lifeline = self.lifeline.as_mut()?;
            lifeline.write_all(request.as_bytes()).await.ok()?;
            lifeline.flush().await.ok()?;
            serde_json::from_str(&self.replies.recv().await?).ok()
        });
        answer
            .await
            .ok()
            .flatten()
            .unwrap_or(Outcome::RestartNeeded)
    }

    pub async fn wait(&mut self) -> Option<ExitStatus> {
        let status = self.child.wait().await.ok();
        self.finish_output().await;
        status
    }

    pub async fn stop(mut self) {
        self.muted.store(true, Ordering::Relaxed);
        drop(self.lifeline.take());
        if tokio::time::timeout(STOP_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        self.finish_output().await;
    }

    async fn finish_output(&mut self) {
        for reader in self.readers.drain(..) {
            let _ = reader.await;
        }
    }
}

fn forward(
    stream: impl AsyncRead + Unpin + Send + 'static,
    verbose: bool,
    muted: Arc<AtomicBool>,
    replies: Option<mpsc::UnboundedSender<String>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let (Some(replies), Some(reply)) = (&replies, line.strip_prefix(REPLY_PREFIX)) {
                let _ = replies.send(reply.to_owned());
            } else if !muted.load(Ordering::Relaxed) {
                log::server_line(&line, verbose);
            }
        }
    })
}
