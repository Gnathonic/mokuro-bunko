//! Files that look like the temporary file of an upload that was cut short (a power cut,
//! a kill), for the owner to see: no listing shows them. A name does not say whose a
//! file is, so nothing is ever removed.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bunko_store::fs;

/// Written this long ago or more: the upload that made it is long over.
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
    if name.starts_with(fs::CASE_RENAME_PREFIX) {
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
        Some(pid) => !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()),
        None => tail.len() == 12 && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
    };
    made && !dest.is_empty()
}

/// Look below `roots`, which are only read. No link is followed. Blocking.
pub fn find(roots: &[PathBuf], now: SystemTime) -> Leftovers {
    let mut out = Leftovers::default();
    let mut todo = roots.to_vec();
    while let Some(dir) = todo.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                out.not_read(&dir, &e);
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    out.not_read(&dir, &e);
                    continue;
                }
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => todo.push(path),
                Ok(t)
                    if t.is_file() && entry.file_name().to_str().is_some_and(is_staged_upload) =>
                {
                    // Not the listing's: on Windows that can be behind the file.
                    match fs::symlink_metadata(&path) {
                        Ok(meta) => {
                            let old = meta.modified().is_ok_and(|t| {
                                now.duration_since(t).is_ok_and(|a| a >= LEFTOVER_AGE)
                            });
                            if old {
                                out.add(path, meta.len());
                            }
                        }
                        Err(e) => out.not_read(&path, &e),
                    }
                }
                Ok(_) => {}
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
            ".V.cbz.upload-copy4711.tmp",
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
            "..upload-0123456789ab.tmp",
            ".upload-0123456789ab.tmp",
            ".bunko-case-0123456789ab-V.upload-0123456789ab.tmp",
            ".series.json.compile-abcd1234.tmp",
        ] {
            assert!(!is_staged_upload(name), "{name}");
        }
    }
}
