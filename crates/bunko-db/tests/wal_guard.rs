//! What our patch makes of a page of the mapped `-shm` file that cannot be read or stored
//! (third_party/README.md): an error of that one statement, and an index the process can go
//! on with. To make the faults, the `-shm` file is cut under the map, or one page of the map
//! is made read-only. Each case runs in a process of its own.
#![cfg(target_os = "linux")]

use bunko_db::database::wal_faults;
use bunko_db::{Database, DbError};
use rusqlite::Connection;
use rusqlite::ffi::{self, SQLITE_BUSY_SNAPSHOT, SQLITE_IOERR_IN_PAGE};
use std::ops::Range;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const DIR: &str = "BUNKO_WAL_GUARD_DIR";
const PAGE: usize = 4096;

/// Run the `#[ignore]`d test `case` in a process of its own, on databases in `dir`.
fn child(case: &str, dir: &Path) -> std::process::Output {
    Command::new(std::env::current_exe().unwrap())
        .args([case, "--exact", "--ignored", "--nocapture"])
        .env(DIR, dir)
        .output()
        .unwrap()
}

/// [`child`], which has to end well.
fn child_passes(case: &str) {
    let dir = tempfile::tempdir().unwrap();
    let out = child(case, dir.path());
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{case}: {}\n{}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The database of a child; `None` in a run that names the ignored tests by hand.
fn db_path() -> Option<PathBuf> {
    std::env::var_os(DIR).map(|d| Path::new(&d).join("t.db"))
}

fn shm(db: &Path) -> PathBuf {
    db.with_extension("db-shm")
}

/// By path: a descriptor of the test's own would drop SQLite's locks on the file when it is
/// closed.
fn cut(db: &Path, len: u64) {
    let path = std::ffi::CString::new(shm(db).to_str().unwrap()).unwrap();
    let r = unsafe { libc::truncate(path.as_ptr(), len as libc::off_t) };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
}

fn open(db: &Path) -> Connection {
    let c = Connection::open(db).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    c
}

fn code(r: rusqlite::Result<()>) -> Option<i32> {
    match r {
        Ok(()) => None,
        Err(rusqlite::Error::SqliteFailure(e, _)) => Some(e.extended_code),
        Err(e) => panic!("{e}"),
    }
}

fn sum(c: &Connection) -> i64 {
    number(c, "SELECT sum(v) FROM t")
}

fn number(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn healthy(c: &Connection) {
    let said: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(said, "ok");
}

/// `t` with `rows` rows of about a page each, all with `v = 0`, and an empty WAL.
fn table(c: &Connection, rows: u32) {
    c.execute_batch(&format!(
        "CREATE TABLE t(k INTEGER PRIMARY KEY, v, pad);
         WITH r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<{rows})
           INSERT INTO t SELECT i, 0, randomblob(3500) FROM r;
         PRAGMA wal_checkpoint(TRUNCATE);"
    ))
    .unwrap();
}

/// Where the index of `db` is mapped (its first 32 KB, all that these tests use).
fn mapped(db: &Path) -> usize {
    let name = shm(db);
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines()
        .find(|l| l.ends_with(name.to_str().unwrap()) && l.split(' ').nth(2) == Some("00000000"))
        .and_then(|l| usize::from_str_radix(l.split('-').next()?, 16).ok())
        .expect("the index is mapped")
}

/// What may be done with these pages of the mapped index of `db`. The kernel sends SIGSEGV
/// for them, so the guard's handler gets that signal too.
fn allow(db: &Path, pages: Range<usize>, prot: libc::c_int) {
    unsafe {
        let mut bus: libc::sigaction = std::mem::zeroed();
        assert_eq!(libc::sigaction(libc::SIGBUS, std::ptr::null(), &mut bus), 0);
        let segv = libc::sigaction(libc::SIGSEGV, &bus, std::ptr::null_mut());
        assert_eq!(segv, 0);
    }
    let first = (mapped(db) + pages.start * PAGE) as *mut libc::c_void;
    let r = unsafe { libc::mprotect(first, pages.len() * PAGE, prot) };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
}

const READ: libc::c_int = libc::PROT_READ;
const READ_WRITE: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;

/// Page `n` of the index, writable or not.
fn writable(db: &Path, n: usize, yes: bool) {
    allow(db, n..n + 1, if yes { READ_WRITE } else { READ });
}

/// The two copies of the header differ, as after a process that stopped between them: the
/// next to read builds the index anew.
fn header_not_whole(db: &Path) {
    // The second copy begins at 48, and the counter of changes in it at 8.
    let changes = (mapped(db) + 48 + 8) as *mut u32;
    unsafe { changes.write_volatile(!changes.read_volatile()) };
}

/// The index is gone from under the open database: every statement answers with an error,
/// and once it can be stored again the same handle works, with all that was confirmed.
#[test]
fn a_lost_index_is_an_error_of_the_statement() {
    child_passes("lost_index");
}

#[test]
#[ignore = "a child of a_lost_index_is_an_error_of_the_statement"]
fn lost_index() {
    let Some(path) = db_path() else { return };
    let db = Database::open(&path).unwrap();
    let put = |v: i64| {
        db.with_writer_connection(|c| {
            c.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS t(v); INSERT INTO t VALUES({v})"
            ))
        })
    };
    put(1).unwrap();
    db.get_user("nobody").unwrap();
    assert_eq!(wal_faults(), 0);
    let len = std::fs::metadata(shm(&path)).unwrap().len();
    cut(&path, 0);
    let read = db.get_user("nobody").map(drop);
    match read {
        Err(DbError::Sqlite(e)) => assert_eq!(code(Err(e)), Some(SQLITE_IOERR_IN_PAGE)),
        other => panic!("{other:?}"),
    }
    assert_eq!(code(put(10)), Some(SQLITE_IOERR_IN_PAGE));
    assert!(wal_faults() >= 2, "{}", wal_faults());
    cut(&path, len);
    db.get_user("nobody").unwrap();
    put(100).unwrap();
    db.with_writer_connection(|c| {
        assert_eq!(sum(c), 101);
        healthy(c);
    });
    drop(db);
    assert_eq!(sum(&open(&path)), 101);
}

