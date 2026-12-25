//! A private PostgreSQL server for `schemaforge dev`.
//!
//! The server is ordinary PostgreSQL, so migrations behave as they will in
//! production. Its binaries are downloaded once, checked against the digests
//! pinned below, and run as the current user on a random loopback port.
//!
//! By default the data directory lives in shared memory where the platform has
//! it, or a temporary directory otherwise, and is deleted on exit. `--keep`
//! places it in the project instead.

use std::fs::{self, File};
use std::io::Write as _;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::state::{create_private_dir, random_secret, write_private_file};
use crate::error::CliError;
use crate::output::OutputContext;

const VERSION: &str = "17.11.0";
const DOWNLOAD_ROOT: &str = "https://github.com/theseus-rs/postgresql-binaries/releases/download";
const USER: &str = "schemaforge";
const INSTANCE_PREFIX: &str = "schemaforge-dev-";
const LOCK_FILE: &str = "owner.lock";
const SETTINGS_FILE: &str = "schemaforge.conf";
/// A new cluster needs about 40 MB. Containers often cap shared memory at 64 MB.
#[cfg(target_os = "linux")]
const MIN_SHARED_MEMORY: u64 = 256 * 1024 * 1024;
/// Leaves another `dev` time to lock the directory it has just created.
const STALE_AFTER: Duration = Duration::from_secs(10);
const START_ATTEMPTS: u32 = 3;

/// Archive for this platform and its SHA-256 digest.
const ARCHIVE: Option<(&str, &str)> = if cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
)) {
    Some((
        "x86_64-unknown-linux-gnu",
        "b7a1ba6bae6499d8296e3e81b0171eecfd1766ca9aaa0057e41ad3e844e5e2e0",
    ))
} else if cfg!(all(
    target_os = "linux",
    target_arch = "aarch64",
    target_env = "gnu"
)) {
    Some((
        "aarch64-unknown-linux-gnu",
        "abffda09209280ec1502b73720dc4d254fb7fff9a072e324926c600a5b16c221",
    ))
} else if cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "musl"
)) {
    Some((
        "x86_64-unknown-linux-musl",
        "81d183c8cd03cd79eb1d1d14ff3d7234e460a20598898ec650672827236dd69a",
    ))
} else if cfg!(all(
    target_os = "linux",
    target_arch = "aarch64",
    target_env = "musl"
)) {
    Some((
        "aarch64-unknown-linux-musl",
        "fa8b09239c2b2adfbf9edc45a1b6386140cb8dfdf222cc53a41647872f4dcdc3",
    ))
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some((
        "x86_64-apple-darwin",
        "e43a81b15e1cfe7f9d8fd79c6d4d0366e9001a5f690e322224dca704656602f7",
    ))
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some((
        "aarch64-apple-darwin",
        "fd4b62794b160e26973a768a1eef3248aef9d2ff23ebd6d884a4299485e28e57",
    ))
} else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some((
        "x86_64-pc-windows-msvc",
        "a013f0e082826f53985c7bc2a0fe1c2dcc47a9f3797023938cf1ff8c9d6d1792",
    ))
} else {
    None
};

/// Where the data lives, and so whether it outlives this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// A new empty database, deleted on exit.
    Ephemeral,
    /// Reuse the database under this directory, creating it on first use.
    Kept(PathBuf),
}

/// A running server. Dropping it stops the server, and deletes its data unless
/// the storage is [`Storage::Kept`].
pub struct DevPostgres {
    bin: PathBuf,
    root: PathBuf,
    port: u16,
    password: String,
    ephemeral: bool,
    in_memory: bool,
    /// Held for our lifetime so a later run can tell this directory is in use.
    lock: Option<File>,
}

