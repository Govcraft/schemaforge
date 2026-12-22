//! Split WAL reader / serialized `BEGIN IMMEDIATE` writer engine for SQLite.
//!
//! Handles all four SQLite deployment modes cleanly behind one [`SqliteEngine`] handle:
//! - **File**: dedicated single-connection writer (`max_connections(1)` + async mutex)
//!   paired with a concurrent read-only WAL pool (`PRAGMA query_only = ON`).
//! - **Memory**: single unified non-evicting connection (`min_connections(1)`,
//!   `max_connections(1)`, `idle_timeout(None)`, `max_lifetime(None)`) so `:memory:`
//!   never fragments across connections or wipes on idle.
//! - **ReadOnlyFile**: `read_only(true)`, `create_if_missing(false)`, `PRAGMA query_only = ON`,
//!   no WAL header mutation, no bookkeeping bootstrap.
//! - **AbsentReadOnly**: represents `connect_read_only` against a missing file path or
//!   `:memory:` — creates zero files on disk and reports an empty schema registry.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use schema_forge_backend::error::BackendError;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteSynchronous,
};
use sqlx::Transaction;
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::error::{map_migration_error, map_write_error};

/// Default concurrent reader pool size for WAL file-backed databases.
const DEFAULT_MAX_READERS: u32 = 8;

/// Default busy timeout for cross-process writer coordination.
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct WriterState {
    /// Tracks whether `PRAGMA foreign_keys = ON` is currently guaranteed on the
    /// single writer connection. Cleared *before* turning FKs off for a 12-step
    /// table rebuild so even a cancelled future triggers automatic re-enabling
    /// before the very next write transaction begins.
    fk_enforced: bool,
}

#[derive(Debug)]
enum EngineMode {
    File {
        writer: SqlitePool,
        reader: SqlitePool,
        writer_state: Arc<Mutex<WriterState>>,
    },
    Memory {
        pool: SqlitePool,
        writer_state: Arc<Mutex<WriterState>>,
    },
    ReadOnlyFile {
        reader: SqlitePool,
    },
    AbsentReadOnly,
}

/// Concurrency-safe SQLite connection engine shared by [`crate::SqliteBackend`],
/// revocation stores, and tests.
#[derive(Clone, Debug)]
pub struct SqliteEngine {
    mode: Arc<EngineMode>,
}

/// Active read transaction pinned to a consistent WAL snapshot (`BEGIN DEFERRED`).
pub struct SqliteReadTx {
    tx: Transaction<'static, sqlx::Sqlite>,
}

impl SqliteReadTx {
    /// Finish the read transaction cleanly.
    pub async fn commit(self) -> Result<(), BackendError> {
        self.tx
            .commit()
            .await
            .map_err(|err| BackendError::QueryError {
                message: format!("failed to finish SQLite read transaction: {err}"),
            })
    }
}

/// Active serialized write transaction started with `BEGIN IMMEDIATE`.
///
/// Holds the in-process writer mutex for its entire lifetime so concurrent
/// Tokio tasks queue cleanly without `SQLITE_BUSY` lock-upgrade deadlocks.
pub struct SqliteWriteTx {
    // Declare `tx` before `_guard` so drop order returns the connection and
    // queues rollback before releasing the serialized writer mutex.
    tx: Transaction<'static, sqlx::Sqlite>,
    _guard: OwnedMutexGuard<WriterState>,
}

impl SqliteWriteTx {
    /// Commit the write transaction and release the writer lock.
    pub async fn commit(self) -> Result<(), BackendError> {
        self.tx
            .commit()
            .await
            .map_err(|err| map_write_error(err, "", "commit SQLite transaction"))
    }

    /// Explicitly roll back the write transaction and release the writer lock.
    pub async fn rollback(self) -> Result<(), BackendError> {
        self.tx
            .rollback()
            .await
            .map_err(|err| BackendError::QueryError {
                message: format!("failed to roll back SQLite transaction: {err}"),
            })
    }
}