/// The index can be read but not stored: reading goes on, with what was written last.
#[test]
fn reading_goes_on_when_the_index_cannot_be_stored() {
    child_passes("read_only_index");
}

#[test]
#[ignore = "a child of reading_goes_on_when_the_index_cannot_be_stored"]
fn read_only_index() {
    let Some(path) = db_path() else { return };
    let (writer, reader) = (open(&path), open(&path));
    table(&writer, 3);
    writer.execute_batch("UPDATE t SET v = 1").unwrap();
    assert_eq!(sum(&reader), 3);
    writer.execute_batch("UPDATE t SET v = 2").unwrap();
    writable(&path, 0, false);
    // It would raise its read mark now.
    assert_eq!(sum(&reader), 6);
    assert_eq!(
        code(writer.execute_batch("UPDATE t SET v = 3")),
        Some(SQLITE_IOERR_IN_PAGE)
    );
    assert_eq!(sum(&reader), 6);
    assert!(wal_faults() >= 2, "{}", wal_faults());
    writable(&path, 0, true);
    writer.execute_batch("UPDATE t SET v = 4").unwrap();
    assert_eq!((sum(&reader), sum(&writer)), (12, 12));
}

/// A big transaction is taken back, and clearing its entries from the index stops half way.
/// The next writer has to notice and clear the rest; otherwise the index forgets pages of
/// that writer's own transaction, which was answered with success.
#[test]
fn a_clean_up_that_stopped_is_done_again() {
    child_passes("half_a_clean_up");
}

#[test]
#[ignore = "a child of a_clean_up_that_stopped_is_done_again"]
fn half_a_clean_up() {
    let Some(path) = db_path() else { return };
    let (writer, reader) = (open(&path), open(&path));
    table(&writer, 2000);
    writer
        .execute_batch("UPDATE t SET v = 1 WHERE k <= 100")
        .unwrap();
    // The page cache is small: the pages go to the WAL and into the index before the end of
    // the transaction. The first page of the index has room for 990 of them.
    writer
        .execute_batch("PRAGMA cache_size = 50; BEGIN; UPDATE t SET v = 99 WHERE k <= 1500")
        .unwrap();
    let before = wal_faults();
    writable(&path, 1, false);
    let _ = writer.execute_batch("ROLLBACK");
    writable(&path, 1, true);
    assert!(wal_faults() > before, "the clean-up met no fault");
    writer
        .execute_batch("PRAGMA cache_size = -200000; UPDATE t SET v = 2 WHERE k <= 1500")
        .unwrap();
    assert_eq!(sum(&reader), 3000);
    drop((writer, reader));
    let again = open(&path);
    assert_eq!(sum(&again), 3000);
    healthy(&again);
}

