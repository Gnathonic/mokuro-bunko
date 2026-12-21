//! The [`Database`] handle: connections, pragmas, lock retry and transactions.
//!
//! # Concurrency design
//!
//! 0.5.2 serialised every call — reads included — through one connection and one mutex,
//! and held that mutex across bcrypt. Here:
//!
//! - **one writer connection** behind a mutex. Every write runs in a `BEGIN IMMEDIATE`
//!   transaction, so a method's read-modify-write is atomic against other threads AND
//!   other processes (Python's implicit deferred transactions were atomic only within the
//!   process), and a write never hits `SQLITE_BUSY_SNAPSHOT` half-way through (which no
//!   amount of retrying a statement fixes);
//! - **a small pool of read connections** (default 2, `PRAGMA query_only`), which WAL lets
//!   run alongside the writer and each other. With `read_connections = 0` reads share the
//!   writer connection (the 0.5.2 model);
//! - bcrypt runs outside every lock.
//!
//! All methods take `&self`; `Database` is `Send + Sync`, meant to be shared as
//! `Arc<Database>` and called from `spawn_blocking`.
//!
//! # Lock retry (spec §1.4)
//!
//! 0.5.2 retried each statement and the `COMMIT` up to `lock_retries` attempts while
//! SQLite said "database is locked", sleeping `delay`, `2*delay`, ... between attempts, on
//! top of `busy_timeout`. Here the same schedule wraps `BEGIN IMMEDIATE` (the only point a
//! write can meet another writer's lock once the write lock is held), `COMMIT`, and every
//! read (a read closure has no effects, so re-running it whole is safe). Only
//! `SQLITE_BUSY` is retried, not `SQLITE_LOCKED` — the same "database is locked" test.
//!
//! # Memory
//!
//! `cache_size_kib` (default 8 MiB) is a budget split across all connections, so adding
//! readers does not multiply the page cache. `mmap` stays off (SQLite's default).

use crate::error::{DbError, Result};
use crate::schema;
use bunko_core::config::DatabaseConfig;
use parking_lot::{Condvar, Mutex};
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How a [`Database`] is opened. Built from the `database:` config section with
/// [`DbOptions::from`]; the fields 0.5.2 lacked have defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct DbOptions {
    /// `PRAGMA busy_timeout` (clamped to >= 100, as `configure_connection`).
    pub busy_timeout_ms: u32,
    /// Attempts per lock-sensitive step (clamped to >= 1).
    pub lock_retries: u32,
    /// First back-off sleep, doubled after each failed attempt (clamped to >= 0.001).
    pub retry_initial_delay_seconds: f64,
    /// Page-cache budget for all connections together, KiB.
    pub cache_size_kib: u32,
    /// Read-only connections in the pool; 0 = reads use the writer connection.
    pub read_connections: usize,
    /// bcrypt cost for new hashes. 0.5.2 uses 12; lower it only in tests.
    pub bcrypt_cost: u32,
}

impl Default for DbOptions {
    fn default() -> Self {
        DbOptions {
            busy_timeout_ms: 5000,
            lock_retries: 5,
            retry_initial_delay_seconds: 0.05,
            cache_size_kib: 8192,
            read_connections: 2,
            bcrypt_cost: crate::validation::BCRYPT_COST,
        }
    }
}

impl From<&DatabaseConfig> for DbOptions {
    fn from(cfg: &DatabaseConfig) -> Self {
        DbOptions {
            busy_timeout_ms: cfg.busy_timeout_ms,
            lock_retries: cfg.lock_retries,
            retry_initial_delay_seconds: cfg.retry_initial_delay_seconds,
            ..DbOptions::default()
        }
    }
}

struct Reader {
    conn: Connection,
    busy_timeout_ms: u32,
}