/// Active serialized 12-step rebuild transaction started with `BEGIN IMMEDIATE`
/// after disabling `PRAGMA foreign_keys = OFF` outside the transaction.
///
/// Calling [`Self::commit`] or [`Self::rollback`] immediately restores
/// `PRAGMA foreign_keys = ON`. If dropped without finishing (e.g., early `?`
/// or task cancellation), `fk_enforced` remains `false` so the next write
/// automatically restores `PRAGMA foreign_keys = ON` before starting.
pub struct SqliteRebuildTx {
    // Declare `tx` before `guard` so drop order returns the connection and
    // queues rollback before releasing the serialized writer mutex.
    tx: Transaction<'static, sqlx::Sqlite>,
    writer: SqlitePool,
    guard: OwnedMutexGuard<WriterState>,
}

impl SqliteRebuildTx {
    /// Commit the rebuild transaction and restore `PRAGMA foreign_keys = ON`.
    pub async fn commit(mut self) -> Result<(), BackendError> {
        let res = self
            .tx
            .commit()
            .await
            .map_err(|err| map_migration_error(err, "commit SQLite rebuild transaction"));
        SqliteEngine::restore_foreign_keys(&self.writer, &mut self.guard).await;
        res
    }

    /// Roll back the rebuild transaction and restore `PRAGMA foreign_keys = ON`.
    pub async fn rollback(mut self) -> Result<(), BackendError> {
        let res = self
            .tx
            .rollback()
            .await
            .map_err(|err| BackendError::QueryError {
                message: format!("failed to roll back SQLite rebuild transaction: {err}"),
            });
        SqliteEngine::restore_foreign_keys(&self.writer, &mut self.guard).await;
        res
    }
}

macro_rules! impl_tx_traits {
    ($($ty:ident),+ $(,)?) => {
        $(
            impl Deref for $ty {
                type Target = SqliteConnection;
                fn deref(&self) -> &Self::Target {
                    &self.tx
                }
            }
            impl DerefMut for $ty {
                fn deref_mut(&mut self) -> &mut Self::Target {
                    &mut self.tx
                }
            }
            impl fmt::Debug for $ty {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(concat!(stringify!($ty), "(..)"))
                }
            }
        )+
    };
}

impl_tx_traits!(SqliteReadTx, SqliteWriteTx, SqliteRebuildTx);

/// Commit `tx` when `outcome` is `Ok`, or explicitly roll back on `Err`.
pub(crate) async fn finish_write<T, E: From<BackendError>>(
    tx: SqliteWriteTx,
    outcome: Result<T, E>,
) -> Result<T, E> {
    match outcome {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(err) => {
            let _ = tx.rollback().await;
            Err(err)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileOpenMode {
    CreateOrWrite,
    ExistingWrite,
    ReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedTarget {
    Memory,
    File {
        path: PathBuf,
        open_mode: FileOpenMode,
    },
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&s[prefix.len()..])
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decode a SQLite URI path segment (e.g. `file:./project%20data.db`).
fn percent_decode_path(raw: &str) -> Result<String, BackendError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(sanitized_connect_error());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(sanitized_connect_error)?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(sanitized_connect_error)?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(sanitized_connect_error());
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return Err(sanitized_connect_error());
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| sanitized_connect_error())
}

/// Parse a SQLite URL (`sqlite::memory:`, `sqlite:///abs.db`, `sqlite://./rel.db`,
/// `sqlite:rel.db`, `file:...`, or `:memory:`) without leaking raw input on error.
fn parse_sqlite_target(url: &str) -> Result<ParsedTarget, BackendError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(sanitized_connect_error());
    }
    if trimmed.eq_ignore_ascii_case(":memory:") {
        return Ok(ParsedTarget::Memory);
    }

    let rest = ["sqlite://", "sqlite:", "file://", "file:"]
        .into_iter()
        .find_map(|prefix| strip_prefix_ignore_ascii_case(trimmed, prefix))
        .ok_or_else(sanitized_connect_error)?;

    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (raw_path, query) = match without_fragment.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (without_fragment, None),
    };

    let mut is_memory = raw_path.eq_ignore_ascii_case(":memory:");
    let mut open_mode = FileOpenMode::CreateOrWrite;
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.eq_ignore_ascii_case("mode") {
                    if v.eq_ignore_ascii_case("memory") {
                        is_memory = true;
                    } else if v.eq_ignore_ascii_case("ro") {
                        open_mode = FileOpenMode::ReadOnly;
                    } else if v.eq_ignore_ascii_case("rw") {
                        open_mode = FileOpenMode::ExistingWrite;
                    } else if v.eq_ignore_ascii_case("rwc") {
                        open_mode = FileOpenMode::CreateOrWrite;
                    }
                }
            }
        }
    }

    if is_memory {
        return Ok(ParsedTarget::Memory);
    }
    if raw_path.is_empty() {
        return Err(sanitized_connect_error());
    }

    let decoded_path = percent_decode_path(raw_path)?;
    Ok(ParsedTarget::File {
        path: PathBuf::from(decoded_path),
        open_mode,
    })
}