/// A savepoint is taken back, and the index cannot be stored, or not be read, half way. The
/// pages the connection holds of what was undone must not stay: with them it would go on to
/// read, and to write, what never was.
#[test]
fn an_undone_savepoint_stays_undone() {
    child_passes("half_an_undo");
}

#[test]
#[ignore = "a child of an_undone_savepoint_stays_undone"]
fn half_an_undo() {
    let Some(path) = db_path() else { return };
    // One inside a transaction: its entries are taken out of the hash table, which begins at
    // page 4. And one that is the transaction: each of its frames is looked up, and those
    // from 991 on are on page 1.
    for (name, begin, page, prot) in [
        ("inner.db", "BEGIN; SAVEPOINT s", 4, READ),
        ("outer.db", "SAVEPOINT s", 1, libc::PROT_NONE),
    ] {
        let path = path.with_file_name(name);
        let (writer, reader) = (open(&path), open(&path));
        table(&writer, 2000);
        writer
            .execute_batch("UPDATE t SET v = 1 WHERE k <= 100")
            .unwrap();
        writer
            .execute_batch(&format!(
                "PRAGMA cache_size = 50; {begin}; UPDATE t SET v = 99 WHERE k <= 1500"
            ))
            .unwrap();
        // These went to the WAL long ago, and now they are in the page cache once more.
        let some = "SELECT sum(v) FROM t WHERE k BETWEEN 1201 AND 1220";
        assert_eq!(number(&writer, some), 20 * 99, "{name}");
        let before = wal_faults();
        allow(&path, page..page + 1, prot);
        let said = code(writer.execute_batch("ROLLBACK TO s"));
        allow(&path, page..page + 1, READ_WRITE);
        assert_eq!(said, Some(SQLITE_IOERR_IN_PAGE), "{name}");
        assert!(wal_faults() > before, "{name}");
        // The whole transaction is over, as after any I/O error.
        assert!(writer.is_autocommit(), "{name}");
        assert_eq!(number(&writer, some), 0, "{name}");
        writer.execute_batch("UPDATE t SET v = v + 2").unwrap();
        assert_eq!((sum(&writer), sum(&reader)), (4100, 4100), "{name}");
        drop((writer, reader));
        let again = open(&path);
        assert_eq!(sum(&again), 4100, "{name}");
        healthy(&again);
    }
}

/// Building the index anew stops half way. A transaction that has been reading since before
/// must not go on to write with what is there now: it gets the answer it gets when somebody
/// else has written.
#[test]
fn nobody_writes_with_half_an_index() {
    child_passes("half_a_rebuild");
}

#[test]
#[ignore = "a child of nobody_writes_with_half_an_index"]
fn half_a_rebuild() {
    let Some(path) = db_path() else { return };
    let (writer, reader, since_before) = (open(&path), open(&path), open(&path));
    table(&writer, 2000);
    writer
        .execute_batch("UPDATE t SET v = 1 WHERE k <= 100")
        .unwrap();
    since_before.execute_batch("BEGIN").unwrap();
    assert_eq!((sum(&since_before), sum(&reader)), (100, 100));
    // The frames of a big transaction that is taken back stay in the WAL, while its entries
    // are out of the hash table (pages 4 to 7). A rebuild finds the frames and has to store
    // there.
    writer
        .execute_batch(
            "PRAGMA cache_size = 50; BEGIN; UPDATE t SET v = 99 WHERE k <= 1500; ROLLBACK",
        )
        .unwrap();
    header_not_whole(&path);
    let before = wal_faults();
    writable(&path, 5, false);
    let read = reader.query_row("SELECT sum(v) FROM t", [], |_| Ok(()));
    writable(&path, 5, true);
    assert_eq!(code(read), Some(SQLITE_IOERR_IN_PAGE));
    assert!(wal_faults() > before);
    assert_eq!(
        code(since_before.execute_batch("UPDATE t SET v = 7 WHERE k = 1")),
        Some(SQLITE_BUSY_SNAPSHOT)
    );
    // What it reads is not touched, and after its end it writes like everybody else.
    assert_eq!(sum(&since_before), 100);
    since_before.execute_batch("ROLLBACK").unwrap();
    assert_eq!((sum(&reader), sum(&writer)), (100, 100));
    since_before
        .execute_batch("UPDATE t SET v = 2 WHERE k <= 1500")
        .unwrap();
    assert_eq!((sum(&reader), sum(&writer)), (3000, 3000));
    drop((writer, reader, since_before));
    let again = open(&path);
    assert_eq!(sum(&again), 3000);
    healthy(&again);
}