/// A `mokuro.db` handle. See the module docs for the connection model.
pub struct Database {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Reader>>,
    reader_available: Condvar,
    reader_count: usize,
    busy_timeout_ms: AtomicU32,
    lock_retries: AtomicU32,
    retry_delay_bits: AtomicU64,
    pub(crate) bcrypt_cost: u32,
    pub(crate) users_version: AtomicU64,
    pub(crate) last_audit_prune: Mutex<Option<Instant>>,
    /// See `users.rs` `dummy_hash`: made on the first failed lookup.
    pub(crate) dummy_hash: std::sync::OnceLock<String>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.path)
            .field("read_connections", &self.reader_count)
            .finish_non_exhaustive()
    }
}

pub(crate) fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(err, _) if err.code == ErrorCode::DatabaseBusy)
}

/// Cap `-wal` file growth after large writes/prunes (8 MiB, matching `analytics.sqlite`).
const JOURNAL_SIZE_LIMIT: i64 = 8 * 1024 * 1024;
/// Prepared statement cache per connection (default 16 thrashes on ~35+ distinct queries).
const STMT_CACHE_CAPACITY: usize = 64;

/// The longest an open takes over errors that may pass ([`may_pass`]), its last try and
/// what that waits for locks included.
const OPEN_RETRY_FOR: Duration = Duration::from_secs(5);
const OPEN_RETRY_EVERY: Duration = Duration::from_millis(75);
/// Less time than this is not worth another try.
const OPEN_RETRY_LEAST: Duration = Duration::from_millis(200);

/// Is `e` an I/O error an open may get over by trying again? These are the codes of the
/// `-shm` file (it cannot be cut to a size, opened, sized, locked or mapped). On Windows
/// an open meets them while another process still has that file mapped, as a server that
/// is ending does; the codes themselves do not say why.
fn may_pass(e: &DbError) -> bool {
    use rusqlite::ffi;
    sqlite_code(e).is_some_and(|code| {
        matches!(
            code,
            ffi::SQLITE_IOERR_TRUNCATE
                | ffi::SQLITE_IOERR_SHMOPEN
                | ffi::SQLITE_IOERR_SHMSIZE
                | ffi::SQLITE_IOERR_SHMLOCK
                | ffi::SQLITE_IOERR_SHMMAP
        )
    })
}

/// SQLite's extended result code of `e`.
fn sqlite_code(e: &DbError) -> Option<i32> {
    match e {
        DbError::Sqlite(rusqlite::Error::SqliteFailure(err, _)) => Some(err.extended_code),
        _ => None,
    }
}

/// Run `open`, a whole open that makes its own connections, again for up to
/// [`OPEN_RETRY_FOR`] while it fails with an error that [`may_pass`]. `open` is given
/// `None` the first time, then the longest it may wait for each lock.
/// [`Database::retry`] is no help here: it waits out locks, and the first statement of a
/// new connection already fails.
pub(crate) fn retry_open<T>(
    path: &Path,
    open: impl FnMut(Option<Duration>) -> Result<T>,
) -> Result<T> {
    let pause = |d| {
        #[cfg(test)]
        tests::while_waiting();
        std::thread::sleep(d);
    };
    retry_open_by(path, Instant::now, pause, open)
}

/// [`retry_open`] by the clock `now` and the sleep `pause`.
fn retry_open_by<T>(
    path: &Path,
    now: impl Fn() -> Instant,
    mut pause: impl FnMut(Duration),
    mut open: impl FnMut(Option<Duration>) -> Result<T>,
) -> Result<T> {
    let started = now();
    let mut tries = 1;
    let mut last = match open(None) {
        Err(e) if may_pass(&e) => e,
        other => return other,
    };
    let code = |e: &DbError| sqlite_code(e).unwrap_or_default();
    let first = (last.to_string(), code(&last));
    tracing::info!(
        "{} cannot be opened yet ({}, SQLite code {}); trying again for up to {} s",
        path.display(),
        first.0,
        first.1,
        OPEN_RETRY_FOR.as_secs()
    );
    loop {
        let spent = now().saturating_duration_since(started) + OPEN_RETRY_EVERY;
        let left = OPEN_RETRY_FOR.saturating_sub(spent);
        if left < OPEN_RETRY_LEAST {
            break;
        }
        pause(OPEN_RETRY_EVERY);
        tries += 1;
        // An open takes the write lock twice (WAL mode, then the schema).
        match open(Some(left / 2)) {
            Err(e) if may_pass(&e) => last = e,
            Err(e) => {
                last = e;
                break;
            }
            done => return done,
        }
    }
    tracing::warn!(
        "{} could not be opened in {tries} tries: first {} (SQLite code {}), last {last} (SQLite code {})",
        path.display(),
        first.0,
        first.1,
        code(&last)
    );
    Err(last)
}

