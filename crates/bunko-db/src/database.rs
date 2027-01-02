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
use bunko_core::open_retry::retry_open_by;
use parking_lot::{Condvar, Mutex, MutexGuard};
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
    pub(crate) writer: Mutex<Connection>,
    readers: Mutex<Vec<Reader>>,
    reader_available: Condvar,
    reader_count: usize,
    busy_timeout_ms: AtomicU32,
    lock_retries: AtomicU32,
    retry_delay_bits: AtomicU64,
    pub(crate) bcrypt_cost: u32,
    pub(crate) users_version: AtomicU64,
    pub(crate) last_audit_prune: Mutex<Option<Instant>>,
    /// How many times something was forgotten of a volume ([`Database::write_while`]).
    forgotten: AtomicU64,
    /// When a token's last use could not be written (`tokens.rs` `touch_auth_token`).
    pub(crate) touch_failed: Mutex<Option<Instant>>,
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

/// SQLite's extended result code of `e`.
fn sqlite_code(e: &DbError) -> Option<i32> {
    match e {
        DbError::Sqlite(rusqlite::Error::SqliteFailure(err, _)) => Some(err.extended_code),
        _ => None,
    }
}

/// [`bunko_core::open_retry::retry_open`] for this crate's databases. [`Database::retry`]
/// is no help here: it waits out locks, and the first statement of a new connection
/// already fails.
pub(crate) fn retry_open<T>(path: &Path, open: impl FnMut() -> Result<T>) -> Result<T> {
    let pause = |d| {
        #[cfg(test)]
        tests::while_waiting();
        std::thread::sleep(d);
    };
    retry_open_by(path, Instant::now, pause, sqlite_code, open)
}

/// How many times this process could not read or store a page of a mapped `-shm` file and
/// SQLite answered `SQLITE_IOERR_IN_PAGE` for it (always 0 off Linux).
///
/// The function is in our own copy of SQLite only (third_party/README.md). Cargo no more
/// than warns when a newer rusqlite takes another one. [`open_connection`] calls this, so
/// that such a build does not link.
pub fn wal_faults() -> u32 {
    unsafe extern "C" {
        safe fn bunko_wal_faults() -> std::ffi::c_uint;
    }
    bunko_wal_faults()
}

