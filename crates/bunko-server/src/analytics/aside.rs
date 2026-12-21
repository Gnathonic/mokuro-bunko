//! An `analytics.sqlite` that is damaged, or no database at all, is moved aside so that
//! the server can start a new one ([`replace_damaged`]). It may be something the owner
//! wants back, and nothing proves that it was ever this server's file. So a move
//! replaces nothing, and what was moved is never deleted here: `doctor` lists it
//! ([`moved_aside`]), and the owner deletes it.

use bunko_db::analytics::{AnalyticsDb, FILE_NAME};
use bunko_remote::folder::rename_new;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What belongs to a database file, in the order it is moved. The file itself goes last:
/// a server killed half way finds it still damaged and moves it too, and no new database
/// ever starts beside an old `-wal`, which SQLite would delete.
const PARTS: [&str; 3] = ["-shm", "-wal", ""];
/// Names tried for files moved aside in one second.
const SAME_SECOND: u32 = 1000;
/// Held (an OS lock, gone with its process) by the one server that replaces the file. It
/// stays: deleting a lock file lets two processes hold "the" lock.
const LOCK_FILE: &str = ".analytics.lock";
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_EVERY: Duration = Duration::from_millis(50);

/// `analytics.sqlite.broken-<epoch seconds>[-<n>]`.
fn aside_name(ts: i64, n: u32) -> String {
    match n {
        0 => format!("{FILE_NAME}.broken-{ts}"),
        n => format!("{FILE_NAME}.broken-{ts}-{n}"),
    }
}

/// Is `name` exactly a name [`move_aside`] gives a database file or its `-wal`/`-shm`?
fn is_aside_name(name: &str) -> bool {
    let stem = name
        .strip_suffix("-wal")
        .or_else(|| name.strip_suffix("-shm"))
        .unwrap_or(name);
    let Some(rest) = stem
        .strip_prefix(FILE_NAME)
        .and_then(|r| r.strip_prefix(".broken-"))
    else {
        return false;
    };
    let (ts, n) = rest.split_once('-').unwrap_or((rest, "0"));
    let (Ok(ts), Ok(n)) = (ts.parse::<i64>(), n.parse::<u32>()) else {
        return false;
    };
    n <= SAME_SECOND && ts > 0 && aside_name(ts, n) == stem
}

/// The files moved aside beside `database` (`mokuro.db`; [`FILE_NAME`] is its sibling),
/// each with its size, by name. A link counts as itself, not as what it points to.
pub fn moved_aside(database: &Path) -> Vec<(PathBuf, u64)> {
    let Some(entries) = database
        .parent()
        .and_then(|dir| bunko_store::fs::read_dir(dir).ok())
    else {
        return Vec::new();
    };
    let mut found: Vec<(PathBuf, u64)> = entries
        .flatten()
        .filter(|e| is_aside_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| {
            let meta = bunko_store::fs::symlink_metadata(e.path()).ok()?;
            (!meta.is_dir()).then(|| (e.path(), meta.len()))
        })
        .collect();
    found.sort();
    found
}

fn with(path: &Path, suffix: &str) -> PathBuf {
    let mut p = OsString::from(path);
    p.push(suffix);
    p.into()
}

fn there(path: &Path) -> bool {
    bunko_store::fs::symlink_metadata(path).is_ok()
}

/// Rename `path` and what belongs to it to `to`, replacing nothing. All or none: what was
/// renamed goes back when a later part cannot be.
fn move_parts(path: &Path, to: &Path) -> io::Result<()> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for part in PARTS {
        let (from, to) = (with(path, part), with(to, part));
        if !part.is_empty() && !there(&from) {
            continue;
        }
        if let Err(e) = rename_new(&from, &to, false) {
            for (from, to) in moved.iter().rev() {
                if let Err(back) = rename_new(to, from, false) {
                    tracing::warn!(
                        "[ANALYTICS] {} stays where it is, it cannot be moved back ({back})",
                        to.display()
                    );
                }
            }
            return Err(e);
        }
        moved.push((from, to));
    }
    Ok(())
}

/// Move the file at `path` and its `-wal`/`-shm` to the first free [`aside_name`].
/// Returns the file's new path.
fn move_aside(path: &Path, now_s: i64) -> io::Result<PathBuf> {
    for n in 0..=SAME_SECOND {
        let to = path.with_file_name(aside_name(now_s.max(1), n));
        if PARTS.iter().any(|part| there(&with(&to, part))) {
            continue;
        }
        match move_parts(path, &to) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            done => return done.map(|()| to),
        }
    }
    Err(io::Error::other("no free name to move it to"))
}