impl DevPostgres {
    pub async fn start(
        storage: Storage,
        postgres_bin: Option<&Path>,
        output: &OutputContext,
    ) -> Result<Self, CliError> {
        refuse_root()?;
        let bin = match postgres_bin {
            Some(dir) => check_bin_dir(dir)?,
            None => installed_or_downloaded(output).await?,
        };

        let (base, in_memory) = ephemeral_base();
        remove_stale_instances(&base, &bin);
        let (root, in_memory, ephemeral) = match storage {
            Storage::Ephemeral => {
                let root = base.join(format!("{INSTANCE_PREFIX}{}", random_secret(12)?));
                create_private_dir(&root)?;
                (root, in_memory, true)
            }
            Storage::Kept(root) => {
                if !root.is_dir() {
                    create_private_dir(&root)?;
                }
                (root, false, false)
            }
        };
        let lock = lock_instance(&root)?;
        let mut server = Self {
            password: String::new(),
            bin,
            root,
            port: 0,
            ephemeral,
            in_memory,
            lock: Some(lock),
        };
        // From here on, Drop cleans up after any failure.
        if !ephemeral {
            // The lock was free, so a server still running here is orphaned.
            server.stop();
        }
        server.password = server.load_or_create_password()?;
        if !server.data_dir().join("PG_VERSION").is_file() {
            server.create_cluster(postgres_bin.is_none()).await?;
        }
        server.launch().await?;
        Ok(server)
    }

    pub fn url(&self) -> String {
        format!(
            "postgres://{USER}:{}@127.0.0.1:{}/postgres?sslmode=disable",
            self.password, self.port
        )
    }