fn sanitized_connect_error() -> BackendError {
    BackendError::ConnectionError {
        message: "failed to connect to SQLite; check the database URL, path permissions, and parent directory".into(),
    }
}

fn base_options(cache_size: &'static str) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .busy_timeout(DEFAULT_BUSY_TIMEOUT)
        .foreign_keys(true)
        // Disable sqlx's client-side statement cache: `sqlx-sqlite` retains
        // the prepare-time column vector across re-uses and panics if SQLite
        // auto-reprepares a `SELECT *`/`RETURNING *` after DDL adds columns.
        .statement_cache_capacity(0)
        .pragma("temp_store", "MEMORY")
        .pragma("cache_size", cache_size)
}

fn writer_file_options(path: &Path, create_if_missing: bool) -> SqliteConnectOptions {
    base_options("-64000")
        .filename(path)
        .create_if_missing(create_if_missing)
        .read_only(false)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .pragma("wal_autocheckpoint", "1000")
        .pragma("recursive_triggers", "OFF")
        .pragma("legacy_alter_table", "OFF")
}

fn reader_file_options(path: &Path) -> SqliteConnectOptions {
    base_options("-16000")
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .pragma("query_only", "ON")
}

fn memory_options() -> SqliteConnectOptions {
    base_options("-32000")
        .in_memory(true)
        .create_if_missing(true)
        .read_only(false)
        .pragma("recursive_triggers", "OFF")
        .pragma("legacy_alter_table", "OFF")
}

impl SqliteEngine {
    /// Connect to a SQLite database (file or `:memory:`) with WAL concurrency.
    pub async fn connect(url: &str) -> Result<Self, BackendError> {
        let target = parse_sqlite_target(url)?;
        match target {
            ParsedTarget::Memory => Self::connect_in_memory().await,
            ParsedTarget::File {
                path,
                open_mode: FileOpenMode::ReadOnly,
            } => Self::open_read_only_file(&path).await,
            ParsedTarget::File { path, open_mode } => {
                let create_if_missing = open_mode == FileOpenMode::CreateOrWrite;
                // Single persistent writer establishes WAL mode and serializes all writes.
                let writer = SqlitePoolOptions::new()
                    .min_connections(1)
                    .max_connections(1)
                    .idle_timeout(None)
                    .max_lifetime(None)
                    .test_before_acquire(false)
                    .connect_with(writer_file_options(&path, create_if_missing))
                    .await
                    .map_err(|_| sanitized_connect_error())?;

                // Ensure the database file and WAL header are materialized before opening readers.
                sqlx::query("PRAGMA foreign_keys = ON;")
                    .execute(&writer)
                    .await
                    .map_err(|_| sanitized_connect_error())?;

                let reader = SqlitePoolOptions::new()
                    .max_connections(DEFAULT_MAX_READERS)
                    .connect_with(reader_file_options(&path))
                    .await
                    .map_err(|_| sanitized_connect_error())?;

                Ok(Self {
                    mode: Arc::new(EngineMode::File {
                        writer,
                        reader,
                        writer_state: Arc::new(Mutex::new(WriterState { fk_enforced: true })),
                    }),
                })
            }
        }
    }

    /// Connect for read-only inspection or migration planning without creating files
    /// or bookkeeping tables.
    ///
    /// If `url` points to a missing file path or `:memory:`, returns an
    /// `AbsentReadOnly` handle without creating files or allowing writes.
    pub async fn connect_read_only(url: &str) -> Result<Self, BackendError> {
        let target = parse_sqlite_target(url)?;
        match target {
            ParsedTarget::Memory => Ok(Self {
                mode: Arc::new(EngineMode::AbsentReadOnly),
            }),
            ParsedTarget::File { path, .. } => {
                let exists = path.try_exists().map_err(|_| sanitized_connect_error())?;
                if !exists {
                    return Ok(Self {
                        mode: Arc::new(EngineMode::AbsentReadOnly),
                    });
                }
                Self::open_read_only_file(&path).await
            }
        }
    }