/// The lock of [`LOCK_FILE`] beside `path`; waits up to `wait` for another holder.
// Beside the databases, never in a library store, and only an OS file can be locked.
#[allow(clippy::disallowed_methods)]
fn lock(path: &Path, wait: Duration) -> io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        // Windows locks no handle that can only append.
        .read(true)
        .open(path.with_file_name(LOCK_FILE))?;
    let mut waited = Duration::ZERO;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
            Err(std::fs::TryLockError::WouldBlock) if waited >= wait => {
                return Err(io::Error::other("another server is replacing it"));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(LOCK_EVERY);
                waited += LOCK_EVERY;
            }
        }
    }
}

/// Put a new database at `path`, where an open found a damaged file, and move that one
/// aside. One server at a time: whoever comes second finds the new file, and uses it.
/// `Err` says why there is none; the file is then where it was.
pub(super) fn replace_damaged(path: &Path, now_s: i64) -> Result<AnalyticsDb, String> {
    replace_damaged_within(path, now_s, LOCK_WAIT)
}

fn replace_damaged_within(path: &Path, now_s: i64, wait: Duration) -> Result<AnalyticsDb, String> {
    let _one = lock(path, wait).map_err(|e| format!("is damaged and stays as it is ({e})"))?;
    let damage = match AnalyticsDb::open(path) {
        Ok(db) => return Ok(db),
        Err(e) if e.is_corrupt() => e,
        Err(e) => return Err(format!("cannot be opened ({e}) and stays as it is")),
    };
    let aside = move_aside(path, now_s).map_err(|e| {
        format!("is damaged ({damage}) and stays as it is: it cannot be moved aside ({e})")
    })?;
    tracing::warn!(
        "[ANALYTICS] {} is damaged ({damage}); moved it to {}, where it stays until you delete it, and starting a new one",
        path.display(),
        aside.display()
    );
    AnalyticsDb::open(path).map_err(|e| format!("cannot be made again ({e})"))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Bytes no database has, long enough for SQLite to read them as a header.
    fn sentinel(name: &str) -> Vec<u8> {
        format!("not a database: {name}\n").repeat(400).into_bytes()
    }

    /// Every entry of `dir` by name: a file's bytes, a link's target.
    fn listing(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let bytes = match std::fs::read_link(e.path()) {
                    Ok(target) => target.to_string_lossy().into_owned().into_bytes(),
                    Err(_) => std::fs::read(e.path()).unwrap_or_default(),
                };
                (e.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }

    fn works(db: &AnalyticsDb) {
        db.meta_set("works", "1").unwrap();
        assert_eq!(db.meta_get("works").unwrap().as_deref(), Some("1"));
    }

    #[test]
    fn only_names_a_move_gives_are_its_names() {
        let base = "analytics.sqlite.broken-1700000000";
        for yes in ["", "-1", "-1000", "-wal", "-shm", "-1-wal", "-1000-shm"] {
            assert!(is_aside_name(&format!("{base}{yes}")), "{yes}");
        }
        for no in [
            "-0",
            "-01",
            "-1001",
            "-1-1",
            "-",
            "-x",
            "-+1",
            ".txt",
            "-wal-wal",
            "-journal",
            "-WAL",
            "-1 ",
            "0000000000000000",
        ] {
            assert!(!is_aside_name(&format!("{base}{no}")), "{no}");
        }
        for no in [
            FILE_NAME,
            "analytics.sqlite-wal",
            "analytics.sqlite.broken-",
            "analytics.sqlite.broken-0",
            "analytics.sqlite.broken--5",
            "analytics.sqlite.broken-+5",
            "analytics.sqlite.broken-007",
            "Analytics.sqlite.broken-5",
            "xanalytics.sqlite.broken-5",
            "mokuro.db.broken-5",
        ] {
            assert!(!is_aside_name(no), "{no}");
        }
    }

    /// Something else at the path, and names like the ones a move gives, taken: every byte
    /// is still there afterwards, under a name of its own.
    #[test]
    fn a_move_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, sentinel("main")).unwrap();
        let taken = [
            "analytics.sqlite.broken-5",
            // Only a part of the second name is taken.
            "analytics.sqlite.broken-5-1-wal",
            "analytics.sqlite.broken-5-x",
            "analytics.sqlite.broken-05",
        ];
        for name in taken {
            std::fs::write(dir.path().join(name), sentinel(name)).unwrap();
        }
        works(&replace_damaged(&path, 5).unwrap());
        let now = listing(dir.path());
        assert_eq!(now["analytics.sqlite.broken-5-2"], sentinel("main"));
        for name in taken {
            assert_eq!(now[name], sentinel(name), "{name}");
        }
        let found: Vec<(String, u64)> = moved_aside(&dir.path().join("mokuro.db"))
            .into_iter()
            .map(|(p, size)| (p.file_name().unwrap().to_string_lossy().into_owned(), size))
            .collect();
        let size = |name: &str| (name.to_string(), now[name].len() as u64);
        assert_eq!(
            found,
            [
                size("analytics.sqlite.broken-5"),
                size("analytics.sqlite.broken-5-1-wal"),
                size("analytics.sqlite.broken-5-2"),
            ]
        );
    }

    /// `-wal` and `-shm` go with their file; when one part cannot be moved, none is.
    #[test]
    fn the_parts_move_together_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for part in PARTS {
            std::fs::write(with(&path, part), sentinel(part)).unwrap();
        }
        let before = listing(dir.path());
        // The main file's new name is taken: the sidecars, moved first, come back.
        let to = dir.path().join(aside_name(7, 0));
        std::fs::write(&to, sentinel("taken")).unwrap();
        let e = move_parts(&path, &to).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_file(&to).unwrap();
        assert_eq!(listing(dir.path()), before);
        assert_eq!(move_aside(&path, 7).unwrap(), to);
        let after = listing(dir.path());
        assert_eq!(after.len(), 3);
        for part in PARTS {
            assert_eq!(
                after[&format!("{}{part}", aside_name(7, 0))],
                sentinel(part)
            );
        }
    }

    /// Killed before or after any part of a move: the next start finishes it, and nothing is lost.
    #[test]
    fn a_move_cut_short_loses_nothing() {
        for done in 0..PARTS.len() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(FILE_NAME);
            for part in PARTS {
                std::fs::write(with(&path, part), sentinel(part)).unwrap();
            }
            for part in &PARTS[..done] {
                let to = dir.path().join(aside_name(7, 0));
                std::fs::rename(with(&path, part), with(&to, part)).unwrap();
            }
            works(&replace_damaged(&path, 9).unwrap());
            let after = listing(dir.path());
            for (i, part) in PARTS.iter().enumerate() {
                // SQLite makes the `-shm` anew at every open: it holds nothing.
                if i >= done && *part == "-shm" {
                    continue;
                }
                let ts = if i < done { 7 } else { 9 };
                let name = format!("{}{part}", aside_name(ts, 0));
                assert_eq!(after.get(&name), Some(&sentinel(part)), "{done}: {name}");
            }
        }
    }

    /// A link is moved as a link; what it points to is not touched.
    #[cfg(unix)]
    #[test]
    fn a_link_is_moved_and_its_target_left_alone() {
        let (dir, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (path, target) = (dir.path().join(FILE_NAME), elsewhere.path().join("mine"));
        std::fs::write(&target, sentinel("mine")).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let aside = dir.path().join(aside_name(5, 0));
        // A dangling link has a name as well.
        std::os::unix::fs::symlink(elsewhere.path().join("nothing"), &aside).unwrap();
        works(&replace_damaged(&path, 5).unwrap());
        assert_eq!(listing(elsewhere.path())["mine"], sentinel("mine"));
        let moved = dir.path().join(aside_name(5, 1));
        assert_eq!(std::fs::read_link(moved).unwrap(), target);
        assert!(std::fs::read_link(&aside).is_ok());
    }

    /// Several servers meet the damaged file at once: one moves it, all use the new one.
    #[test]
    fn one_server_replaces_the_file_and_the_others_use_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, sentinel("main")).unwrap();
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let (path, start) = (&path, &start);
                scope.spawn(move || {
                    assert!(AnalyticsDb::open(path).unwrap_err().is_corrupt());
                    start.wait();
                    let db = replace_damaged(path, 5).unwrap();
                    db.meta_set(&format!("server{i}"), "1").unwrap();
                });
            }
        });
        let found = moved_aside(&dir.path().join("mokuro.db"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(std::fs::read(&found[0].0).unwrap(), sentinel("main"));
        let db = AnalyticsDb::open(&path).unwrap();
        for i in 0..4 {
            assert!(db.meta_get(&format!("server{i}")).unwrap().is_some(), "{i}");
        }
    }

    /// While another server holds the lock nothing is moved.
    #[test]
    fn a_file_another_server_is_replacing_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, sentinel("main")).unwrap();
        let held = lock(&path, Duration::ZERO).unwrap();
        let before = listing(dir.path());
        let why = replace_damaged_within(&path, 5, Duration::ZERO).unwrap_err();
        assert!(why.contains("another server"), "{why}");
        assert_eq!(listing(dir.path()), before);
        drop(held);
        works(&replace_damaged(&path, 5).unwrap());
    }
}
