//! The size and free space of the filesystem a store's folder lives on.
//!
//! [`DiskProbe`] asks the operating system (`statvfs` on Linux and macOS,
//! `GetDiskFreeSpaceExW` on Windows, both through `fs4`); tests inject a
//! [`DiskSpace`] of their own so no test depends on the real disk.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;

/// One reading of a filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Its whole size, bytes.
    pub total: u64,
    /// What this process may still write, bytes.
    pub available: u64,
}

/// Where readings come from.
pub trait DiskSpace: Send + Sync {
    /// The filesystem that holds `dir`.
    fn space(&self, dir: &Path) -> io::Result<Space>;
}

/// The operating system's answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsDisk;

impl DiskSpace for OsDisk {
    fn space(&self, dir: &Path) -> io::Result<Space> {
        let s = fs4::statvfs(dir)?;
        Ok(Space {
            total: s.total_space(),
            available: s.available_space(),
        })
    }
}

/// [`DiskProbe::roomy`]'s disk.
#[derive(Debug, Clone, Copy, Default)]
struct Roomy;

impl DiskSpace for Roomy {
    fn space(&self, _: &Path) -> io::Result<Space> {
        Ok(Space {
            total: 1 << 40,
            available: 1 << 39,
        })
    }
}

/// The [`DiskSpace`] a store uses ([`OsDisk`] unless a test sets another).
#[derive(Clone)]
pub struct DiskProbe(Arc<dyn DiskSpace>);

impl DiskProbe {
    pub fn new(d: impl DiskSpace + 'static) -> DiskProbe {
        DiskProbe(Arc::new(d))
    }

    /// A 1 TiB filesystem with half of it free: the disk tests run on unless they set
    /// their own (none depends on the real one).
    #[doc(hidden)]
    pub fn roomy() -> DiskProbe {
        DiskProbe::new(Roomy)
    }

    pub fn space(&self, dir: &Path) -> io::Result<Space> {
        self.0.space(dir)
    }
}

impl Default for DiskProbe {
    fn default() -> DiskProbe {
        DiskProbe::new(OsDisk)
    }
}

impl fmt::Debug for DiskProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DiskProbe")
    }
}

/// Whether SQLite stopped for lack of room ([`bunko_core::no_room`]).
pub fn sqlite_full(e: &rusqlite::Error) -> bool {
    e.sqlite_error()
        .is_some_and(|f| bunko_core::no_room::is_no_room(f.extended_code))
}

/// Whether `e` says the disk has no room: the OS's "no space" or "quota exceeded",
/// or a SQLite error that does ([`sqlite_full`]) carried inside.
pub fn no_space(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) || e
        .get_ref()
        .and_then(|i| i.downcast_ref::<rusqlite::Error>())
        .is_some_and(sqlite_full)
}

/// SQLite's extended result code carried inside `e` ([`sql_io`]).
pub(crate) fn sqlite_code(e: &io::Error) -> Option<i32> {
    match e.get_ref()?.downcast_ref::<rusqlite::Error>()? {
        rusqlite::Error::SqliteFailure(f, _) => Some(f.extended_code),
        _ => None,
    }
}

/// A SQLite error as an `io::Error`: no room ([`sqlite_full`]) is `StorageFull` (507 to
/// a client, not 500), everything else `Other`.
pub(crate) fn sql_io(e: rusqlite::Error) -> io::Error {
    if sqlite_full(&e) {
        io::Error::new(io::ErrorKind::StorageFull, e)
    } else {
        io::Error::other(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_database_reads_as_no_space() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE t(x BLOB)").unwrap();
        let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        c.pragma_update(None, "max_page_count", pages + 2).unwrap();
        let e = (0..100)
            .find_map(|_| c.execute("INSERT INTO t VALUES(zeroblob(4096))", []).err())
            .expect("the database fills");
        assert!(sqlite_full(&e), "{e:?}");
        let io = sql_io(e);
        assert_eq!(io.kind(), io::ErrorKind::StorageFull);
        assert!(no_space(&io));
        assert!(!no_space(&sql_io(rusqlite::Error::InvalidQuery)));
        assert!(no_space(&io::Error::from(io::ErrorKind::QuotaExceeded)));
        assert!(no_space(&io::Error::other(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            None
        ))));
    }

    /// Two of SQLite's I/O codes count too, but not on Windows, where an open meets them for
    /// other reasons. Trying an open again still sees the code.
    #[test]
    fn the_io_codes_that_read_as_no_space() {
        use rusqlite::ffi::{SQLITE_IOERR_IN_PAGE, SQLITE_IOERR_SHMSIZE, SQLITE_IOERR_WRITE};
        for (code, full) in [
            (SQLITE_IOERR_SHMSIZE, cfg!(unix)),
            (SQLITE_IOERR_IN_PAGE, cfg!(unix)),
            (SQLITE_IOERR_WRITE, false),
        ] {
            let io = sql_io(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ));
            assert_eq!(no_space(&io), full, "{code}");
            assert_eq!(io.kind() == io::ErrorKind::StorageFull, full, "{code}");
            assert_eq!(sqlite_code(&io), Some(code));
        }
    }

    #[test]
    fn the_os_reports_a_filesystem_with_room_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = OsDisk.space(dir.path()).unwrap();
        assert!(s.total > 0, "{s:?}");
        assert!(s.available <= s.total, "{s:?}");
    }
}
