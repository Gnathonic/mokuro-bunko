//! Files that look like the temporary file of an upload that was cut short (a power cut,
//! a kill), for the owner to see: no listing shows them. A name does not say whose a
//! file is, so nothing is ever removed.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bunko_store::fs::CASE_RENAME_PREFIX;
use bunko_store::nofollow::{Folder, Kind};

/// Written longer ago than this: the upload that made it is long over.
pub const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 3600);
/// How many a [`Leftovers`] names; the rest are counted.
pub const SHOWN: usize = 20;

/// What [`find`] saw. Each list holds the first [`SHOWN`] paths.
#[derive(Debug, Default)]
pub struct Leftovers {
    pub files: BTreeSet<(PathBuf, u64)>,
    pub count: usize,
    pub bytes: u64,
    /// What could not be read, and why.
    pub unread: BTreeSet<(PathBuf, String)>,
    pub unread_count: usize,
}

/// Whether `name` is exactly a staging name: `.<name>.upload-<12 hex>.tmp` (a PUT, a
/// cover), `.<name>.upload-copy<pid>.tmp` (a COPY). [`crate::paths::is_staging_name`] is
/// looser. The user's own file in the middle of a case-only rename is none, whatever
/// follows its prefix.
fn is_staged_upload(name: &str) -> bool {
    if name.starts_with(CASE_RENAME_PREFIX) {
        return false;
    }
    let Some((dest, tail)) = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(".tmp"))
        .and_then(|n| n.rsplit_once(".upload-"))
    else {
        return false;
    };
    let made = match tail.strip_prefix("copy") {
        // As the number is written: no zero, no padding, none that is too large.
        Some(pid) => pid
            .parse::<u32>()
            .is_ok_and(|n| n > 0 && n.to_string() == pid),
        None => tail.len() == 12 && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
    };
    made && !dest.is_empty()
}

/// Look below `roots`, folders of this disk, which are only read. No link is followed;
/// a root that is one is among what could not be read. Blocking.
pub fn find(roots: &[PathBuf], now: SystemTime) -> Leftovers {
    walk(roots, now, |_| {})
}

/// `opening` is told of each folder before it is opened.
fn walk(roots: &[PathBuf], now: SystemTime, mut opening: impl FnMut(&Path)) -> Leftovers {
    let mut out = Leftovers::default();
    for root in roots {
        opening(root);
        // The folders down to where the walk is, each with those in it still to look at.
        let mut open: Vec<(PathBuf, Folder, Vec<OsString>)> = Vec::new();
        match Folder::open(root) {
            Ok(folder) => {
                let inside = out.look(root, &folder, now);
                open.push((root.clone(), folder, inside));
            }
            Err(e) => out.not_read(root, &e),
        }
        while let Some((dir, folder, inside)) = open.last_mut() {
            let Some(name) = inside.pop() else {
                open.pop();
                continue;
            };
            let path = dir.join(&name);
            opening(&path);
            match folder.folder(&name) {
                Ok(folder) => {
                    let inside = out.look(&path, &folder, now);
                    open.push((path, folder, inside));
                }
                Err(e) => out.not_read(&path, &e),
            }
        }
    }
    out
}

/// Keep the first [`SHOWN`].
fn keep<T: Ord>(set: &mut BTreeSet<T>, item: T) {
    set.insert(item);
    if set.len() > SHOWN {
        set.pop_last();
    }
}