fn open_connection(path: &Path, busy_timeout_ms: u32, cache_kib: u32) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.set_prepared_statement_cache_capacity(STMT_CACHE_CAPACITY);
    conn.busy_timeout(Duration::from_millis(u64::from(busy_timeout_ms)))?;
    conn.pragma_update(None, "cache_size", -i64::from(cache_kib))?;
    Ok(conn)
}

impl Database {
    /// Open (creating if needed) the database at `path` with default options.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Self::open_with(path, &DbOptions::default())
    }

    /// Open (creating if needed) the database at `path`, bring its schema up to date
    /// (every 0.5.2 migration step, idempotently) and open the read pool. Tries again for
    /// a few seconds when the `-shm` file cannot be used yet ([`retry_open`]).
    pub fn open_with(path: impl AsRef<Path>, options: &DbOptions) -> Result<Database> {
        let path = path.as_ref();
        retry_open(path, |wait| {
            let Some(wait) = wait else {
                return Self::open_once(path, options);
            };
            // A second try: no longer for a lock than what is left of the time.
            let wait_ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
            let db = Self::open_once(
                path,
                &DbOptions {
                    busy_timeout_ms: options.busy_timeout_ms.min(wait_ms),
                    lock_retries: 1,
                    ..options.clone()
                },
            )?;
            db.configure(
                Some(options.busy_timeout_ms),
                Some(options.lock_retries),
                None,
            )?;
            Ok(db)
        })
    }

    fn open_once(path: &Path, options: &DbOptions) -> Result<Database> {
        let path = path.to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|source| DbError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let busy = options.busy_timeout_ms.max(100);
        let per_conn_kib =
            (options.cache_size_kib / (1 + options.read_connections as u32)).max(256);
        let writer = open_connection(&path, busy, per_conn_kib)?;
        let db = Database {
            path,
            writer: Mutex::new(writer),
            readers: Mutex::new(Vec::new()),
            reader_available: Condvar::new(),
            reader_count: options.read_connections,
            busy_timeout_ms: AtomicU32::new(busy),
            lock_retries: AtomicU32::new(options.lock_retries.max(1)),
            retry_delay_bits: AtomicU64::new(
                options.retry_initial_delay_seconds.max(0.001).to_bits(),
            ),
            bcrypt_cost: options.bcrypt_cost.clamp(4, 31),
            users_version: AtomicU64::new(0),
            last_audit_prune: Mutex::new(None),
            dummy_hash: std::sync::OnceLock::new(),
        };
        {
            let writer = db.writer.lock();
            db.retry(|| {
                writer
                    .pragma_update_and_check(None, "journal_mode", "WAL", |row| {
                        row.get::<_, String>(0)
                    })
                    .map_err(DbError::from)
            })?;
            writer.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT)?;
        }
        db.write(schema::init)?;
        let mut readers = Vec::with_capacity(options.read_connections);
        for _ in 0..options.read_connections {
            let conn = open_connection(&db.path, busy, per_conn_kib)?;
            conn.pragma_update(None, "query_only", true)?;
            readers.push(Reader {
                conn,
                busy_timeout_ms: busy,
            });
        }
        *db.readers.lock() = readers;
        Ok(db)
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 0.5.2 `configure_connection`: apply runtime tuning, clamped to sane minimums
    /// (busy timeout >= 100 ms, retries >= 1, delay >= 0.001 s). `None` leaves a value.
    pub fn configure(
        &self,
        busy_timeout_ms: Option<u32>,
        lock_retries: Option<u32>,
        retry_initial_delay_seconds: Option<f64>,
    ) -> Result<()> {
        if let Some(ms) = busy_timeout_ms {
            let ms = ms.max(100);
            self.busy_timeout_ms.store(ms, Ordering::SeqCst);
            // Readers pick the new value up at their next checkout.
            self.writer
                .lock()
                .busy_timeout(Duration::from_millis(u64::from(ms)))?;
        }
        if let Some(n) = lock_retries {
            self.lock_retries.store(n.max(1), Ordering::SeqCst);
        }
        if let Some(d) = retry_initial_delay_seconds {
            let d = if d.is_nan() { 0.001 } else { d.max(0.001) };
            self.retry_delay_bits.store(d.to_bits(), Ordering::SeqCst);
        }
        Ok(())
    }

    /// [`Database::configure`] from the `database:` config section (what `create_app`
    /// does for the server's and the OCR worker's handles).
    pub fn apply_config(&self, cfg: &DatabaseConfig) -> Result<()> {
        self.configure(
            Some(cfg.busy_timeout_ms),
            Some(cfg.lock_retries),
            Some(cfg.retry_initial_delay_seconds),
        )
    }

    pub fn busy_timeout_ms(&self) -> u32 {
        self.busy_timeout_ms.load(Ordering::Relaxed)
    }

    pub fn lock_retries(&self) -> u32 {
        self.lock_retries.load(Ordering::Relaxed)
    }

    pub fn retry_initial_delay_seconds(&self) -> f64 {
        f64::from_bits(self.retry_delay_bits.load(Ordering::Relaxed))
    }

    /// The busy timeout the writer connection actually has (`PRAGMA busy_timeout`).
    pub fn live_busy_timeout_ms(&self) -> Result<i64> {
        Ok(self
            .writer
            .lock()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))?)
    }

    /// Run `op` up to `lock_retries` times while it fails with "database is locked",
    /// sleeping `delay`, `2*delay`, ... in between (0.5.2 `_RetryingConnection.execute`).
    pub(crate) fn retry<T>(&self, mut op: impl FnMut() -> Result<T>) -> Result<T> {
        let err = match op() {
            Err(e) if e.is_busy() => e,
            other => return other,
        };
        let attempts = self.lock_retries();
        if attempts <= 1 {
            return Err(err);
        }
        let mut delay = self.retry_initial_delay_seconds();
        let mut attempt = 0;
        loop {
            tracing::debug!(attempt, delay, "database is locked; retrying");
            std::thread::sleep(Duration::from_secs_f64(delay));
            delay *= 2.0;
            attempt += 1;
            match op() {
                Err(e) if e.is_busy() && attempt + 1 < attempts => {}
                other => return other,
            }
        }
    }

    /// Run `f` in one write transaction (`BEGIN IMMEDIATE` ... `COMMIT`); any error rolls
    /// everything back (0.5.2 `_connection()` around a block that writes).
    pub(crate) fn write<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.writer.lock();
        self.retry(|| conn.execute_batch("BEGIN IMMEDIATE").map_err(DbError::from))?;
        let outcome = f(&conn).and_then(|value| {
            self.retry(|| conn.execute_batch("COMMIT").map_err(DbError::from))
                .map(|()| value)
        });
        if outcome.is_err()
            && !conn.is_autocommit()
            && let Err(e) = conn.execute_batch("ROLLBACK")
        {
            tracing::warn!(error = %e, "rollback failed");
        }
        outcome
    }

    /// Run the read-only closure `f` on a pooled read connection (or the writer when the
    /// pool is empty), retried whole while the database is locked.
    pub(crate) fn read<T>(&self, mut f: impl FnMut(&Connection) -> Result<T>) -> Result<T> {
        if self.reader_count == 0 {
            let conn = self.writer.lock();
            return self.retry(|| f(&conn));
        }
        let guard = self.checkout();
        let conn = &guard
            .reader
            .as_ref()
            .expect("reader present until drop")
            .conn; // invariant: Some until Drop
        self.retry(|| f(conn))
    }

    fn checkout(&self) -> ReaderGuard<'_> {
        let mut pool = self.readers.lock();
        let mut reader = loop {
            if let Some(r) = pool.pop() {
                break r;
            }
            self.reader_available.wait(&mut pool);
        };
        drop(pool);
        let want = self.busy_timeout_ms();
        if reader.busy_timeout_ms != want
            && reader
                .conn
                .busy_timeout(Duration::from_millis(u64::from(want)))
                .is_ok()
        {
            reader.busy_timeout_ms = want;
        }
        ReaderGuard {
            db: self,
            reader: Some(reader),
        }
    }

    /// Raw access to the writer connection, outside any transaction. For tests and
    /// one-off maintenance only.
    #[doc(hidden)]
    pub fn with_writer_connection<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        f(&self.writer.lock())
    }
}