    async fn open_read_only_file(path: &Path) -> Result<Self, BackendError> {
        let reader = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(reader_file_options(path))
            .await
            .map_err(|_| sanitized_connect_error())?;
        Ok(Self {
            mode: Arc::new(EngineMode::ReadOnlyFile { reader }),
        })
    }

    /// Connect to a fresh, isolated, non-evicting in-memory SQLite database.
    pub async fn connect_in_memory() -> Result<Self, BackendError> {
        let pool = SqlitePoolOptions::new()
            .min_connections(1)
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            // Never discard the sole `:memory:` connection on a cancelled acquire.
            .test_before_acquire(false)
            .connect_with(memory_options())
            .await
            .map_err(|_| sanitized_connect_error())?;
        Ok(Self {
            mode: Arc::new(EngineMode::Memory {
                pool,
                writer_state: Arc::new(Mutex::new(WriterState { fk_enforced: true })),
            }),
        })
    }

    /// Whether this engine forbids writes (`ReadOnlyFile` or `AbsentReadOnly`).
    pub fn is_read_only(&self) -> bool {
        matches!(
            *self.mode,
            EngineMode::ReadOnlyFile { .. } | EngineMode::AbsentReadOnly
        )
    }

    /// Whether this engine represents a non-existent file opened via [`Self::connect_read_only`].
    pub fn is_absent_read_only(&self) -> bool {
        matches!(*self.mode, EngineMode::AbsentReadOnly)
    }

    fn require_writer(&self) -> Result<(&SqlitePool, &Arc<Mutex<WriterState>>), BackendError> {
        match &*self.mode {
            EngineMode::File {
                writer,
                writer_state,
                ..
            } => Ok((writer, writer_state)),
            EngineMode::Memory {
                pool, writer_state, ..
            } => Ok((pool, writer_state)),
            EngineMode::ReadOnlyFile { .. } | EngineMode::AbsentReadOnly => {
                Err(BackendError::ConnectionError {
                    message: "cannot perform write operation on a read-only SQLite connection"
                        .into(),
                })
            }
        }
    }

    fn reader_pool(&self) -> Result<&SqlitePool, BackendError> {
        match &*self.mode {
            EngineMode::File { reader, .. } | EngineMode::ReadOnlyFile { reader } => Ok(reader),
            EngineMode::Memory { pool, .. } => Ok(pool),
            EngineMode::AbsentReadOnly => Err(BackendError::ConnectionError {
                message: "SQLite database file does not exist in read-only planning mode".into(),
            }),
        }
    }

    /// Begin a pinned WAL read snapshot (`BEGIN DEFERRED`).
    ///
    /// Immediately acquires the WAL read-mark and refreshes SQLite's
    /// connection-local schema cache via a fixed-width single-column probe so
    /// all statements on the returned [`SqliteReadTx`] observe one atomic,
    /// repeatable snapshot and never trigger mid-`sqlite3_step` `SQLITE_SCHEMA`
    /// auto-reprepare mismatches on `SELECT *` after concurrent DDL.
    pub async fn begin_read(&self) -> Result<SqliteReadTx, BackendError> {
        let pool = self.reader_pool()?;
        let mut tx = pool.begin_with("BEGIN DEFERRED").await.map_err(|err| {
            BackendError::ConnectionError {
                message: format!("failed to begin SQLite read transaction: {err}"),
            }
        })?;
        Self::refresh_snapshot_schema(&mut tx, "pin SQLite read snapshot").await?;
        Ok(SqliteReadTx { tx })
    }