/// Building the index anew stores what differs, entry by entry, and nothing else. So no store
/// touches two pages at once, and an index with only its header missing leaves the other
/// pages alone.
#[test]
fn a_rebuild_stores_only_what_differs() {
    child_passes("rebuild_in_place");
}

#[test]
#[ignore = "a child of a_rebuild_stores_only_what_differs"]
fn rebuild_in_place() {
    let Some(path) = db_path() else { return };
    let (writer, reader) = (open(&path), open(&path));
    table(&writer, 2000);
    assert_eq!(sum(&reader), 0);
    writer
        .execute_batch("UPDATE t SET v = 1 WHERE k <= 1500")
        .unwrap();
    header_not_whole(&path);
    allow(&path, 1..8, READ);
    assert_eq!(
        code(reader.query_row("SELECT 1 FROM t", [], |_| Ok(()))),
        None
    );
    assert_eq!((sum(&reader), sum(&writer)), (1500, 1500));
    assert_eq!(wal_faults(), 0);
    allow(&path, 1..8, READ_WRITE);
    writer.execute_batch("UPDATE t SET v = 2").unwrap();
    assert_eq!(sum(&reader), 4000);
    healthy(&reader);
}

/// A checkpoint reads the header of the index and then cannot store. Its connection must not
/// take that for its own next look at the database: it has pages from before in its cache.
#[test]
fn a_checkpoint_that_stopped_hides_no_change() {
    child_passes("half_a_checkpoint");
}

#[test]
#[ignore = "a child of a_checkpoint_that_stopped_hides_no_change"]
fn half_a_checkpoint() {
    let Some(path) = db_path() else { return };
    let (writer, reader) = (open(&path), open(&path));
    table(&writer, 3);
    writer.execute_batch("UPDATE t SET v = 1").unwrap();
    assert_eq!(sum(&reader), 3);
    writer.execute_batch("UPDATE t SET v = 2").unwrap();
    writable(&path, 0, false);
    let said = reader.query_row("PRAGMA wal_checkpoint", [], |_| Ok(()));
    writable(&path, 0, true);
    assert_eq!(code(said), Some(SQLITE_IOERR_IN_PAGE));
    assert_eq!(sum(&reader), 6);
    reader.execute_batch("UPDATE t SET v = v + 1").unwrap();
    assert_eq!((sum(&reader), sum(&writer)), (9, 9));
}

/// A new page of the index is written in full, so that all of it is in the file before it is
/// used.
#[test]
fn new_pages_of_the_index_are_written_in_full() {
    child_passes("new_pages");
}

static WRITTEN: AtomicUsize = AtomicUsize::new(0);

type Pwrite = unsafe extern "C" fn(
    libc::c_int,
    *const libc::c_void,
    libc::size_t,
    libc::off_t,
) -> libc::ssize_t;

/// `pwrite`, which counts what goes to the index.
unsafe extern "C" fn counting(
    fd: libc::c_int,
    from: *const libc::c_void,
    len: libc::size_t,
    at: libc::off_t,
) -> libc::ssize_t {
    let file = std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
    let written = unsafe { libc::pwrite(fd, from, len, at) };
    if file.to_string_lossy().ends_with("-shm") && written > 0 {
        WRITTEN.fetch_add(written as usize, Ordering::Relaxed);
    }
    written
}

#[test]
#[ignore = "a child of new_pages_of_the_index_are_written_in_full"]
fn new_pages() {
    let Some(path) = db_path() else { return };
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        let set = (*vfs).xSetSystemCall.unwrap();
        let ours = std::mem::transmute::<Pwrite, unsafe extern "C" fn()>(counting);
        assert_eq!(set(vfs, c"pwrite".as_ptr(), Some(ours)), ffi::SQLITE_OK);
    }
    let c = open(&path);
    table(&c, 3);
    let len = std::fs::metadata(shm(&path)).unwrap().len() as usize;
    assert_eq!((len, WRITTEN.load(Ordering::Relaxed)), (8 * PAGE, len));
}

/// A SIGBUS that has nothing to do with the index is not swallowed: it ends the process, as
/// it does without the guard.
#[test]
fn a_signal_from_elsewhere_ends_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let out = child("signal_from_elsewhere", dir.path());
    assert!(dir.path().join("armed").exists(), "ended before");
    assert_eq!(out.status.signal(), Some(libc::SIGBUS), "{}", out.status);
}

