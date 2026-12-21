//! The console file of an instance nobody watches: the tray and the setup pages start
//! `serve` and `processor serve` with stdout and stderr in a file under `logs/`, and
//! launchd does so for its agent. It is for what the instance's own log cannot hold: a
//! failed start, a panic, a print of a native library.
//!
//! Whoever starts the instance [`open`]s the file and names it in [`CONSOLE_LOG_ENV`].
//! The instance then logs only warnings there (the rest is in its `server.log`) and
//! [`shorten`]s it while it runs: nobody else may, since a starter can be gone long
//! before the instance is, and two at once could lose lines.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The file an instance's stdout and stderr go to, set by whoever started it.
pub const CONSOLE_LOG_ENV: &str = "MOKURO_CONSOLE_LOG";
/// Over this, the file's end moves to `<file>.1` and the file starts empty again.
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// What stays when `<file>.1` cannot be written.
const KEPT_WITHOUT_BACKUP: u64 = 64 * 1024;

/// [`CONSOLE_LOG_ENV`], when set.
pub fn from_env() -> Option<PathBuf> {
    std::env::var_os(CONSOLE_LOG_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `<path>.1`.
pub fn backup_of(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// The file at `path` for a child's stdout and stderr (append; its folder is made),
/// shortened first. One that cannot be shortened now is opened all the same.
pub fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = shorten(path, MAX_BYTES);
    // Earlier releases moved a whole run here, of any length.
    let _ = keep_end(&backup_of(path), MAX_BYTES);
    OpenOptions::new().create(true).append(true).open(path)
}

/// Move the last `max` bytes of the file at `path` to its [`backup_of`] and empty it, if
/// it is longer than `max`; whether it was. Safe while a process has it as its stdout: a
/// rename would take that process's handle along, but every handle here appends, so its
/// next write lands at the new end.
///
/// Its lines are in the backup before they leave the file, so a crash at any moment
/// leaves them in one of the two. While the backup cannot be written (a full disk;
/// Windows, where another program can lock it) the file is left alone up to twice `max`,
/// then only its own end is kept.
pub fn shorten(path: &Path, max: u64) -> io::Result<bool> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        opened => opened?,
    };
    let len = file.metadata()?.len();
    if len <= max {
        return Ok(false);
    }
    match save_from(&mut file, len - max, &backup_of(path)) {
        Ok(()) => file.set_len(0)?,
        Err(e) if len <= max.saturating_mul(2) => return Err(e),
        Err(_) => {
            let mut end = Vec::new();
            file.seek(SeekFrom::Start(len - KEPT_WITHOUT_BACKUP.min(len)))?;
            file.read_to_end(&mut end)?;
            file.set_len(0)?;
            OpenOptions::new()
                .append(true)
                .open(path)?
                .write_all(&end)?;
        }
    }
    Ok(true)
}

/// Copy `file` from `start` on to `backup`, what is written meanwhile included.
fn save_from(file: &mut File, start: u64, backup: &Path) -> io::Result<()> {
    let mut out = File::create(backup)?;
    file.seek(SeekFrom::Start(start))?;
    // The process may be writing: go on until a read finds nothing new (a few times at
    // most, so a flood cannot hold this up).
    for _ in 0..8 {
        if io::copy(file, &mut out)? == 0 {
            break;
        }
    }
    Ok(())
}

/// Cut a file no process writes any more down to its last `max` bytes.
fn keep_end(path: &Path, max: u64) -> io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    if len > max {
        let mut end = Vec::new();
        file.seek(SeekFrom::Start(len - max))?;
        file.read_to_end(&mut end)?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&end)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn len(path: &Path) -> u64 {
        std::fs::metadata(path).map_or(0, |m| m.len())
    }

    /// A handle that appends (a child's stdout) goes on at the new end, and nothing it
    /// wrote is in neither file.
    #[test]
    fn a_file_in_use_is_shortened_under_its_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/c.log");
        let mut out = open(&path).unwrap();
        let mut n = 0;
        for _ in 0..5 {
            while len(&path) <= 1000 {
                writeln!(out, "line {n}").unwrap();
                n += 1;
            }
            assert!(shorten(&path, 1000).unwrap());
            assert_eq!(len(&path), 0);
            assert!(len(&backup_of(&path)) <= 1000);
            let kept = std::fs::read_to_string(backup_of(&path)).unwrap();
            assert!(kept.ends_with(&format!("line {}\n", n - 1)), "{kept}");
            writeln!(out, "line {n}").unwrap();
            n += 1;
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("line {}\n", n - 1)
            );
        }
        assert!(!shorten(&path, 1000).unwrap());
    }

    /// The backup cannot be written: nothing is dropped until the file is twice as long,
    /// and then its last lines stay in it.
    #[test]
    fn without_a_backup_the_end_stays_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        std::fs::create_dir(backup_of(&path)).unwrap();
        let mut out = open(&path).unwrap();
        out.write_all(&vec![b'x'; 150_000]).unwrap();
        out.write_all(b"\nlast\n").unwrap();
        assert!(shorten(&path, 100_000).is_err());
        assert_eq!(len(&path), 150_006);
        out.write_all(&vec![b'y'; 60_000]).unwrap();
        out.write_all(b"\nlast\n").unwrap();
        assert!(shorten(&path, 100_000).unwrap());
        assert_eq!(len(&path), KEPT_WITHOUT_BACKUP);
        out.write_all(b"after\n").unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .ends_with("\nlast\nafter\n")
        );
    }

    /// What an earlier release let grow is cut at the next start, the backup too.
    #[test]
    fn opening_cuts_what_an_earlier_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.log");
        for p in [path.clone(), backup_of(&path)] {
            std::fs::File::create(&p)
                .unwrap()
                .set_len(3 * MAX_BYTES)
                .unwrap();
        }
        drop(open(&path).unwrap());
        assert_eq!((len(&path), len(&backup_of(&path))), (0, MAX_BYTES));
        // An old backup alone is cut too.
        std::fs::File::create(backup_of(&path))
            .unwrap()
            .set_len(3 * MAX_BYTES)
            .unwrap();
        drop(open(&path).unwrap());
        assert_eq!(len(&backup_of(&path)), MAX_BYTES);
    }
}
