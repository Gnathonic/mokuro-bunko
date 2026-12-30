//! The crate's error type.
//!
//! 0.5.2 signals every caller mistake with a `ValueError` whose message the HTTP layer
//! copies into `{"error": msg}` (and the admin API turns into a 409 when the lowercased
//! message contains "already exists"). [`DbError::Invalid`] and [`DbError::Conflict`]
//! carry those messages verbatim — `Display` is exactly the Python text — and the split
//! between them is the 400/409 split the admin API derives from the message.

use bunko_core::no_room;
use std::path::PathBuf;

/// Result alias used throughout the crate.
pub type Result<T, E = DbError> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// A caller-supplied value was refused (Python `ValueError`): validation, an unknown
    /// role, a bad duration, a deleted account's name, an unknown token kind...
    #[error("{0}")]
    Invalid(String),
    /// A uniqueness conflict: `Username '<u>' already exists`.
    #[error("{0}")]
    Conflict(String),
    /// An audit query argument that cannot be used (a date, a cursor). HTTP 400.
    #[error("{0}")]
    AuditQuery(String),
    /// A stored row holds a value this build cannot represent (e.g. an unknown role).
    /// 0.5.2 raised an unhandled exception (HTTP 500) for these.
    #[error("corrupt {table} row: {detail}")]
    CorruptRow { table: &'static str, detail: String },
    #[error("cannot create the database directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("password hashing failed: {0}")]
    Hash(#[from] bcrypt::BcryptError),
    #[error("database error: {}", sqlite_text(.0))]
    Sqlite(#[from] rusqlite::Error),
}

/// SQLite's own message, after ours when it found no room: some of those say no more than
/// "disk I/O error".
fn sqlite_text(e: &rusqlite::Error) -> String {
    if found_no_room(e) {
        format!("{} ({e})", no_room::TEXT)
    } else {
        e.to_string()
    }
}

fn found_no_room(e: &rusqlite::Error) -> bool {
    e.sqlite_error()
        .is_some_and(|e| no_room::is_no_room(e.extended_code))
}

impl DbError {
    pub(crate) fn invalid(msg: impl Into<String>) -> Self {
        DbError::Invalid(msg.into())
    }

    /// True when the file itself is damaged or is no database (`SQLITE_CORRUPT`,
    /// `SQLITE_NOTADB`): the one case where moving a file aside is right. A locked,
    /// read-only or unreachable file is healthy and must stay where it is.
    pub fn is_corrupt(&self) -> bool {
        matches!(
            self,
            DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if matches!(
                    e.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    }

    /// True when SQLite had no room to write ([`no_room::is_no_room`]). To a client it is
    /// [`no_room::TEXT`]: not "full" alone, since a failing disk can look the same.
    pub fn is_disk_full(&self) -> bool {
        matches!(self, DbError::Sqlite(e) if found_no_room(e))
    }

    /// True for SQLite's "database is locked" (`SQLITE_BUSY` and its extended codes).
    pub fn is_busy(&self) -> bool {
        matches!(self, DbError::Sqlite(e) if crate::database::is_busy(e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::ffi;

    fn sqlite(code: i32) -> DbError {
        DbError::Sqlite(rusqlite::Error::SqliteFailure(
            ffi::Error::new(code),
            Some("SQLite's own words".into()),
        ))
    }

    /// `bunko-core` has no SQLite: it knows the codes by number.
    #[test]
    fn no_room_is_these_codes_and_says_so() {
        let shm = [ffi::SQLITE_IOERR_SHMSIZE, ffi::SQLITE_IOERR_IN_PAGE];
        for code in 0..=0xffff {
            let full = code & 0xff == ffi::SQLITE_FULL || (cfg!(unix) && shm.contains(&code));
            assert_eq!(sqlite(code).is_disk_full(), full, "{code}");
        }
        for code in [ffi::SQLITE_FULL].into_iter().chain(shm) {
            let said = sqlite(code).to_string();
            if sqlite(code).is_disk_full() {
                assert_eq!(
                    said,
                    "database error: the server's disk is full or cannot be written \
                     (SQLite's own words)"
                );
            }
        }
        assert_eq!(
            sqlite(ffi::SQLITE_IOERR_WRITE).to_string(),
            "database error: SQLite's own words"
        );
        assert!(!DbError::invalid("full").is_disk_full());
    }
}