struct ReaderGuard<'a> {
    db: &'a Database,
    reader: Option<Reader>,
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            self.db.readers.lock().push(reader);
            self.db.reader_available.notify_one();
        }
    }
}

/// `PRAGMA table_info` column probe.
pub(crate) fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn quick() -> DbOptions {
        DbOptions {
            bcrypt_cost: 4,
            ..DbOptions::default()
        }
    }

    #[test]
    fn database_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Database>();
    }

    #[test]
    fn creates_parent_dirs_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/mokuro.db");
        let db = Database::open_with(&path, &quick()).unwrap();
        assert!(path.exists());
        let mode: String = db
            .with_writer_connection(|c| c.query_row("PRAGMA journal_mode", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(mode, "wal");
        assert_eq!(db.live_busy_timeout_ms().unwrap(), 5000);
        // Every commit is synced (FULL, 2), and temp tables keep the default store.
        let pragma = |name: &str| -> i64 {
            db.with_writer_connection(|c| c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0)))
                .unwrap()
        };
        assert_eq!(pragma("synchronous"), 2);
        assert_eq!(pragma("temp_store"), 0);
        // The `-wal` file is cut back to 8 MiB after a checkpoint, as analytics' is.
        assert_eq!(pragma("journal_size_limit"), JOURNAL_SIZE_LIMIT);
        assert_eq!(JOURNAL_SIZE_LIMIT, 8 * 1024 * 1024);
    }

    thread_local! {
        /// What is in the way of this thread's opens, and how often one waited for it.
        static IN_THE_WAY: std::cell::RefCell<(Option<PathBuf>, u32)> =
            const { std::cell::RefCell::new((None, 0)) };
    }

    /// [`retry_open`] waits: the third time, what was in the way goes.
    pub(crate) fn while_waiting() {
        IN_THE_WAY.with_borrow_mut(|(file, waits)| {
            *waits += 1;
            if *waits == 3
                && let Some(file) = file.take()
            {
                std::fs::remove_file(file).unwrap();
            }
        });
    }

    /// How often an open of this thread waited.
    #[cfg(unix)]
    pub(crate) fn waits() -> u32 {
        IN_THE_WAY.with_borrow(|w| w.1)
    }

    /// A file at `<db>-shm` that SQLite cannot use as its shared memory (a FIFO cannot
    /// be cut to a size), until an open waited for it three times: what a server that
    /// starts while its predecessor is still ending meets on Windows, where cutting the
    /// predecessor's `-shm` fails until that process is gone.
    #[cfg(unix)]
    pub(crate) fn shm_in_the_way(db: &Path) {
        let mut shm = db.as_os_str().to_owned();
        shm.push("-shm");
        let made = std::process::Command::new("mkfifo").arg(&shm).status();
        assert!(made.unwrap().success());
        IN_THE_WAY.set((Some(shm.into()), 0));
    }

    #[cfg(unix)]
    #[test]
    fn an_open_waits_out_a_predecessor_that_is_still_ending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        drop(Database::open_with(&path, &quick()).unwrap());
        shm_in_the_way(&path);
        let db = Database::open_with(&path, &quick()).unwrap();
        assert_eq!(waits(), 3);
        // The short lock waits were the retry's only.
        assert_eq!(db.live_busy_timeout_ms().unwrap(), 5000);
        assert_eq!(db.lock_retries(), DbOptions::default().lock_retries);
        db.log_audit_event(&crate::NewAuditEvent::new("probe"))
            .unwrap();
    }

    fn io_error(code: i32) -> DbError {
        DbError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        ))
    }

    /// [`retry_open_by`] on a clock only its pauses and `open` move: the result, how often
    /// it tried, and the time it took.
    fn retried(
        mut open: impl FnMut(u32, Option<Duration>, &mut Duration) -> Result<()>,
    ) -> (Result<()>, u32, Duration) {
        let (start, spent) = (Instant::now(), std::cell::Cell::new(Duration::ZERO));
        let mut tries = 0;
        let r = retry_open_by(
            Path::new("m.db"),
            || start + spent.get(),
            |d| spent.set(spent.get() + d),
            |wait| {
                tries += 1;
                let mut took = Duration::ZERO;
                let r = open(tries, wait, &mut took);
                spent.set(spent.get() + took);
                r
            },
        );
        (r, tries, spent.get())
    }

    /// An error that stays is returned, the last one met, once the time is up.
    #[test]
    fn an_open_that_keeps_failing_gives_up_in_time() {
        use rusqlite::ffi::{SQLITE_IOERR_SHMMAP, SQLITE_IOERR_TRUNCATE};
        let (r, tries, took) = retried(|n, wait, _| {
            assert_eq!(wait.is_none(), n == 1, "only the first try is unbounded");
            Err(io_error(if n == 1 {
                SQLITE_IOERR_TRUNCATE
            } else {
                SQLITE_IOERR_SHMMAP
            }))
        });
        assert_eq!(sqlite_code(&r.unwrap_err()), Some(SQLITE_IOERR_SHMMAP));
        assert!(tries > 50, "{tries}");
        assert!(
            took > OPEN_RETRY_FOR / 2 && took <= OPEN_RETRY_FOR,
            "{took:?}"
        );
        // A try that waits for both locks as long as it may keeps to the time as well.
        let (r, _, took) = retried(|_, wait, took| {
            *took = wait.unwrap_or_default() * 2;
            Err(io_error(SQLITE_IOERR_TRUNCATE))
        });
        assert!(r.is_err());
        assert!(took <= OPEN_RETRY_FOR, "{took:?}");
    }

    #[test]
    fn an_open_stops_at_an_error_that_does_not_pass() {
        use rusqlite::ffi::{SQLITE_IOERR_SHMOPEN, SQLITE_IOERR_WRITE, SQLITE_NOTADB};
        let (r, tries, _) = retried(|n, _, _| {
            Err(io_error(if n < 3 {
                SQLITE_IOERR_SHMOPEN
            } else {
                SQLITE_NOTADB
            }))
        });
        assert!(r.unwrap_err().is_corrupt());
        assert_eq!(tries, 3);
        let (r, tries, took) = retried(|_, _, _| Err(io_error(SQLITE_IOERR_WRITE)));
        assert_eq!(sqlite_code(&r.unwrap_err()), Some(SQLITE_IOERR_WRITE));
        assert_eq!((tries, took), (1, Duration::ZERO));
    }

    #[test]
    fn an_open_gets_over_an_error_that_passes() {
        let (r, tries, took) = retried(|n, _, _| match n {
            1..=4 => Err(io_error(rusqlite::ffi::SQLITE_IOERR_SHMSIZE)),
            _ => Ok(()),
        });
        r.unwrap();
        assert_eq!((tries, took), (5, OPEN_RETRY_EVERY * 4));
    }

    #[test]
    fn configure_clamps_and_applies() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_with(dir.path().join("m.db"), &quick()).unwrap();
        db.configure(Some(1), Some(0), Some(0.0)).unwrap();
        assert_eq!(db.busy_timeout_ms(), 100);
        assert_eq!(db.lock_retries(), 1);
        assert_eq!(db.retry_initial_delay_seconds(), 0.001);
        db.configure(Some(250), None, None).unwrap();
        assert_eq!(db.live_busy_timeout_ms().unwrap(), 250);
        assert_eq!(db.lock_retries(), 1);
    }

    #[test]
    fn write_waits_out_an_external_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let db = Database::open_with(&path, &quick()).unwrap();
        db.configure(Some(100), Some(5), Some(0.05)).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            other.execute_batch("COMMIT").unwrap();
        });
        // 100 ms busy timeout per attempt + 50/100/200 ms sleeps outlast the 250 ms lock.
        db.log_audit_event(&crate::NewAuditEvent::new("probe"))
            .unwrap();
        releaser.join().unwrap();
    }

    #[test]
    fn write_gives_up_after_the_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let db = Database::open_with(&path, &quick()).unwrap();
        db.configure(Some(100), Some(2), Some(0.01)).unwrap();
        let other = Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let err = db
            .log_audit_event(&crate::NewAuditEvent::new("probe"))
            .unwrap_err();
        assert!(err.is_busy(), "{err}");
        other.execute_batch("ROLLBACK").unwrap();
        // The handle is still usable afterwards.
        db.log_audit_event(&crate::NewAuditEvent::new("probe"))
            .unwrap();
    }

    #[test]
    fn readers_run_while_a_write_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        let db = Database::open_with(&path, &quick()).unwrap();
        db.create_user(
            "alice",
            "password123",
            bunko_core::Role::Admin,
            crate::UserStatus::Active,
            "",
        )
        .unwrap();
        let other = Connection::open(&path).unwrap();
        other
            .execute_batch("BEGIN IMMEDIATE; UPDATE users SET notes = 'x'")
            .unwrap();
        // WAL: the pending write does not block a reader, which sees the committed state.
        assert_eq!(db.get_user("alice").unwrap().unwrap().notes, "");
        other.execute_batch("COMMIT").unwrap();
        assert_eq!(db.get_user("alice").unwrap().unwrap().notes, "x");
    }

    #[test]
    fn single_connection_mode_works() {
        let dir = tempfile::tempdir().unwrap();
        let opts = DbOptions {
            read_connections: 0,
            ..quick()
        };
        let db = Database::open_with(dir.path().join("m.db"), &opts).unwrap();
        db.create_user(
            "alice",
            "password123",
            bunko_core::Role::Admin,
            crate::UserStatus::Active,
            "",
        )
        .unwrap();
        assert!(
            db.authenticate_user("alice", "password123")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn shared_across_threads() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            std::sync::Arc::new(Database::open_with(dir.path().join("m.db"), &quick()).unwrap());
        db.create_user(
            "alice",
            "password123",
            bunko_core::Role::Admin,
            crate::UserStatus::Active,
            "",
        )
        .unwrap();
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let db = db.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let (token, _) = db
                            .create_auth_token("alice", crate::TokenKind::Web, "", None)
                            .unwrap();
                        assert!(db.resolve_auth_token(&token).unwrap().is_some());
                        let path = format!("/t{t}/{i}");
                        db.log_audit_event(&crate::NewAuditEvent::new("upload").target_path(&path))
                            .unwrap();
                        db.query_audit_events(&crate::AuditQuery::default())
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let page = db
            .query_audit_events(&crate::AuditQuery::default())
            .unwrap();
        assert_eq!(page.total, Some(200));
    }
}
