//! Looking into folders without following a link and without changing anything, for the
//! listings of what the owner may delete ([`crate::model_report`], [`crate::leftovers`]).

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What carries a name. A link is only ever a link, whatever it points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    /// A link, or something else that is neither.
    Other,
}

pub fn kind(path: &Path) -> io::Result<Kind> {
    Ok(of(std::fs::symlink_metadata(path)?.file_type()))
}

fn of(t: std::fs::FileType) -> Kind {
    if t.is_dir() {
        Kind::Folder
    } else if t.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

/// Something that could not be read, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub path: PathBuf,
    pub why: String,
}

impl Unread {
    pub fn new(path: &Path, why: &impl ToString) -> Unread {
        Unread {
            path: path.to_path_buf(),
            why: why.to_string(),
        }
    }
}

impl std::fmt::Display for Unread {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.why)
    }
}

/// What is in `dir`, sorted. A folder that is not there is empty; what does not read goes
/// to `unread`.
pub fn entries(dir: &Path, unread: &mut Vec<Unread>) -> Vec<(PathBuf, String, Kind)> {
    let mut out = Vec::new();
    let list = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return out,
        Err(e) => {
            unread.push(Unread::new(dir, &e));
            return out;
        }
        Ok(list) => list,
    };
    for e in list {
        match e.and_then(|e| Ok((e.path(), e.file_name(), of(e.file_type()?)))) {
            Ok((path, name, kind)) => out.push((path, name.to_string_lossy().into_owned(), kind)),
            Err(e) => unread.push(Unread::new(dir, &e)),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The bytes of the files at and under a path, and when the newest of it was written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Measure {
    pub size: u64,
    pub newest: Option<SystemTime>,
}

pub fn measure(path: &Path, unread: &mut Vec<Unread>) -> Measure {
    let mut out = Measure::default();
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if !m.is_dir() {
                out.size = m.len();
            }
            out.newest = m.modified().ok();
            if m.is_dir() {
                for (p, _, _) in entries(path, unread) {
                    let inner = measure(&p, unread);
                    out.size += inner.size;
                    out.newest = out.newest.max(inner.newest);
                }
            }
        }
        Err(e) => unread.push(Unread::new(path, &e)),
    }
    out
}

/// Bytes in binary units, as `du -h` and the admin panel show them ("334.2 MB").
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Everything under `root`: path, kind, bytes or link target, and time. For "nothing
    /// was changed".
    pub fn picture(root: &Path) -> Vec<(PathBuf, String, SystemTime)> {
        let mut out = Vec::new();
        let mut unread = Vec::new();
        for (p, _, k) in entries(root, &mut unread) {
            let what = match k {
                Kind::File => std::fs::read(&p)
                    .map_or_else(|e| e.to_string(), |b| String::from_utf8_lossy(&b).into()),
                Kind::Folder => "a folder".into(),
                Kind::Other => format!("{:?}", std::fs::read_link(&p)),
            };
            let time = std::fs::symlink_metadata(&p).unwrap().modified().unwrap();
            out.push((p.clone(), what, time));
            if k == Kind::Folder {
                out.extend(picture(&p));
            }
        }
        out
    }

    /// A link to the folder `to` (Windows: a junction, which needs no privilege).
    pub fn link(to: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(to, at).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .args([at, to])
                .output()
                .unwrap()
                .status
                .success()
        );
    }

    /// A folder is measured without what its links lead to, and by its newest file.
    #[test]
    fn a_link_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(a.join("in")).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("in").join("x"), "12345").unwrap();
        std::fs::write(b.join("big"), vec![0; 1 << 20]).unwrap();
        link(&b, &a.join("link"));
        assert_eq!(kind(&a.join("link")).unwrap(), Kind::Other);
        let mut unread = Vec::new();
        let m = measure(&a, &mut unread);
        assert!((5..1 << 20).contains(&m.size), "{m:?}");
        assert_eq!(unread, []);
    }
}