#[test]
#[ignore = "a child of a_signal_from_elsewhere_ends_the_process"]
fn signal_from_elsewhere() {
    let Some(path) = db_path() else { return };
    let c = open(&path);
    table(&c, 3);
    std::fs::write(path.with_file_name("armed"), "").unwrap();
    unsafe { libc::raise(libc::SIGBUS) };
    panic!("still here");
}

/// Two places have no guard, since half of what is stored there would be a valid index with
/// wrong numbers: a fault there ends the process, and the next to open the database (nobody
/// else has it open here) finds all that was confirmed.
#[test]
fn a_fault_at_the_two_places_without_a_guard_ends_the_process() {
    for place in [HEADER_COPY, RESTART] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("place"), place.to_string()).unwrap();
        let out = child("unguarded_place", dir.path());
        assert!(dir.path().join("armed").exists(), "{place}: ended before");
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGBUS),
            "{place}: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let c = open(&dir.path().join("t.db"));
        // The last change was not confirmed: it is there, or it is not.
        let v = sum(&c);
        assert!((1..=2).contains(&v), "{place}: {v}");
        healthy(&c);
        c.execute_batch("UPDATE t SET v = 5").unwrap();
        assert_eq!(sum(&open(&dir.path().join("t.db"))), 5);
    }
}

/// What our patch hands to SQLite's test callback there, and just before the last copy of the
/// header.
const RESTART: i32 = 651;
const HEADER_COPY: i32 = 652;
const BEFORE_HEADER_COPY: i32 = 653;

static CUT_AT: OnceLock<(i32, PathBuf)> = OnceLock::new();

extern "C" fn cut_there(place: i32) -> i32 {
    if let Some((at, db)) = CUT_AT.get()
        && *at == place
    {
        cut(db, 0);
    }
    0
}

/// From now on the index of `db` is gone whenever SQLite comes to `place`.
fn cut_at(place: i32, db: PathBuf) {
    CUT_AT.set((place, db)).unwrap();
    let cb: extern "C" fn(i32) -> i32 = cut_there;
    unsafe { ffi::sqlite3_test_control(ffi::SQLITE_TESTCTRL_FAULT_INSTALL, cb) };
}

#[test]
#[ignore = "a child of a_fault_at_the_two_places_without_a_guard_ends_the_process"]
fn unguarded_place() {
    let Some(path) = db_path() else { return };
    let c = open(&path);
    c.execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES(0)")
        .unwrap();
    // Anywhere else the same fault is caught.
    let len = std::fs::metadata(shm(&path)).unwrap().len();
    cut(&path, 0);
    assert_eq!(
        code(c.execute_batch("UPDATE t SET v = 7")),
        Some(SQLITE_IOERR_IN_PAGE)
    );
    cut(&path, len);
    // The checkpoint copies the whole WAL, so the next change starts it anew.
    c.execute_batch("UPDATE t SET v = 1; PRAGMA wal_checkpoint;")
        .unwrap();
    let place = std::fs::read_to_string(path.with_file_name("place")).unwrap();
    std::fs::write(path.with_file_name("armed"), "").unwrap();
    cut_at(place.parse().unwrap(), path);
    let r = c.execute_batch("UPDATE t SET v = 2");
    panic!("still here: {r:?}");
}

/// The last copy of the header has no guard, so a store that changes nothing goes to the same
/// page just before it, with the guard: a page that cannot be stored is found out there.
#[test]
fn a_fault_just_before_the_last_copy_of_the_header_is_an_error() {
    child_passes("before_the_header_copy");
}

#[test]
#[ignore = "a child of a_fault_just_before_the_last_copy_of_the_header_is_an_error"]
fn before_the_header_copy() {
    let Some(path) = db_path() else { return };
    let c = open(&path);
    table(&c, 3);
    c.execute_batch("UPDATE t SET v = 1").unwrap();
    let len = std::fs::metadata(shm(&path)).unwrap().len();
    cut_at(BEFORE_HEADER_COPY, path.clone());
    let said = code(c.execute_batch("UPDATE t SET v = 2"));
    let none = std::ptr::null::<libc::c_void>();
    unsafe { ffi::sqlite3_test_control(ffi::SQLITE_TESTCTRL_FAULT_INSTALL, none) };
    assert_eq!(said, Some(SQLITE_IOERR_IN_PAGE));
    cut(&path, len);
    // The change was not confirmed: it is there, or it is not.
    let v = sum(&c);
    assert!([3, 6].contains(&v), "{v}");
    c.execute_batch("UPDATE t SET v = 5").unwrap();
    assert_eq!(sum(&open(&path)), 15);
    healthy(&c);
}
