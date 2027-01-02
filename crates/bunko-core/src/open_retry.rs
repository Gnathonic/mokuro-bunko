//! Trying again to open a SQLite database whose `-shm` file cannot be used yet. For
//! `mokuro.db` and `analytics.sqlite` (`bunko-db`) and a connected library's own
//! databases (`bunko-remote`); the caller reads SQLite's code out of its error.

use std::fmt::Display;
use std::path::Path;
use std::time::{Duration, Instant};

/// No new try to open a database starts later than this after the first one, while its
/// errors are ones that may pass ([`may_pass`]).
pub const OPEN_RETRY_FOR: Duration = Duration::from_secs(5);
pub const OPEN_RETRY_EVERY: Duration = Duration::from_millis(75);

/// Is SQLite's extended result `code` an I/O error an open may get over by trying again?
/// These are the codes of the `-shm` file (it cannot be cut to a size, opened, sized,
/// locked or mapped). On Windows an open meets them while another process still has that
/// file mapped, as a server that is ending does; the codes themselves do not say why.
pub fn may_pass(code: i32) -> bool {
    matches!(
        code,
        1546 // SQLITE_IOERR_TRUNCATE
            | 4618 // SQLITE_IOERR_SHMOPEN
            | 4874 // SQLITE_IOERR_SHMSIZE
            | 5130 // SQLITE_IOERR_SHMLOCK
            | 5386 // SQLITE_IOERR_SHMMAP
    )
}

/// Run `open`, a whole open that makes its own connections, again while it fails with an
/// error whose `code` [`may_pass`]. No try starts once [`OPEN_RETRY_FOR`] is over. That
/// bounds the tries, not the time: one that has started may finish, and it waits for
/// locks as long as any open does. `path` (the file, or a folder of them) is for the log.
pub fn retry_open<T, E: Display>(
    path: &Path,
    code: impl Fn(&E) -> Option<i32>,
    open: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    retry_open_by(path, Instant::now, std::thread::sleep, code, open)
}

/// [`retry_open`] by the clock `now` and the sleep `pause`.
pub fn retry_open_by<T, E: Display>(
    path: &Path,
    now: impl Fn() -> Instant,
    mut pause: impl FnMut(Duration),
    code: impl Fn(&E) -> Option<i32>,
    mut open: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let passes = |e: &E| code(e).is_some_and(may_pass);
    // `e` for the log, with SQLite's code when it has one.
    let with_code = |e: &E| match code(e) {
        Some(code) => format!("{e} (SQLite code {code})"),
        None => e.to_string(),
    };
    let deadline = now() + OPEN_RETRY_FOR;
    let mut last = match open() {
        Err(e) if passes(&e) => e,
        done => return done,
    };
    let first = with_code(&last);
    tracing::info!(
        "{} cannot be opened yet: {first}; trying again for up to {} s",
        path.display(),
        OPEN_RETRY_FOR.as_secs()
    );
    let mut tries = 1;
    while now() < deadline {
        pause(OPEN_RETRY_EVERY);
        // The sleep may have taken longer than it was asked to.
        if now() >= deadline {
            break;
        }
        tries += 1;
        match open() {
            Err(e) => {
                let stop = !passes(&e);
                last = e;
                if stop {
                    break;
                }
            }
            done => return done,
        }
    }
    tracing::warn!(
        "{} could not be opened in {tries} tries: first {first}, last {}",
        path.display(),
        with_code(&last)
    );
    Err(last)
}