fn open_connection(path: &Path, busy_timeout_ms: u32, cache_kib: u32) -> Result<Connection> {
    wal_faults();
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

/// The schema step, and once more if it found no room: `fold` puts what the last run left
/// in the `-wal` file into the database, and its room back to the disk. Only then: a fold
/// that stops for want of room keeps what it took, and with it the room an open needs that
/// has little or nothing to write.
fn or_make_room(step: impl Fn() -> Result<()>, fold: impl FnOnce() -> Result<()>) -> Result<()> {
    match step() {
        Err(e) if e.is_disk_full() => {
            fold()?;
            step()
        }
        done => done,
    }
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
        retry_open(path, || Self::open_once(path, options))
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
            forgotten: AtomicU64::new(0),
            touch_failed: Mutex::new(None),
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
        or_make_room(|| db.write(schema::init), || db.fold_wal(busy))?;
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

    /// Put what the `-wal` file holds into the database, as far as nobody reads it. It never
    /// waits: it would hold the write lock meanwhile, and a running server's writes with it.
    fn fold_wal(&self, busy_timeout_ms: u32) -> Result<()> {
        let writer = self.writer.lock();
        writer.busy_timeout(Duration::ZERO)?;
        let _ = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        writer.busy_timeout(Duration::from_millis(u64::from(busy_timeout_ms)))?;
        Ok(())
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
        self.write_on(&self.writer.lock(), f)
    }

    /// [`write`](Self::write) for a caller that holds the writer (`conn`) already.
    pub(crate) fn write_on<T>(
        &self,
        conn: &MutexGuard<'_, Connection>,
        f: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        self.retry(|| conn.execute_batch("BEGIN IMMEDIATE").map_err(DbError::from))?;
        let outcome = f(conn).and_then(|value| {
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

    /// [`Self::write`] for what forgets something of a volume, or takes it to another name:
    /// [`Self::write_while`] asks again then.
    pub(crate) fn forget<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.write(|conn| {
            self.forgotten.fetch_add(1, Ordering::SeqCst);
            f(conn)
        })
    }

    /// [`Self::write`] of what is known of a volume, only while that volume `stands`: its
    /// archive is there. Whoever deletes it removes the archive first and forgets it after, so
    /// what is written here is forgotten too, or `stands` is asked again and says no. It is
    /// never asked during the write: a disk that hangs holds up no other one.
    pub(crate) fn write_while(
        &self,
        stands: impl Fn() -> bool,
        f: impl Fn(&Connection) -> Result<()>,
    ) -> Result<()> {
        loop {
            let seen = self.forgotten.load(Ordering::SeqCst);
            if !stands() {
                return Ok(());
            }
            let written = self.write(|conn| {
                let as_seen = self.forgotten.load(Ordering::SeqCst) == seen;
                if as_seen {
                    f(conn)?;
                }
                Ok(as_seen)
            })?;
            if written {
                return Ok(());
            }
        }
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
    use bunko_core::open_retry::{OPEN_RETRY_EVERY, OPEN_RETRY_FOR, may_pass};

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
    #[cfg(target_os = "linux")]
    pub(crate) fn waits() -> u32 {
        IN_THE_WAY.with_borrow(|w| w.1)
    }

    /// A file at `<db>-shm` that SQLite cannot use as its shared memory (a FIFO cannot
    /// be cut to a size), until an open waited for it three times: what a server that
    /// starts while its predecessor is still ending meets on Windows, where cutting the
    /// predecessor's `-shm` fails until that process is gone.
    ///
    /// Linux only: macOS cuts a FIFO but takes no lock on one, which SQLite asks for first
    /// and reports as an error that is not retried.
    #[cfg(target_os = "linux")]
    pub(crate) fn shm_in_the_way(db: &Path) {
        let mut shm = db.as_os_str().to_owned();
        shm.push("-shm");
        let made = std::process::Command::new("mkfifo").arg(&shm).status();
        assert!(made.unwrap().success());
        IN_THE_WAY.set((Some(shm.into()), 0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_waits_out_a_predecessor_that_is_still_ending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        drop(Database::open_with(&path, &quick()).unwrap());
        shm_in_the_way(&path);
        let db = Database::open_with(&path, &quick()).unwrap();
        assert_eq!(waits(), 3);
        // A retried open waits for locks as any other does.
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

    /// [`retry_open_by`] on a clock of its own: a pause takes `slept` times what was asked,
    /// `open` gets the number of the try and says how long it took. Returns the result
    /// and when, after the start, each try began.
    fn retried(
        slept: u32,
        mut open: impl FnMut(usize) -> (Duration, Result<()>),
    ) -> (Result<()>, Vec<Duration>) {
        let (start, spent) = (Instant::now(), std::cell::Cell::new(Duration::ZERO));
        let mut began = Vec::new();
        let r = retry_open_by(
            Path::new("m.db"),
            || start + spent.get(),
            |d| spent.set(spent.get() + d * slept),
            sqlite_code,
            || {
                began.push(spent.get());
                let (took, r) = open(began.len());
                spent.set(spent.get() + took);
                r
            },
        );
        (r, began)
    }

    const QUICK: Duration = Duration::from_millis(1);

    /// `bunko-core` has no SQLite: it knows the codes by number.
    #[test]
    fn the_codes_that_may_pass_are_the_shm_files() {
        use rusqlite::ffi;
        let shm = [
            ffi::SQLITE_IOERR_TRUNCATE,
            ffi::SQLITE_IOERR_SHMOPEN,
            ffi::SQLITE_IOERR_SHMSIZE,
            ffi::SQLITE_IOERR_SHMLOCK,
            ffi::SQLITE_IOERR_SHMMAP,
        ];
        let passing: Vec<i32> = (0..=0xffff).filter(|c| may_pass(*c)).collect();
        assert_eq!(passing, shm);
    }

    /// An error that stays is returned, the last one met, and no try starts late.
    #[test]
    fn no_open_starts_after_the_deadline() {
        use rusqlite::ffi::{SQLITE_IOERR_SHMMAP, SQLITE_IOERR_TRUNCATE};
        let (r, began) = retried(1, |n| {
            let code = if n == 1 {
                SQLITE_IOERR_TRUNCATE
            } else {
                SQLITE_IOERR_SHMMAP
            };
            (QUICK, Err(io_error(code)))
        });
        assert_eq!(sqlite_code(&r.unwrap_err()), Some(SQLITE_IOERR_SHMMAP));
        let last = *began.last().unwrap();
        assert!(last < OPEN_RETRY_FOR, "{last:?}");
        assert!(last > OPEN_RETRY_FOR - 2 * OPEN_RETRY_EVERY, "{last:?}");

        let held = |took| move |_| (took, Err(io_error(SQLITE_IOERR_TRUNCATE)));
        // A sleep that takes far longer than asked: past the deadline nothing is tried.
        let (r, began) = retried(30, held(QUICK));
        assert!(r.is_err());
        assert_eq!(began.len(), 3, "{began:?}");
        assert!(began.iter().all(|at| *at < OPEN_RETRY_FOR), "{began:?}");
        let (r, began) = retried(1000, held(QUICK));
        assert!(r.is_err());
        assert_eq!(began.len(), 1, "{began:?}");
        // The first try alone took the time.
        let (r, began) = retried(1, held(OPEN_RETRY_FOR));
        assert!(r.is_err());
        assert_eq!(began.len(), 1, "{began:?}");
    }

    /// A try that has begun counts, however long it takes.
    #[test]
    fn an_open_under_way_at_the_deadline_may_finish() {
        let (r, began) = retried(1, |n| match n {
            1 => (
                OPEN_RETRY_FOR / 2,
                Err(io_error(rusqlite::ffi::SQLITE_IOERR_SHMLOCK)),
            ),
            _ => (OPEN_RETRY_FOR * 2, Ok(())),
        });
        r.unwrap();
        assert_eq!(began.len(), 2);
    }

    #[test]
    fn an_open_stops_at_an_error_that_does_not_pass() {
        use rusqlite::ffi::{SQLITE_IOERR_SHMOPEN, SQLITE_IOERR_WRITE, SQLITE_NOTADB};
        let (r, began) = retried(1, |n| {
            let code = if n < 3 {
                SQLITE_IOERR_SHMOPEN
            } else {
                SQLITE_NOTADB
            };
            (QUICK, Err(io_error(code)))
        });
        assert!(r.unwrap_err().is_corrupt());
        assert_eq!(began.len(), 3);
        let (r, began) = retried(1, |_| (QUICK, Err(io_error(SQLITE_IOERR_WRITE))));
        assert_eq!(sqlite_code(&r.unwrap_err()), Some(SQLITE_IOERR_WRITE));
        assert_eq!(began.len(), 1);
    }

    #[test]
    fn an_open_gets_over_an_error_that_passes() {
        let (r, began) = retried(1, |n| match n {
            1..=4 => (QUICK, Err(io_error(rusqlite::ffi::SQLITE_IOERR_SHMSIZE))),
            _ => (QUICK, Ok(())),
        });
        r.unwrap();
        assert_eq!(began.len(), 5);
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

    /// Room is made only for a schema step that found none, and it gets one more try.
    #[test]
    fn room_is_made_only_when_there_was_none() {
        let full = || {
            DbError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                None,
            ))
        };
        for (answers, folds, steps, ends_well) in [
            (vec![None], 0, 1, true),
            (vec![Some(full()), None], 1, 2, true),
            (vec![Some(full()), Some(full())], 1, 2, false),
            (vec![Some(DbError::invalid("other"))], 0, 1, false),
        ] {
            let left = std::cell::RefCell::new(answers.into_iter());
            let (step, fold) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let done = or_make_room(
                || {
                    step.set(step.get() + 1);
                    left.borrow_mut().next().unwrap().map_or(Ok(()), Err)
                },
                || {
                    fold.set(fold.get() + 1);
                    Ok(())
                },
            );
            assert_eq!(
                (fold.get(), step.get(), done.is_ok()),
                (folds, steps, ends_well)
            );
        }
    }

    /// Opening a database this build has opened before writes nothing: on a full disk
    /// there is no room for it, and the server would not start. Nor does it take the
    /// `-wal` file from a server that runs beside it.
    #[test]
    fn opening_an_up_to_date_database_needs_no_room() {
        let (dir, db) = crate::testutil::temp_db();
        let path = dir.path().join("mokuro.db");
        let wal = || std::fs::metadata(dir.path().join("mokuro.db-wal")).map(|m| m.len());
        let before = wal().unwrap();
        assert!(before > 0);
        let again = Database::open_with(&path, &quick()).unwrap();
        assert_eq!(wal().unwrap(), before);
        // An older marker is still brought up to date.
        again
            .write(|c| Ok(c.execute("UPDATE schema_version SET version = 6", [])?))
            .unwrap();
        drop(again);
        let _again = Database::open_with(&path, &quick()).unwrap();
        let version: i64 = db
            .with_writer_connection(|c| {
                c.query_row("SELECT version FROM schema_version", [], |r| r.get(0))
            })
            .unwrap();
        assert_eq!(version, schema::SCHEMA_VERSION);
    }

    /// A command-line tool opens the database while the server reads from it: neither the
    /// tool nor the server's writes wait for the read to end.
    #[test]
    fn opening_beside_a_running_read_holds_nobody_up() {
        // Far apart: a slow machine is not taken for a wait.
        const SOON: Duration = Duration::from_secs(10);
        const WAIT_MS: u32 = 30_000;
        let (dir, db) = crate::testutil::temp_db();
        let path = dir.path().join("mokuro.db");
        let write = |db: &Database| {
            db.log_audit_event(&crate::NewAuditEvent::new("probe"))
                .unwrap();
        };
        let reading = Connection::open(&path).unwrap();
        reading.execute_batch("BEGIN").unwrap();
        let _: i64 = reading
            .query_row("SELECT count(*) FROM users", [], |r| r.get(0))
            .unwrap();
        // More in the `-wal` file than the read has seen.
        write(&db);
        let slowest = std::thread::scope(|s| {
            let open = s.spawn(|| {
                let started = Instant::now();
                let options = DbOptions {
                    busy_timeout_ms: WAIT_MS,
                    ..quick()
                };
                let second = Database::open_with(&path, &options).unwrap();
                second.fold_wal(WAIT_MS).unwrap();
                (started.elapsed(), second)
            });
            let mut slowest = Duration::ZERO;
            loop {
                let last = open.is_finished();
                let started = Instant::now();
                write(&db);
                slowest = slowest.max(started.elapsed());
                if last {
                    break;
                }
                // Without a pause the writes leave the second open no turn at all.
                std::thread::sleep(Duration::from_millis(1));
            }
            let (took, second) = open.join().unwrap();
            assert!(took < SOON, "the second open and its fold took {took:?}");
            // Only the fold goes without the timeout.
            assert_eq!(second.live_busy_timeout_ms().unwrap(), i64::from(WAIT_MS));
            write(&second);
            slowest
        });
        assert!(slowest < SOON, "a write took {slowest:?}");
        reading.execute_batch("COMMIT").unwrap();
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