    /// Begin a serialized `BEGIN IMMEDIATE` write transaction.
    ///
    /// Acquires the in-process writer mutex first, verifies `PRAGMA foreign_keys = ON`
    /// (recovering automatically if a previous 12-step rebuild future was cancelled),
    /// and refreshes the connection-local schema cache in case an external process
    /// committed DDL since the previous write.
    pub async fn begin_write(&self) -> Result<SqliteWriteTx, BackendError> {
        let (writer, writer_state) = self.require_writer()?;
        let mut guard = Arc::clone(writer_state).lock_owned().await;

        if !guard.fk_enforced {
            sqlx::query("PRAGMA foreign_keys = ON;")
                .execute(writer)
                .await
                .map_err(|err| BackendError::ConnectionError {
                    message: format!("failed to restore SQLite foreign_keys enforcement: {err}"),
                })?;
            guard.fk_enforced = true;
        }

        let mut tx = writer.begin_with("BEGIN IMMEDIATE").await.map_err(|err| {
            BackendError::ConnectionError {
                message: format!("failed to begin SQLite write transaction: {err}"),
            }
        })?;
        Self::refresh_snapshot_schema(&mut tx, "refresh SQLite write schema").await?;

        Ok(SqliteWriteTx { tx, _guard: guard })
    }

    /// Begin a serialized `BEGIN IMMEDIATE` transaction with `PRAGMA foreign_keys = OFF`
    /// toggled **outside** the transaction for SQLite's canonical 12-step table rebuild.
    ///
    /// Cancellation-safe: `fk_enforced` is marked `false` *before* disabling foreign
    /// keys, so even if the caller drops the guard or cancels mid-flight, the very next
    /// [`Self::begin_write`] automatically restores `PRAGMA foreign_keys = ON`.
    pub async fn begin_rebuild(&self) -> Result<SqliteRebuildTx, BackendError> {
        let (writer, writer_state) = self.require_writer()?;
        let mut guard = Arc::clone(writer_state).lock_owned().await;

        // Flip before PRAGMA so cancellation at any await point forces recovery.
        guard.fk_enforced = false;
        sqlx::query("PRAGMA foreign_keys = OFF;")
            .execute(writer)
            .await
            .map_err(|err| map_migration_error(err, "disable foreign_keys for table rebuild"))?;
        sqlx::query("PRAGMA legacy_alter_table = OFF;")
            .execute(writer)
            .await
            .map_err(|err| map_migration_error(err, "ensure legacy_alter_table=OFF"))?;

        let mut tx = match writer.begin_with("BEGIN IMMEDIATE").await {
            Ok(tx) => tx,
            Err(err) => {
                Self::restore_foreign_keys(writer, &mut guard).await;
                return Err(BackendError::ConnectionError {
                    message: format!("failed to begin SQLite rebuild transaction: {err}"),
                });
            }
        };
        if let Err(err) =
            Self::refresh_snapshot_schema(&mut tx, "refresh SQLite rebuild schema").await
        {
            let _ = tx.rollback().await;
            Self::restore_foreign_keys(writer, &mut guard).await;
            return Err(err);
        }

        Ok(SqliteRebuildTx {
            tx,
            writer: writer.clone(),
            guard,
        })
    }

    /// Force SQLite to acquire the WAL read-mark and validate its connection-local
    /// `pSchema` against the current `schema_cookie` using a fixed 1-column query.
    async fn refresh_snapshot_schema(
        conn: &mut SqliteConnection,
        context: &str,
    ) -> Result<(), BackendError> {
        let _ = sqlx::query_scalar::<_, i64>("SELECT 1 FROM sqlite_schema LIMIT 1;")
            .fetch_optional(&mut *conn)
            .await
            .map_err(|err| BackendError::ConnectionError {
                message: format!("failed to {context}: {err}"),
            })?;
        Ok(())
    }

    async fn restore_foreign_keys(writer: &SqlitePool, guard: &mut WriterState) {
        if sqlx::query("PRAGMA foreign_keys = ON;")
            .execute(writer)
            .await
            .is_ok()
        {
            guard.fk_enforced = true;
        }
    }

    /// Execute one or more raw SQL statements inside a serialized `BEGIN IMMEDIATE`
    /// write transaction (supports triggers containing internal semicolons).
    pub async fn execute_raw_write_sql(&self, sql: &str) -> Result<(), BackendError> {
        let mut tx = self.begin_write().await?;
        let outcome = sqlx::Executor::execute(&mut *tx, sql)
            .await
            .map(|_| ())
            .map_err(|err| map_write_error(err, "", "execute raw SQLite SQL"));
        finish_write(tx, outcome).await
    }