impl Leftovers {
    /// Take up the leftovers in `folder`, which is at `dir`, and return the folders in it.
    fn look(&mut self, dir: &Path, folder: &Folder, now: SystemTime) -> Vec<OsString> {
        let mut inside = Vec::new();
        let entries = folder.entries().unwrap_or_else(|e| vec![Err(e)]);
        for entry in entries {
            match entry {
                Ok((name, Kind::Folder)) => inside.push(name),
                Ok((name, Kind::File)) if name.to_str().is_some_and(is_staged_upload) => {
                    let path = dir.join(&name);
                    match folder.file(&name) {
                        Ok(Some((size, modified))) => {
                            let age = now.duration_since(modified);
                            if age.is_ok_and(|age| age > LEFTOVER_AGE) {
                                self.add(path, size);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => self.not_read(&path, &e),
                    }
                }
                Ok(_) => {}
                Err(e) => self.not_read(dir, &e),
            }
        }
        inside
    }

    fn add(&mut self, path: PathBuf, size: u64) {
        self.count += 1;
        self.bytes += size;
        keep(&mut self.files, (path, size));
    }

    fn not_read(&mut self, path: &Path, e: &io::Error) {
        // Gone since it was listed, or a folder not made yet.
        if e.kind() != io::ErrorKind::NotFound {
            self.unread_count += 1;
            keep(&mut self.unread, (path.to_path_buf(), e.to_string()));
        }
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0 && self.unread_count == 0
    }

    /// `2 file(s) (3.0 MB)`
    pub fn total(&self) -> String {
        format!("{} file(s) ({})", self.count, mb(self.bytes))
    }

    /// The files by path and size, then what could not be read.
    pub fn listed(&self) -> String {
        let more = |count: usize, shown: usize| {
            (count > shown).then(|| format!("and {} more", count - shown))
        };
        let mut out: Vec<String> = Vec::new();
        if self.count > 0 {
            let files = self.files.iter();
            let files = files.map(|(p, size)| format!("{} ({})", p.display(), mb(*size)));
            let files: Vec<_> = files.chain(more(self.count, self.files.len())).collect();
            out.push(format!("{}.", files.join(", ")));
        }
        if self.unread_count > 0 {
            let unread = self.unread.iter();
            let unread = unread.map(|(p, e)| format!("{} ({e})", p.display()));
            let unread = unread.chain(more(self.unread_count, self.unread.len()));
            let unread: Vec<_> = unread.collect();
            out.push(format!("Could not be read: {}.", unread.join(", ")));
        }
        out.join(" ")
    }
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_staging_name_is_one() {
        for name in [
            ".V.cbz.upload-0123456789ab.tmp",
            ".V.upload-1.cbz.upload-0123456789ab.tmp",
            ".V.cbz.upload-copy1.tmp",
            ".V.cbz.upload-copy4294967295.tmp",
        ] {
            assert!(is_staged_upload(name), "{name}");
        }
        for name in [
            "V.cbz.upload-0123456789ab.tmp",
            ".V.cbz.upload-0123456789ab.tmp.cbz",
            ".V.cbz.upload-0123456789AB.tmp",
            ".V.cbz.upload-0123456789a.tmp",
            ".V.cbz.upload-notes.tmp",
            ".V.cbz.upload-copy.tmp",
            ".V.cbz.upload-copy4x.tmp",
            ".V.cbz.upload-copy0.tmp",
            ".V.cbz.upload-copy042.tmp",
            ".V.cbz.upload-copy+42.tmp",
            ".V.cbz.upload-copy4294967296.tmp",
            "..upload-0123456789ab.tmp",
            ".upload-0123456789ab.tmp",
            ".bunko-case-0123456789ab-V.upload-0123456789ab.tmp",
            ".series.json.compile-abcd1234.tmp",
        ] {
            assert!(!is_staged_upload(name), "{name}");
        }
    }

    const LEFT: &str = ".v.cbz.upload-0123456789ab.tmp";

    /// A link to a folder; on Windows a junction, which any account may make.
    #[allow(clippy::disallowed_methods)]
    fn link(target: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, at).unwrap();
        #[cfg(windows)]
        {
            let mut made = std::process::Command::new("cmd");
            made.args(["/c", "mklink", "/J"]).arg(at).arg(target);
            assert!(made.output().unwrap().status.success());
        }
    }

    /// A linked root, a link inside, and a folder that is replaced by one after it was
    /// listed: none leads the report outside.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn no_link_leads_the_report_outside() {
        let dir = tempfile::tempdir().unwrap();
        // The host's own separators: `mklink` takes no other.
        let at = |rel: &str| dir.path().join(rel.split('/').collect::<PathBuf>());
        for folder in ["outside", "library/A", "library/B"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        std::fs::write(at("outside").join(LEFT), b"theirs").unwrap();
        std::fs::write(at("library/A").join(LEFT), b"left").unwrap();
        link(&at("outside"), &at("linked"));
        link(&at("outside"), &at("library/link"));
        let later = SystemTime::now() + 2 * LEFTOVER_AGE;

        let linked = find(&[at("linked"), at("linked").join("")], later);
        assert_eq!((linked.count, linked.unread_count), (0, 2), "{linked:?}");
        assert!(linked.listed().contains("it is a link"), "{linked:?}");

        let queued = at("library").join("B");
        let mut replaced = false;
        let left = walk(&[at("library")], later, |path| {
            if path == queued {
                std::fs::remove_dir(path).unwrap();
                link(&at("outside"), path);
                replaced = true;
            }
        });
        assert!(replaced);
        let found: Vec<_> = left.files.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(found, [at("library").join("A").join(LEFT)]);
        assert_eq!((left.count, left.bytes), (1, 4));
        // The one replaced is named as such.
        assert_eq!(left.unread_count, 1, "{left:?}");
        assert!(left.listed().contains("it is a link"), "{left:?}");
        assert_eq!(std::fs::read(at("outside").join(LEFT)).unwrap(), b"theirs");
    }

    /// Once open, a folder stays the one it was: what takes its name later is not read
    /// through it.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_folder_replaced_while_it_is_open_shows_nothing_of_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let (here, outside) = (dir.path().join("here"), dir.path().join("outside"));
        for folder in [&here, &outside] {
            std::fs::create_dir(folder).unwrap();
        }
        std::fs::write(outside.join(LEFT), b"theirs").unwrap();
        std::fs::create_dir(here.join("folder.tmp")).unwrap();
        let open = Folder::open(&here).unwrap();
        assert_eq!(open.file("folder.tmp".as_ref()).unwrap(), None);
        std::fs::rename(&here, dir.path().join("moved")).unwrap();
        link(&outside, &here);
        let gone = open.file(LEFT.as_ref()).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_file_is_listed_once_it_is_older_than_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LEFT);
        std::fs::write(&path, b"left").unwrap();
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        let count = |now| find(&[dir.path().to_path_buf()], now).count;
        assert_eq!(count(written + LEFTOVER_AGE), 0);
        let next = Duration::from_micros(1);
        assert_eq!(count(written + LEFTOVER_AGE + next), 1);
    }
}
