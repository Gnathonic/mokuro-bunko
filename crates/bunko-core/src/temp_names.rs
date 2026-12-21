//! The names this program gives to files and folders it means to delete again, and the
//! one way to delete those a stopped run left.
//!
//! One row per name ([`TempName`]): what makes it, whether it is a file or a folder, and
//! how old a leftover must be before [`TempName::sweep`] takes it. The code that makes
//! such an item gets its name from the row ([`TempName::name`]), so a name in use and the
//! name swept are the same.
//!
//! What a sweep may do:
//!
//! * it takes only a name that matches a row exactly, of the row's kind (a symbolic link
//!   is neither a file nor a folder: it stays);
//! * it goes by age, never by whether a process of some number lives: numbers repeat, in
//!   a container at every start;
//! * the caller decides what a name still in use is (`keep`).
//!
//! Two crates that are also compiled into the OCR backend packs, and so do not use this
//! one, keep their single pattern themselves: `bunko-ocr` (`models.rs`, the
//! `.<name>.part-<n>` unpack folders of the model store; `runtime/library.rs`, the ONNX
//! Runtime copy on Windows) and `bunko-torch` (`unpack.rs`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DAY: Duration = Duration::from_secs(24 * 3600);

/// What carries a [`TempName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
}

/// One temporary name: `<prefix><something><suffix>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TempName {
    /// What it is, for a log line.
    pub what: &'static str,
    /// The folder it is made in, for the reader of this table.
    pub folder: &'static str,
    pub prefix: &'static str,
    pub suffix: &'static str,
    pub kind: Kind,
    /// A sweep leaves an item changed more recently than this.
    pub min_age: Duration,
}

