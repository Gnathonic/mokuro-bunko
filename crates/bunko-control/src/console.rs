//! The console file of an instance nobody watches: the tray and the setup pages start
//! `serve` and `processor serve` with stdout and stderr in a file under `logs/`, and
//! launchd does so for its agent. It is for what the instance's own log cannot hold: a
//! failed start, a panic, a print of a native library.
//!
//! Whoever starts the instance [`open`]s the file and names it in [`CONSOLE_LOG_ENV`].
//! The instance then logs only warnings there (the rest is in its `server.log`).
//!
//! The file is rotated when it is opened for a new run and never while one runs: over
//! [`MAX_BYTES`] it is renamed to `<file>.1`, replacing the one before, and a new file
//! starts. So each of the two is bounded by the limit plus what one run prints. No file
//! is ever cut, emptied or copied: a crash at any moment, two starters at once or an
//! unrelated file under one of the names loses nothing. What cannot be renamed (Windows,
//! while another program holds `<file>.1`) is appended to until a later start can.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// The file an instance's stdout and stderr go to, set by whoever started it.
pub const CONSOLE_LOG_ENV: &str = "MOKURO_CONSOLE_LOG";
/// A file longer than this is renamed to `<file>.1` at the next start.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// [`CONSOLE_LOG_ENV`], when set.
pub fn from_env() -> Option<PathBuf> {
    std::env::var_os(CONSOLE_LOG_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `<path>.1`.
pub fn backup_of(path: &Path) -> PathBuf {
    with_suffix(path, ".1")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The file at `path` for a new child's stdout and stderr (append; its folder is made),
/// [rotated](rotate) first. One that cannot be rotated now is opened all the same.
pub fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = rotate(path, MAX_BYTES, |_| true);
    append(path)
}

/// Open `path` to append to it, making it when there is none.
pub fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Rename the file at `path` to its [`backup_of`] when it is longer than `max`; whether
/// it was. Only a regular file under one name: a link leads to a file that is not ours to
/// move, so that one is left as it is, whatever its length. `is_it`: the file is the one
/// the caller means.
///
/// One caller at a time, across processes: a second would rename the first one's new
/// file over the backup just made. It finds nothing to do instead.
pub fn rotate(path: &Path, max: u64, is_it: impl Fn(&Metadata) -> bool) -> io::Result<bool> {
    let due = || match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file() && only_name(&meta) && meta.len() > max && is_it(&meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    };
    if !due()? {
        return Ok(false);
    }
    // Empty, and left there: removing it could take it from under the next one.
    // Opened to write, since Windows does not lock a file that is open only for append.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(with_suffix(path, ".lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    // Another starter may have been here since.
    if !due()? {
        return Ok(false);
    }
    std::fs::rename(path, backup_of(path))?;
    Ok(true)
}

#[cfg(unix)]
fn only_name(meta: &Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) == 1
}

/// Not asked on Windows. The rename moves one name and touches no content, so a file
/// with a second one keeps it, and its bytes.
#[cfg(not(unix))]
fn only_name(_: &Metadata) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A file over the limit whose last line is `last`.
    fn write_long(path: &Path, last: &str) -> Vec<u8> {
        let mut bytes = vec![b'x'; MAX_BYTES as usize];
        bytes.extend_from_slice(format!("\n{last}\n").as_bytes());
        std::fs::write(path, &bytes).unwrap();
        bytes
    }

    /// Over the limit the whole file becomes the backup, its last line included, and the
    /// new run's file is its own. Below it, the next run goes on in the same file.
    #[test]
    fn a_long_file_becomes_the_backup_when_the_next_run_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/c.log");
        writeln!(open(&path).unwrap(), "first").unwrap();
        writeln!(open(&path).unwrap(), "second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        assert!(!backup_of(&path).exists());
        for last in ["one run's last words", "the next one's"] {
            let long = write_long(&path, last);
            writeln!(open(&path).unwrap(), "new").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
            assert!(std::fs::read(backup_of(&path)).unwrap() == long, "{last}");
        }
    }

    /// Nothing is cut or moved under a run: what it holds open is still its file.
    #[test]
    fn a_running_writer_loses_nothing_to_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        let mut running = open(&path).unwrap();
        running
            .write_all(&vec![b'x'; MAX_BYTES as usize + 1])
            .unwrap();
        writeln!(open(&path).unwrap(), "new").unwrap();
        running.write_all(b"\nstill here\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new\n");
        assert!(
            std::fs::read(backup_of(&path))
                .unwrap()
                .ends_with(b"x\nstill here\n")
        );
    }

    /// Starters that all saw the long file before any of them moved it: it is moved
    /// once, so what it ended with is not replaced by a new, short file.
    #[test]
    fn starters_at_once_move_it_once() {
        const STARTERS: usize = 8;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        for round in 0..20 {
            let last = format!("last of {round}");
            let long = write_long(&path, &last);
            let looked = std::sync::Barrier::new(STARTERS);
            let first_look = std::sync::Mutex::new(std::collections::HashSet::new());
            let moved: usize = std::thread::scope(|s| {
                let starters: Vec<_> = (0..STARTERS)
                    .map(|n| {
                        let (path, looked, first_look) = (&path, &looked, &first_look);
                        s.spawn(move || {
                            let moved = rotate(path, MAX_BYTES, |_| {
                                if first_look.lock().unwrap().insert(n) {
                                    looked.wait();
                                }
                                true
                            });
                            writeln!(append(path).unwrap(), "starter {n}").unwrap();
                            usize::from(moved.unwrap())
                        })
                    })
                    .collect();
                starters.into_iter().map(|t| t.join().unwrap()).sum()
            });
            assert_eq!(moved, 1);
            let kept = std::fs::read(backup_of(&path)).unwrap();
            assert!(kept.starts_with(&long), "{round}");
            // One that opened it just before the move wrote behind the last line.
            let all = [&kept[long.len()..], &std::fs::read(&path).unwrap()].concat();
            let all = String::from_utf8(all).unwrap();
            assert_eq!(all.lines().count(), STARTERS, "{all}");
            std::fs::remove_file(&path).unwrap();
        }
    }

    /// An unrelated file under either name, by a link of either kind, keeps every byte.
    #[cfg(unix)]
    #[test]
    fn files_linked_in_under_these_names_keep_their_bytes() {
        type Link = fn(&Path, &Path) -> io::Result<()>;
        let links: [Link; 2] = [
            |to, at| std::os::unix::fs::symlink(to, at),
            |to, at| std::fs::hard_link(to, at),
        ];
        for link in links {
            let dir = tempfile::tempdir().unwrap();
            let sentinel = dir.path().join("sentinel");
            let bytes = write_long(&sentinel, "mine");
            let untouched = || std::fs::read(&sentinel).unwrap() == bytes;

            // As the file itself: not moved, not cut.
            let live = dir.path().join("live.log");
            link(&sentinel, &live).unwrap();
            drop(open(&live).unwrap());
            assert!(untouched());
            assert!(std::fs::read(&live).unwrap() == bytes);
            assert!(!backup_of(&live).exists());

            // As the backup: its name goes to the new backup, the file stays.
            let path = dir.path().join("c.log");
            link(&sentinel, &backup_of(&path)).unwrap();
            let long = write_long(&path, "ours");
            drop(open(&path).unwrap());
            assert!(untouched());
            assert!(std::fs::read(backup_of(&path)).unwrap() == long);

            // Put there while a run writes to the file it opened: both stay whole.
            let mut running = open(&path).unwrap();
            running.write_all(b"before\n").unwrap();
            std::fs::rename(&path, dir.path().join("moved.log")).unwrap();
            link(&sentinel, &path).unwrap();
            running.write_all(b"after\n").unwrap();
            drop(open(&path).unwrap());
            assert!(untouched());
            assert_eq!(
                std::fs::read(dir.path().join("moved.log")).unwrap(),
                b"before\nafter\n"
            );
        }
    }

    /// The backup cannot be replaced (a folder here; on Windows a file another program
    /// holds): the new run goes on in the long file, and nothing is dropped.
    #[test]
    fn a_file_that_cannot_be_moved_is_appended_to() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        std::fs::create_dir(backup_of(&path)).unwrap();
        std::fs::write(backup_of(&path).join("x"), b"x").unwrap();
        let long = write_long(&path, "last");
        writeln!(open(&path).unwrap(), "new").unwrap();
        assert!(std::fs::read(&path).unwrap() == [long, b"new\n".to_vec()].concat());
        std::fs::remove_dir_all(backup_of(&path)).unwrap();
        writeln!(open(&path).unwrap(), "newer").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"newer\n");
    }

    /// A program that does not let go of the backup: nothing is lost meanwhile, and the
    /// first start after it closed the file moves the long one.
    #[cfg(windows)]
    #[test]
    fn a_backup_held_open_puts_the_rotation_off() {
        use std::os::windows::fs::OpenOptionsExt;
        const READ_AND_WRITE_BUT_NOT_DELETE: u32 = 3;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        std::fs::write(backup_of(&path), b"held").unwrap();
        for share in [0, READ_AND_WRITE_BUT_NOT_DELETE] {
            let holder = OpenOptions::new()
                .read(true)
                .share_mode(share)
                .open(backup_of(&path))
                .unwrap();
            let long = write_long(&path, "last");
            writeln!(open(&path).unwrap(), "meanwhile").unwrap();
            let all = [long, b"meanwhile\n".to_vec()].concat();
            assert!(std::fs::read(&path).unwrap() == all);
            drop(holder);
            writeln!(open(&path).unwrap(), "after").unwrap();
            assert!(std::fs::read(backup_of(&path)).unwrap() == all);
            assert_eq!(std::fs::read(&path).unwrap(), b"after\n");
        }
    }
}