    pub fn description(&self) -> String {
        if !self.ephemeral {
            format!("PostgreSQL, data kept in {}", self.root.display())
        } else if self.in_memory {
            "PostgreSQL in memory, erased when you stop".to_string()
        } else {
            "PostgreSQL in a temporary folder, erased when you stop".to_string()
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    fn load_or_create_password(&self) -> Result<String, CliError> {
        let path = self.root.join("password");
        if self.data_dir().join("PG_VERSION").is_file() {
            let password = fs::read_to_string(&path).map_err(|source| CliError::Io {
                path: path.clone(),
                source,
            })?;
            return Ok(password.trim().to_string());
        }
        let password = random_secret(32)?;
        write_private_file(&path, &password)?;
        Ok(password)
    }

    async fn create_cluster(&self, bundled: bool) -> Result<(), CliError> {
        // Initialize beside the final location so an interrupted first run is
        // never mistaken for a usable cluster.
        let staging = self.root.join("data.new");
        if staging.exists() {
            remove_dir(&staging);
        }
        let mut command = self.tool("initdb");
        command
            .arg("--pgdata")
            .arg(&staging)
            .args(["--username", USER, "--auth", "scram-sha-256"])
            .arg("--pwfile")
            .arg(self.root.join("password"))
            .args(["--encoding", "UTF8", "--locale", "C"]);
        if bundled {
            // Correct case mapping for all languages without depending on the
            // locales installed on this machine. Needs PostgreSQL 17.
            command.args([
                "--locale-provider",
                "builtin",
                "--builtin-locale",
                "C.UTF-8",
            ]);
        }
        if self.ephemeral {
            command.args(["--no-sync", "--wal-segsize", "1"]);
        }
        let result = command.output().await.map_err(|error| {
            startup_error(&format!("could not run {}: {error}", self.bin.display()))
        })?;
        if !result.status.success() {
            let reason = String::from_utf8_lossy(&result.stderr);
            return Err(startup_error(reason.trim()));
        }
        let conf = staging.join("postgresql.conf");
        fs::OpenOptions::new()
            .append(true)
            .open(&conf)
            .and_then(|mut file| writeln!(file, "\ninclude = '{SETTINGS_FILE}'"))
            .map_err(|source| CliError::Io { path: conf, source })?;
        let data = self.data_dir();
        rename(&staging, &data).map_err(|source| CliError::Io { path: data, source })
    }

    fn settings(&self) -> String {
        let mut settings = format!(
            "port = {}\nlisten_addresses = '127.0.0.1'\nunix_socket_directories = ''\n\
             synchronous_commit = off\nshared_buffers = 32MB\n",
            self.port
        );
        if self.ephemeral {
            // Nothing survives a crash anyway, so do not pay for durability.
            settings.push_str(
                "fsync = off\nfull_page_writes = off\nmin_wal_size = 2MB\nmax_wal_size = 32MB\n",
            );
        }
        settings
    }

    async fn launch(&mut self) -> Result<(), CliError> {
        let log = self.root.join("postgres.log");
        for _ in 0..START_ATTEMPTS {
            // Another process can take the port before PostgreSQL binds it.
            self.port = free_port()?;
            let settings = self.data_dir().join(SETTINGS_FILE);
            fs::write(&settings, self.settings()).map_err(|source| CliError::Io {
                path: settings,
                source,
            })?;
            let _ = fs::remove_file(&log);
            let status = self
                .tool("pg_ctl")
                .args(["start", "--wait", "--timeout", "60", "--silent"])
                .arg("--pgdata")
                .arg(self.data_dir())
                .arg("--log")
                .arg(&log)
                // The server inherits these; a pipe would never reach its end.
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .map_err(|error| startup_error(&error.to_string()))?;
            if status.success() {
                return Ok(());
            }
        }
        let log = fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<_> = log.lines().collect();
        Err(startup_error(
            &lines[lines.len().saturating_sub(5)..].join("\n"),
        ))
    }

    fn tool(&self, name: &str) -> Command {
        let mut command = Command::new(tool_path(&self.bin, name));
        command
            .env_remove("PGDATA")
            // macOS refuses to start a server that finds no locale here, and
            // we quote the server's messages, so keep them in one language.
            .env("LC_ALL", "C")
            .stdin(Stdio::null());
        command
    }

    fn stop(&self) {
        stop_server(&self.bin, &self.data_dir(), self.ephemeral);
    }
}

impl Drop for DevPostgres {
    fn drop(&mut self) {
        self.stop();
        if self.ephemeral {
            // Windows cannot delete a file that is still open.
            self.lock = None;
            remove_dir(&self.root);
        }
    }
}

fn startup_error(detail: &str) -> CliError {
    let detail = if cfg!(windows) && detail.trim().is_empty() {
        "PostgreSQL exited without a message. It needs the Microsoft Visual C++ \
         Redistributable (x64); install it from https://aka.ms/vs/17/release/vc_redist.x64.exe"
    } else {
        detail
    };
    CliError::Other(format!(
        "the development database did not start: {detail}\n\
         To use another PostgreSQL, pass --db-url for a running server, or \
         --postgres-bin for an installed one."
    ))
}

fn stop_server(bin: &Path, data: &Path, discard: bool) {
    if !data.join("postmaster.pid").exists() {
        return;
    }
    let _ = std::process::Command::new(tool_path(bin, "pg_ctl"))
        .args(["stop", "--wait", "--timeout", "20", "--silent", "--mode"])
        .arg(if discard { "immediate" } else { "fast" })
        .arg("--pgdata")
        .arg(data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Delete a directory, allowing Windows a moment to release open files.
fn remove_dir(path: &Path) {
    for _ in 0..10 {
        if fs::remove_dir_all(path).is_ok() || !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Rename a directory of new files. On Windows a virus scanner may hold some of
/// them open for a moment, which refuses the rename until it has finished.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut retries = if cfg!(windows) { 40 } else { 0 };
    loop {
        match fs::rename(from, to) {
            Err(error)
                if retries > 0
                    && error.kind() == std::io::ErrorKind::PermissionDenied
                    && !to.exists() =>
            {
                retries -= 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            finished => return finished,
        }
    }
}

fn lock_instance(root: &Path) -> Result<File, CliError> {
    let path = root.join(LOCK_FILE);
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|source| CliError::Io { path, source })?;
    file.try_lock().map_err(|_| CliError::Config {
        message: format!(
            "another `schemaforge dev` is using {}; stop it first",
            root.display()
        ),
    })?;
    Ok(file)
}

/// Remove databases left behind by a `dev` process that was killed.
///
/// The operating system releases a lock when its owner dies, so a directory
/// whose lock is free has no owner. The base directory is shared with other
/// users, so only this user's real directories qualify.
fn remove_stale_instances(base: &Path, bin: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let named_like_ours = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(INSTANCE_PREFIX));
        // DirEntry::metadata does not follow symbolic links.
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !named_like_ours || !metadata.is_dir() || !owned_by_current_user(&metadata) {
            continue;
        }
        let path = entry.path();
        let lock = path.join(LOCK_FILE);
        let old_enough = fs::metadata(&lock)
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age >= STALE_AFTER));
        if !old_enough {
            continue;
        }
        let Ok(file) = File::options().write(true).open(&lock) else {
            continue;
        };
        if file.try_lock().is_ok() {
            stop_server(bin, &path.join("data"), true);
            drop(file);
            remove_dir(&path);
        }
    }
}

#[cfg(unix)]
fn owned_by_current_user(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    metadata.uid() == rustix::process::geteuid().as_raw()
}

#[cfg(not(unix))]
fn owned_by_current_user(_metadata: &fs::Metadata) -> bool {
    // The temporary directory is private to each Windows user.
    true
}

#[cfg(unix)]
fn refuse_root() -> Result<(), CliError> {
    if rustix::process::geteuid().is_root() {
        return Err(CliError::Config {
            message: "PostgreSQL refuses to run as root. Run `schemaforge dev` as a normal \
                      user, or pass --db-url for a PostgreSQL server you already run."
                .into(),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn refuse_root() -> Result<(), CliError> {
    // pg_ctl drops administrator rights itself on Windows.
    Ok(())
}

/// Directory for throwaway databases, and whether it is backed by memory.
fn ephemeral_base() -> (PathBuf, bool) {
    #[cfg(target_os = "linux")]
    {
        let shared_memory = Path::new("/dev/shm");
        let has_room = rustix::fs::statvfs(shared_memory)
            .is_ok_and(|stat| stat.f_bavail.saturating_mul(stat.f_frsize) >= MIN_SHARED_MEMORY);
        if has_room && rustix::fs::access(shared_memory, rustix::fs::Access::WRITE_OK).is_ok() {
            return (shared_memory.to_path_buf(), true);
        }
    }
    (std::env::temp_dir(), false)
}

fn free_port() -> Result<u16, CliError> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|error| startup_error(&format!("no local port is available: {error}")))
}

fn tool_path(bin: &Path, name: &str) -> PathBuf {
    bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn check_bin_dir(dir: &Path) -> Result<PathBuf, CliError> {
    for tool in ["initdb", "pg_ctl", "postgres"] {
        if !tool_path(dir, tool).is_file() {
            return Err(CliError::Config {
                message: format!(
                    "--postgres-bin {} does not contain '{tool}'; pass the PostgreSQL \
                     directory holding initdb, pg_ctl, and postgres",
                    dir.display()
                ),
            });
        }
    }
    Ok(dir.to_path_buf())
}

fn cache_dir() -> Result<PathBuf, CliError> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let base = if cfg!(windows) {
        absolute("LOCALAPPDATA")
    } else {
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|home| home.join(".cache")))
    };
    base.map(|base| base.join("schemaforge").join("postgresql"))
        .ok_or_else(|| {
            startup_error("no cache directory; set XDG_CACHE_HOME (LOCALAPPDATA on Windows)")
        })
}

async fn installed_or_downloaded(output: &OutputContext) -> Result<PathBuf, CliError> {
    let Some((target, digest)) = ARCHIVE else {
        return Err(startup_error(
            "no PostgreSQL download is available for this platform",
        ));
    };
    let cache = cache_dir()?;
    // The digest identifies the install, so a new pin never reuses an old one.
    let install = cache.join(format!("{VERSION}-{}", &digest[..12]));
    let bin = install.join("bin");
    if check_bin_dir(&bin).is_ok() {
        return Ok(bin);
    }

    output.status(&format!(
        "Downloading PostgreSQL {VERSION} (first run only)..."
    ));
    let name = format!("postgresql-{VERSION}-{target}");
    let archive = download(&format!("{DOWNLOAD_ROOT}/{VERSION}/{name}.tar.gz")).await?;
    verify_digest(&archive, digest)?;

    fs::create_dir_all(&cache).map_err(|source| CliError::Io {
        path: cache.clone(),
        source,
    })?;
    // Unpack beside the destination, then rename, so that an interrupted or
    // concurrent run never leaves a partial install behind.
    let staging = cache.join(format!(".unpack-{}", random_secret(12)?));
    create_private_dir(&staging)?;
    let unpacked = tokio::task::spawn_blocking({
        let staging = staging.clone();
        move || tar::Archive::new(flate2::read::GzDecoder::new(archive.as_slice())).unpack(staging)
    })
    .await
    .map_err(|error| startup_error(&error.to_string()))?
    .and_then(|()| rename(&staging.join(&name), &install));
    remove_dir(&staging);
    // A concurrent run may have installed the same files first.
    if let (Err(source), Err(_)) = (unpacked, check_bin_dir(&bin)) {
        return Err(CliError::Io {
            path: install,
            source,
        });
    }
    check_bin_dir(&bin)
}

async fn download(url: &str) -> Result<Vec<u8>, CliError> {
    let failed = |error: reqwest::Error| {
        startup_error(&format!("could not download {url}: {}", root_cause(&error)))
    };
    let response = reqwest::Client::builder()
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(failed)?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(failed)?;
    Ok(response.bytes().await.map_err(failed)?.to_vec())
}

fn root_cause(error: &dyn std::error::Error) -> String {
    let mut cause = error;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

fn verify_digest(archive: &[u8], expected: &str) -> Result<(), CliError> {
    let actual: String = Sha256::digest(archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if actual == expected {
        return Ok(());
    }
    Err(startup_error(&format!(
        "the PostgreSQL download was refused because its SHA-256 is {actual}, not {expected}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn altered_download_is_refused() {
        // SHA-256 of the empty string.
        let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        assert!(verify_digest(b"", empty).is_ok());
        let error = verify_digest(b"altered", empty).unwrap_err().to_string();
        assert!(error.contains("refused"), "{error}");
    }

    #[test]
    fn bin_dir_must_hold_the_server_tools() {
        let dir = tempfile::tempdir().unwrap();
        let error = check_bin_dir(dir.path()).unwrap_err().to_string();
        assert!(error.contains("initdb"), "{error}");
        for tool in ["initdb", "pg_ctl", "postgres"] {
            fs::write(tool_path(dir.path(), tool), "").unwrap();
        }
        assert!(check_bin_dir(dir.path()).is_ok());
    }

    #[test]
    fn a_locked_instance_cannot_be_shared() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_instance(dir.path()).unwrap();
        assert!(lock_instance(dir.path()).is_err());
        drop(held);
        assert!(lock_instance(dir.path()).is_ok());
    }

    #[test]
    fn only_abandoned_instances_are_removed() {
        let base = tempfile::tempdir().unwrap();
        let instance = |name: &str, age: Duration| {
            let path = base.path().join(name);
            fs::create_dir(&path).unwrap();
            let lock = File::create(path.join(LOCK_FILE)).unwrap();
            lock.set_modified(std::time::SystemTime::now() - age)
                .unwrap();
            (path, lock)
        };
        let old = STALE_AFTER * 2;
        let (abandoned, _) = instance("schemaforge-dev-abandoned", old);
        let (running, running_lock) = instance("schemaforge-dev-running", old);
        running_lock.try_lock().unwrap();
        let (starting, _) = instance("schemaforge-dev-starting", Duration::ZERO);
        let (unrelated, _) = instance("something-else", old);

        remove_stale_instances(base.path(), Path::new("unused"));

        assert!(!abandoned.exists());
        assert!(running.exists());
        assert!(starting.exists());
        assert!(unrelated.exists());
    }
}