/// The unpacked backend pack an install or an update has ready (`.staging-<variant>`).
/// With [`BACKEND_DOWNLOAD`] what an interrupted install goes on from, so no start of a
/// machine that reads OCR sweeps it (`mokuro_bunko::pack_removal`).
pub const BACKEND_STAGING: TempName = TempName {
    what: "an unfinished OCR backend install",
    folder: "<storage>/backends",
    prefix: ".staging-",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// The archives of a backend pack while it is downloaded (one fixed name).
pub const BACKEND_DOWNLOAD: TempName = TempName {
    what: "the download of an unfinished OCR backend install",
    folder: "<storage>/backends",
    prefix: ".download",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// The pack an update replaced, kept until the new one has loaded (`.prev-<pack>`).
pub const BACKEND_PREVIOUS: TempName = TempName {
    what: "the OCR backend pack an update replaced",
    folder: "<storage>/backends",
    prefix: ".prev-",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// The pack an install replaces, for as long as the swap takes (`.old-<pack>`).
pub const BACKEND_OLD: TempName = TempName {
    what: "the OCR backend pack an install replaced",
    folder: "<storage>/backends",
    prefix: ".old-",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// The pack a rolled-back update brought (`.failed-<pack>`).
pub const BACKEND_FAILED: TempName = TempName {
    what: "the OCR backend pack of an update that was rolled back",
    folder: "<storage>/backends",
    prefix: ".failed-",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// A pack on its way out (`.removing-<pack>-<n>`).
pub const BACKEND_REMOVING: TempName = TempName {
    what: "the rest of a removed OCR backend pack",
    folder: "<storage>/backends",
    prefix: ".removing-",
    suffix: "",
    kind: Kind::Folder,
    min_age: Duration::ZERO,
};
/// A release's archive while the updater downloads it. A server and a processor may run
/// from one folder, each with an update of its own under way: only old ones go.
pub const UPDATE_ARCHIVE: TempName = TempName {
    what: "the download of an unfinished update",
    folder: "the program's folder",
    prefix: ".mokuro-bunko-update-",
    suffix: ".part",
    kind: Kind::File,
    min_age: DAY,
};
/// The unpacked release the updater has ready.
pub const UPDATE_STAGING: TempName = TempName {
    what: "an unfinished update",
    folder: "the program's folder",
    prefix: ".mokuro-bunko-update-",
    suffix: ".d",
    kind: Kind::Folder,
    min_age: DAY,
};

/// Every row.
pub const ALL: &[TempName] = &[
    BACKEND_STAGING,
    BACKEND_DOWNLOAD,
    BACKEND_PREVIOUS,
    BACKEND_OLD,
    BACKEND_FAILED,
    BACKEND_REMOVING,
    UPDATE_ARCHIVE,
    UPDATE_STAGING,
];

/// An item [`TempName::sweep`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    /// The part of the name between prefix and suffix (a variant, a pack, a version).
    pub of: String,
}

impl TempName {
    /// The name for `of` (a variant, a pack, a version; empty for a fixed name).
    pub fn name(&self, of: &str) -> String {
        format!("{}{of}{}", self.prefix, self.suffix)
    }

    /// The part between prefix and suffix, when `name` is one of these.
    pub fn of<'a>(&self, name: &'a str) -> Option<&'a str> {
        let of = name.strip_prefix(self.prefix)?.strip_suffix(self.suffix)?;
        // A fixed name has nothing between; every other has something.
        let fixed = *self == BACKEND_DOWNLOAD;
        (of.is_empty() == fixed).then_some(of)
    }

    /// The leftovers in `dir` at `now`: this row's name and kind, and old enough.
    pub fn leftovers(&self, dir: &Path, now: SystemTime) -> Vec<Leftover> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(of) = self.of(&name) else { continue };
            // Not followed: a link is neither.
            let Ok(meta) = e.metadata() else { continue };
            let kind = match self.kind {
                Kind::File => meta.is_file(),
                Kind::Folder => meta.is_dir(),
            };
            if kind && older_than(&meta, self.min_age, now) {
                out.push(Leftover {
                    path: e.path(),
                    of: of.to_string(),
                });
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    /// Delete the [`TempName::leftovers`] in `dir` that `keep` does not name. Returns
    /// what is gone; one that could not be deleted is logged and stays for the next time.
    pub fn sweep(&self, dir: &Path, now: SystemTime, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
        let mut gone = Vec::new();
        for l in self.leftovers(dir, now) {
            if keep(&l.of) {
                continue;
            }
            let r = match self.kind {
                Kind::File => std::fs::remove_file(&l.path),
                Kind::Folder => std::fs::remove_dir_all(&l.path),
            };
            match r {
                Ok(()) => {
                    tracing::info!("Deleted {} ({})", l.path.display(), self.what);
                    gone.push(l.path);
                }
                Err(e) => tracing::warn!("could not delete {} yet: {e}", l.path.display()),
            }
        }
        gone
    }
}

/// Whether what `meta` describes was last changed `age` or longer before `now`. An
/// unknown time, or one in the future, is not old.
pub fn older_than(meta: &std::fs::Metadata, age: Duration, now: SystemTime) -> bool {
    age.is_zero()
        || meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|d| d >= age)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_made_from_a_row_is_found_by_it_and_by_no_other() {
        for r in ALL {
            let of = if *r == BACKEND_DOWNLOAD {
                ""
            } else {
                "torch-cpu-2.13.0"
            };
            let name = r.name(of);
            for other in ALL {
                let found = other.of(&name);
                assert_eq!(found, (other == r).then_some(of), "{name} by {other:?}");
            }
        }
    }

    #[test]
    fn a_sweep_takes_exact_names_of_its_kind_and_age_only() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let folder = |n: &str| std::fs::create_dir_all(dir.join(n).join("in")).unwrap();
        let file = |n: &str| std::fs::write(dir.join(n), b"x").unwrap();
        folder(".mokuro-bunko-update-0.0.1.d");
        file(".mokuro-bunko-update-0.0.1.part");
        folder(".mokuro-bunko-update-0.0.2.d");
        // Not these names, or not this kind.
        folder(".mokuro-bunko-update-0.0.1.d.mine");
        file(".mokuro-bunko-update-0.0.3.d");
        folder(".mokuro-bunko-update-.d");
        folder("mokuro-bunko-update-0.0.1.d");
        file(".mokuro-bunko-previous");
        let names = || {
            let mut v: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        let before = names();
        let now = SystemTime::now();
        for r in ALL {
            assert!(r.sweep(dir, now, |_| false).is_empty(), "too new: {r:?}");
        }
        assert_eq!(names(), before);
        let later = now + DAY * 2;
        assert_eq!(
            UPDATE_STAGING.sweep(dir, later, |v| v == "0.0.2"),
            [dir.join(".mokuro-bunko-update-0.0.1.d")]
        );
        assert_eq!(
            UPDATE_ARCHIVE.sweep(dir, later, |_| false),
            [dir.join(".mokuro-bunko-update-0.0.1.part")]
        );
        assert_eq!(names().len(), before.len() - 2);
    }

    /// A folder behind a link is somebody's choice of another disk: neither it nor the
    /// link is touched.
    #[cfg(unix)]
    #[test]
    fn a_link_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("in")).unwrap();
        let dir = tmp.path().join("backends");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&real, dir.join(".download")).unwrap();
        assert!(
            BACKEND_DOWNLOAD
                .sweep(&dir, SystemTime::now(), |_| false)
                .is_empty()
        );
        assert!(dir.join(".download/in").is_dir());
    }
}
