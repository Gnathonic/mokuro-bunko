//! What `doctor` says about files that look like an `analytics.sqlite` moved aside
//! ([`super::move_aside`]). A name proves nothing about who made a file, so nothing here,
//! and nothing else in the server, deletes one: the owner does, if they want to.

use bunko_db::analytics::FILE_NAME;
use std::io;
use std::path::{Path, PathBuf};

/// A file with the name of one moved aside, or something that kept it from being looked at.
#[derive(Debug)]
pub struct MovedAside {
    /// The file, or the folder when its entries could not be read.
    pub path: PathBuf,
    /// Its size in bytes.
    pub size: io::Result<u64>,
}

/// Does `name` look like `analytics.sqlite.broken-<time>[-<n>]`, or that file's `-wal` or
/// `-shm`?
fn looks_moved_aside(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix(FILE_NAME)
        .and_then(|r| r.strip_prefix(".broken-"))
    else {
        return false;
    };
    let rest = rest
        .strip_suffix("-wal")
        .or_else(|| rest.strip_suffix("-shm"))
        .unwrap_or(rest);
    let (ts, n) = rest.split_once('-').unwrap_or((rest, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    digits(ts) && digits(n)
}

/// The files beside `database` (`mokuro.db`; [`FILE_NAME`] is its sibling) that look moved
/// aside, by name, and whatever could not be read while looking. A link counts as itself,
/// not as what it points to.
pub fn moved_aside(database: &Path) -> Vec<MovedAside> {
    let Some(dir) = database.parent() else {
        return Vec::new();
    };
    let unread = |e| MovedAside {
        path: dir.to_path_buf(),
        size: Err(e),
    };
    let entries = match bunko_store::fs::read_dir(dir) {
        Ok(entries) => entries,
        // Nothing was ever stored here.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![unread(e)],
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                found.push(unread(e));
                continue;
            }
        };
        if !looks_moved_aside(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        match bunko_store::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            // Gone since the folder was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            meta => found.push(MovedAside {
                size: meta.map(|m| m.len()),
                path,
            }),
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn only_files_with_such_a_name_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let listed = [
            "analytics.sqlite.broken-1700000000",
            "analytics.sqlite.broken-1700000000-1",
            "analytics.sqlite.broken-1700000000-1-wal",
            "analytics.sqlite.broken-1700000000-shm",
        ];
        let others = [
            "analytics.sqlite",
            "analytics.sqlite-wal",
            "analytics.sqlite.broken-",
            "analytics.sqlite.broken--1",
            "analytics.sqlite.broken-1700000000.txt",
            "analytics.sqlite.broken-1700000000-x",
            "analytics.sqlite.broken-1700000000-1-2",
            "mokuro.db.broken-1700000000",
        ];
        for (n, name) in listed.iter().chain(&others).enumerate() {
            std::fs::write(dir.path().join(name), vec![0u8; n + 1]).unwrap();
        }
        std::fs::create_dir(dir.path().join("analytics.sqlite.broken-1700000001")).unwrap();
        let found: Vec<(PathBuf, u64)> = moved_aside(&dir.path().join("mokuro.db"))
            .into_iter()
            .map(|m| (m.path, m.size.unwrap()))
            .collect();
        let want: Vec<(PathBuf, u64)> = (1u64..)
            .zip(listed)
            .map(|(size, name)| (dir.path().join(name), size))
            .collect();
        assert_eq!(found, want);
        assert!(moved_aside(&dir.path().join("none/mokuro.db")).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_read_is_reported() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        // The folder is no folder.
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let found = moved_aside(&file.join("mokuro.db"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, file);
        assert!(found[0].size.is_err());

        // A folder whose names can be listed and nothing more.
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let aside = sub.join("analytics.sqlite.broken-1700000000");
        std::fs::write(&aside, b"x").unwrap();
        let mode = |m| std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(m));
        mode(0o400).unwrap();
        // Root reads it all the same.
        let refused = std::fs::symlink_metadata(&aside).is_err();
        let found = moved_aside(&sub.join("mokuro.db"));
        mode(0o700).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, aside);
        assert_eq!(found[0].size.is_err(), refused);
    }

    /// The names a move gives are ones the listing knows.
    #[test]
    fn a_moved_file_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut moved = Vec::new();
        for _ in 0..3 {
            std::fs::write(&path, b"x").unwrap();
            moved.push(super::super::move_aside(&path).unwrap());
        }
        moved.sort();
        let found = moved_aside(&dir.path().join("mokuro.db"));
        assert_eq!(found.into_iter().map(|m| m.path).collect::<Vec<_>>(), moved);
    }
}
