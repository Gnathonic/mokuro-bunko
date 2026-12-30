//! When SQLite found no room on the server's disk. For `bunko-db` and `bunko-remote`; the
//! caller reads SQLite's code out of its error.

/// What the log and a client read then. Not "full" alone: SQLite has the same codes for a
/// disk that fails.
pub const TEXT: &str = "the server's disk is full or cannot be written";

/// Does SQLite's extended result `code` say that there was no room for a write?
///
/// Besides `SQLITE_FULL`, two of SQLite's I/O codes count on Unix, so that a client hears about
/// the disk and not only "disk I/O error". They do not count on Windows: an open meets the
/// first there while another process still has the file mapped
/// ([`may_pass`](crate::open_retry::may_pass)).
pub fn is_no_room(code: i32) -> bool {
    match code {
        4874 // SQLITE_IOERR_SHMSIZE
        | 8714 // SQLITE_IOERR_IN_PAGE
            => cfg!(unix),
        _ => code & 0xff == 13, // SQLITE_FULL
    }
}