    /// Drain a `sqlx` SQLite pool completely so zero connections or WAL locks
    /// remain open when [`Self::close`] returns.
    ///
    /// Works around a race in `sqlx-core` 0.8's `PoolInner::close()`:
    /// `for permits in 1..=max_connections` pops `idle_conns` *before*
    /// awaiting the final semaphore permit, so a connection returned mid-close
    /// (especially on a `max_connections == 1` writer pool right after
    /// `commit().await`) can remain stranded in `idle_conns` (`pool.size() > 0`)
    /// when the first `close().await` returns.
    async fn close_pool_completely(pool: &SqlitePool) {
        for attempt in 0..64u32 {
            pool.close().await;
            if pool.size() == 0 {
                return;
            }
            if pool.num_idle() == 0 {
                if attempt < 8 {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
        pool.close().await;
    }

    /// Gracefully close underlying SQLite pools and wait until every live
    /// connection handle (and its WAL shared-memory lock) is released.
    pub async fn close(&self) {
        match &*self.mode {
            EngineMode::File {
                writer,
                reader,
                writer_state,
            } => {
                let _guard = writer_state.lock().await;
                Self::close_pool_completely(reader).await;
                Self::close_pool_completely(writer).await;
            }
            EngineMode::Memory { pool, writer_state } => {
                let _guard = writer_state.lock().await;
                Self::close_pool_completely(pool).await;
            }
            EngineMode::ReadOnlyFile { reader } => {
                Self::close_pool_completely(reader).await;
            }
            EngineMode::AbsentReadOnly => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_sqlite_urls_and_rejects_foreign_schemes() {
        for mem in [
            "sqlite::memory:",
            "sqlite://:memory:",
            ":memory:",
            "file::memory:?cache=shared",
            "SQLITE::MEMORY:",
            ":MEMORY:",
        ] {
            assert_eq!(parse_sqlite_target(mem).unwrap(), ParsedTarget::Memory);
        }
        for (url, expected_path, open_mode) in [
            (
                "sqlite:///tmp/test.db",
                "/tmp/test.db",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "sqlite://./dev.db?mode=ro",
                "./dev.db",
                FileOpenMode::ReadOnly,
            ),
            (
                "sqlite://./existing.db?mode=rw",
                "./existing.db",
                FileOpenMode::ExistingWrite,
            ),
            (
                "sqlite://./create.db?mode=rwc",
                "./create.db",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "sqlite:relative.db",
                "relative.db",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "SQLITE://./UPPER.DB",
                "./UPPER.DB",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "SQLITE:///Tmp/MixedCase.db?MODE=RO",
                "/Tmp/MixedCase.db",
                FileOpenMode::ReadOnly,
            ),
            (
                "FILE:./CasePath.db",
                "./CasePath.db",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "file:./project%20data.db",
                "./project data.db",
                FileOpenMode::CreateOrWrite,
            ),
            (
                "sqlite:///tmp/my%20dir/app%231.db",
                "/tmp/my dir/app#1.db",
                FileOpenMode::CreateOrWrite,
            ),
        ] {
            assert_eq!(
                parse_sqlite_target(url).unwrap(),
                ParsedTarget::File {
                    path: PathBuf::from(expected_path),
                    open_mode,
                }
            );
        }
        for bad in [
            "",
            "postgres://secret-user:secret-pass@localhost/db",
            "ws://localhost:8000",
            "sqlite://",
            "日本語://invalid",
            "file:./bad%ZZ.db",
            "file:./trunc%2",
            "file:./nul%00.db",
        ] {
            let err = parse_sqlite_target(bad).unwrap_err().to_string();
            assert!(!err.contains("secret-pass"), "leaked secret: {err}");
            assert!(!err.contains("secret-user"), "leaked user: {err}");
        }
    }

    #[tokio::test]
    async fn mode_rw_does_not_create_missing_file_and_percent_encoded_paths_work() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing_rw.db");
        let rw_url = format!("sqlite://{}?mode=rw", missing.display());
        assert!(SqliteEngine::connect(&rw_url).await.is_err());
        assert!(
            !missing.exists(),
            "mode=rw must not create a non-existent database file"
        );

        let rwc_url = format!("sqlite://{}", missing.display());
        let created = SqliteEngine::connect(&rwc_url).await.unwrap();
        created.close().await;
        let existing_rw = SqliteEngine::connect(&rw_url).await.unwrap();
        assert!(!existing_rw.is_read_only());
        existing_rw.close().await;

        let spaced_path = dir.path().join("project data.db");
        let encoded_url = format!("file://{}%20data.db", dir.path().join("project").display());
        let spaced = SqliteEngine::connect(&encoded_url).await.unwrap();
        assert!(spaced_path.exists());
        spaced.close().await;
    }

    #[tokio::test]
    async fn in_memory_database_survives_cancelled_acquire() {
        let engine = SqliteEngine::connect_in_memory().await.unwrap();
        engine
            .execute_raw_write_sql(
                "CREATE TABLE keep_me (id TEXT PRIMARY KEY NOT NULL) STRICT; \
                 INSERT INTO keep_me (id) VALUES ('alive');",
            )
            .await
            .unwrap();

        // Hold the sole connection while a waiter times out/cancels mid-acquire.
        let held = engine.begin_write().await.unwrap();
        let cancelled = tokio::time::timeout(Duration::from_millis(20), engine.begin_read()).await;
        assert!(cancelled.is_err());
        held.commit().await.unwrap();

        // Database must remain intact after the cancelled acquire.
        let mut rtx = engine.begin_read().await.unwrap();
        let id: String = sqlx::query_scalar("SELECT id FROM keep_me;")
            .fetch_one(&mut *rtx)
            .await
            .unwrap();
        assert_eq!(id, "alive");
        rtx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn read_only_memory_is_strictly_read_only_and_permission_errors_fail_closed() {
        let ro_mem = SqliteEngine::connect_read_only("sqlite::memory:")
            .await
            .unwrap();
        assert!(ro_mem.is_read_only());
        assert!(ro_mem.is_absent_read_only());
        assert!(ro_mem.begin_write().await.is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let locked = dir.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            let url = format!("sqlite://{}", locked.join("secret.db").display());

            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let result = SqliteEngine::connect_read_only(&url).await;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();

            if std::env::var("USER").as_deref() != Ok("root") {
                assert!(
                    result.is_err(),
                    "PermissionDenied on parent dir must fail closed instead of masking as AbsentReadOnly"
                );
            }
        }
    }

    #[tokio::test]
    async fn file_mode_enables_wal_foreign_keys_and_query_only_readers() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}", dir.path().join("wal_test.db").display());

        let engine = SqliteEngine::connect(&url).await.unwrap();
        assert!(!engine.is_read_only());

        let mut wtx = engine.begin_write().await.unwrap();
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode;")
            .fetch_one(&mut *wtx)
            .await
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
        let fks: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&mut *wtx)
            .await
            .unwrap();
        assert_eq!(fks, 1);
        sqlx::query("CREATE TABLE items (id TEXT PRIMARY KEY NOT NULL, v INTEGER) STRICT;")
            .execute(&mut *wtx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO items (id, v) VALUES ('a', 1);")
            .execute(&mut *wtx)
            .await
            .unwrap();
        wtx.commit().await.unwrap();

        let mut rtx = engine.begin_read().await.unwrap();
        let v: i64 = sqlx::query_scalar("SELECT v FROM items WHERE id = 'a';")
            .fetch_one(&mut *rtx)
            .await
            .unwrap();
        assert_eq!(v, 1);
        assert!(
            sqlx::query("INSERT INTO items (id, v) VALUES ('b', 2);")
                .execute(&mut *rtx)
                .await
                .is_err(),
            "reader pool must enforce read-only access"
        );
        rtx.commit().await.unwrap();
        engine.close().await;
    }

    #[tokio::test]
    async fn rebuild_tx_restores_foreign_keys_on_commit_and_rollback() {
        let engine = SqliteEngine::connect_in_memory().await.unwrap();

        let mut rtx = engine.begin_rebuild().await.unwrap();
        let fk_during: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&mut *rtx)
            .await
            .unwrap();
        assert_eq!(fk_during, 0);
        rtx.commit().await.unwrap();

        let mut wtx = engine.begin_write().await.unwrap();
        let fk_after: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&mut *wtx)
            .await
            .unwrap();
        assert_eq!(fk_after, 1);
        wtx.commit().await.unwrap();

        let rtx = engine.begin_rebuild().await.unwrap();
        rtx.rollback().await.unwrap();

        let mut wtx = engine.begin_write().await.unwrap();
        let fk_after_err: i64 = sqlx::query_scalar("PRAGMA foreign_keys;")
            .fetch_one(&mut *wtx)
            .await
            .unwrap();
        assert_eq!(fk_after_err, 1);
        wtx.commit().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn close_drains_all_pools_and_releases_wal_locks_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("close_race.db");
        let url = format!("sqlite://{}", db_path.display());

        // Seed table once.
        let seed = SqliteEngine::connect(&url).await.unwrap();
        seed.execute_raw_write_sql(
            "CREATE TABLE probe (id TEXT PRIMARY KEY NOT NULL, n INTEGER NOT NULL) STRICT;",
        )
        .await
        .unwrap();
        seed.close().await;

        // Hammer connect -> write -> concurrent readers -> close -> immediate
        // `PRAGMA journal_mode = DELETE` (while `engine` is STILL alive in scope!)
        // across 40 rapid iterations to catch `sqlx-core` 0.8's `PoolInner::close`
        // race leaving stranded connections in `idle_conns`.
        for iter in 0..40usize {
            let engine = SqliteEngine::connect(&url).await.unwrap();
            let mut wtx = engine.begin_write().await.unwrap();
            sqlx::query("INSERT INTO probe (id, n) VALUES (?1, ?2);")
                .bind(format!("row-{iter}"))
                .bind(iter as i64)
                .execute(&mut *wtx)
                .await
                .unwrap();

            // Half the iterations spawn concurrent readers first; the other half
            // call `close()` on the very next poll after `wtx.commit()` (zero awaits
            // in between) to hit the exact `PoolConnection::drop` -> `close()` race.
            if iter.is_multiple_of(2) {
                wtx.commit().await.unwrap();
                let mut readers = Vec::new();
                for _ in 0..4 {
                    let eng = engine.clone();
                    readers.push(tokio::spawn(async move {
                        let mut rtx = eng.begin_read().await.unwrap();
                        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM probe;")
                            .fetch_one(&mut *rtx)
                            .await
                            .unwrap();
                        assert!(count > 0);
                        rtx.commit().await.unwrap();
                    }));
                }
                for r in readers {
                    r.await.unwrap();
                }
            } else {
                // Zero awaits between writer commit and `engine.close()`.
                wtx.commit().await.unwrap();
            }

            // Close WITHOUT dropping `engine` yet — every SQLite handle must be closed now.
            engine.close().await;
            if let EngineMode::File { writer, reader, .. } = &*engine.mode {
                assert_eq!(
                    writer.size(),
                    0,
                    "iter {iter}: writer pool still has {} open connection(s) after close()",
                    writer.size()
                );
                assert_eq!(
                    reader.size(),
                    0,
                    "iter {iter}: reader pool still has {} open connection(s) after close()",
                    reader.size()
                );
            } else {
                panic!("expected File engine mode");
            }

            // Immediately switching out of WAL mode fails with SQLITE_BUSY if ANY handle leaked.
            let switch = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(&db_path)
                        .create_if_missing(false)
                        .journal_mode(SqliteJournalMode::Delete),
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("iter {iter}: PRAGMA journal_mode=DELETE failed after close(): {e}")
                });
            let mode: String = sqlx::query_scalar("PRAGMA journal_mode;")
                .fetch_one(&switch)
                .await
                .unwrap();
            assert_eq!(mode.to_ascii_lowercase(), "delete");
            while switch.size() > 0 {
                switch.close().await;
                if switch.size() > 0 && switch.num_idle() == 0 {
                    tokio::task::yield_now().await;
                }
            }
            drop(engine);
        }

        // Also verify Memory and ReadOnlyFile pools drain completely on `close()`.
        let mem = SqliteEngine::connect_in_memory().await.unwrap();
        let wtx = mem.begin_write().await.unwrap();
        wtx.commit().await.unwrap();
        mem.close().await;
        if let EngineMode::Memory { pool, .. } = &*mem.mode {
            assert_eq!(pool.size(), 0);
        } else {
            panic!("expected Memory engine mode");
        }

        let ro = SqliteEngine::connect_read_only(&url).await.unwrap();
        let rtx = ro.begin_read().await.unwrap();
        rtx.commit().await.unwrap();
        ro.close().await;
        if let EngineMode::ReadOnlyFile { reader } = &*ro.mode {
            assert_eq!(reader.size(), 0);
        } else {
            panic!("expected ReadOnlyFile engine mode");
        }
    }
}
