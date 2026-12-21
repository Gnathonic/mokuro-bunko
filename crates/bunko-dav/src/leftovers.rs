//! The temporary files Bunko writes inside a library and under `users/`, in one table,
//! and the start-up sweep of those a hard stop left behind (a power cut, a kill): their
//! writers remove them on every other way out, and no listing shows an upload's.
//!
//! Every writer takes its name from here, so a name with no row cannot be made. The
//! sweep deletes only what a row recognises exactly, in the folders where that writer
//! works ([`in_library_folder`], [`in_users`]), once it is a day old, under the write
//! lock of the file it was to become. [`crate::paths::is_staging_name`] is looser (it
//! hides names) and must never decide a delete: it also covers `.bunko-case-*`, the
//! user's own file in the middle of a case-only rename.
//!
//! Another Bunko may share the folder, and the locks are one process's: the age is what
//! keeps its files in progress. One deleted under it all the same fails that one write,
//! whose source is still there.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bunko_core::fold_groups::FoldGroups;
use bunko_core::reader_tree::{self, HistoryShape, PerUser};
use bunko_store::fs;

use crate::write_locks::PathWriteLocks;

/// A temporary file untouched for this long has no writer: the longest write of one is
/// an upload, which ends after two minutes of silence.
pub const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 3600);

/// What a temporary file was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Temp {
    /// A PUT's body, `.<name>.upload-<12 hex>.tmp`.
    Upload,
    /// A COPY, `.<name>.upload-copy<pid>.tmp`.
    Copy,
    /// An OCR result copied in from another disk, `.<stem>.mokuro.part`.
    OcrResult,
    /// An OCR file given its volume's name, `.<stem>.mokuro.orphan.tmp`.
    OcrRename,
    /// An OCR file replaced by newer output, `.<stem>.mokuro.upgrade.tmp`.
    OcrUpgrade,
    /// A compiled `series.json` or `catalog.json`, `.<name>.compile-<8 chars>.tmp`
    /// (written by `bunko-library`).
    Compiled,
    /// A cover, `.mokuro-bunko-cover-<16 hex>.tmp`: of a fixed length, so a volume whose name
    /// is as long as the disk takes gets its cover too.
    Cover,
}

pub fn upload_name(name: &str, random: [u8; 6]) -> String {
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!(".{name}.upload-{hex}.tmp")
}

pub fn copy_name(name: &str) -> String {
    format!(".{name}.upload-copy{}.tmp", std::process::id())
}

pub fn ocr_result_name(name: &str) -> String {
    format!(".{name}.part")
}

pub fn ocr_rename_name(name: &str) -> String {
    format!(".{name}.orphan.tmp")
}

pub fn ocr_upgrade_name(name: &str) -> String {
    format!(".{name}.upgrade.tmp")
}

/// A cover's: new for each, so that none is ever written over a file already there.
pub fn cover_name(random: [u8; 8]) -> String {
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!("{COVER_PREFIX}{hex}.tmp")
}

const COVER_PREFIX: &str = ".mokuro-bunko-cover-";

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The table: what `name` is, when it is exactly a name Bunko's writers make, and the
/// name of the file it was to become (none for a cover, whose name does not tell).
pub fn recognise(name: &str) -> Option<(Temp, Option<&str>)> {
    let is_ocr = |n: &str| {
        ["", ".gz"]
            .iter()
            .any(|gz| n.strip_suffix(gz).is_some_and(|n| n.ends_with(".mokuro")))
    };
    // The user's own file, whatever its name says behind the prefix.
    if name.starts_with(fs::CASE_RENAME_PREFIX) {
        return None;
    }
    let rest = name.strip_prefix('.')?;
    if let Some(hex) = name.strip_prefix(COVER_PREFIX) {
        return is_hex(hex.strip_suffix(".tmp")?, 16).then_some((Temp::Cover, None));
    }
    let (kind, dest) = if let Some(dest) = rest.strip_suffix(".part") {
        (Temp::OcrResult, dest)
    } else {
        let rest = rest.strip_suffix(".tmp")?;
        if let Some(dest) = rest.strip_suffix(".orphan") {
            (Temp::OcrRename, dest)
        } else if let Some(dest) = rest.strip_suffix(".upgrade") {
            (Temp::OcrUpgrade, dest)
        } else {
            let (dest, last) = rest.rsplit_once('.')?;
            if let Some(tail) = last.strip_prefix("compile-") {
                let made = tail.len() == 8
                    && tail
                        .bytes()
                        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'));
                let ours = ["series.json", "catalog.json"]
                    .iter()
                    .any(|fixed| bunko_core::names::is_fixed_name(dest, fixed));
                return (made && ours).then_some((Temp::Compiled, Some(dest)));
            }
            let tail = last.strip_prefix("upload-")?;
            let kind = match tail.strip_prefix("copy") {
                Some(pid) if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) => {
                    Temp::Copy
                }
                _ if is_hex(tail, 12) => Temp::Upload,
                _ => return None,
            };
            return (!dest.is_empty()).then_some((kind, Some(dest)));
        }
    };
    is_ocr(dest).then_some((kind, Some(dest)))
}

/// One leftover found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub size: u64,
}

/// `path`, when it is one of Bunko's temporaries and nothing has touched it for
/// [`LEFTOVER_AGE`] at `now`. A folder, a link, a file whose time is unknown or in the
/// future is not. Blocking.
fn left(path: &Path, now: SystemTime) -> Option<Leftover> {
    let (kind, _) = recognise(path.file_name()?.to_str()?)?;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let mut touched = meta.modified().ok()?;
    // A copy can carry the time of the file it was made from while it is being made.
    if matches!(kind, Temp::Copy | Temp::OcrResult) {
        touched = touched.max(changed(meta.as_std()?)?);
    }
    (now.duration_since(touched).ok()? >= LEFTOVER_AGE).then(|| Leftover {
        path: path.to_path_buf(),
        size: meta.len(),
    })
}

/// When this file itself was last changed or made, whatever modification time it carries.
fn changed(meta: &std::fs::Metadata) -> Option<SystemTime> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let secs = u64::try_from(meta.ctime()).ok()?;
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
    }
    #[cfg(not(unix))]
    meta.created().ok()
}

/// The leftovers among `entries`, the listing of the library folder `dir` (`top`: the
/// root) with its fold `groups`. Bunko writes any of its temporaries beside a volume,
/// `catalog.json` at the root only and `series.json` below it only; never one for a name
/// the root reserves for the accounts' own files, nor for a frozen name. Blocking.
pub(crate) fn in_library_folder(
    dir: &Path,
    top: bool,
    entries: &[(String, bool)],
    groups: &FoldGroups,
) -> Vec<Leftover> {
    let now = SystemTime::now();
    let ours = |name: &str| {
        let Some((kind, dest)) = recognise(name) else {
            return false;
        };
        let Some(dest) = dest else {
            return !groups.is_frozen(name);
        };
        let here = match kind {
            Temp::Compiled => top == bunko_core::names::is_fixed_name(dest, "catalog.json"),
            _ => !(top && reader_tree::is_per_user_root_name(dest)),
        };
        here && !groups.is_frozen(name) && !groups.is_frozen(dest)
    };
    entries
        .iter()
        .filter(|(name, is_dir)| !is_dir && ours(name))
        .filter_map(|(name, _)| left(&dir.join(name), now))
        .collect()
}

/// The leftovers in the accounts' folders: an upload or a copy of one of an account's
/// own files, a history file or a correction, each where it is kept. Linked folders are
/// not followed. Blocking.
pub fn in_users(users: &Path) -> Vec<Leftover> {
    let now = SystemTime::now();
    let mut out = Vec::new();
    walk(users, &mut |path| {
        let Some((Temp::Upload | Temp::Copy, Some(dest))) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(recognise)
        else {
            return;
        };
        let Some(rel) = crate::paths::relative_posix(&path.with_file_name(dest), users) else {
            return;
        };
        let Some((user, rel)) = rel.split_once('/') else {
            return;
        };
        let edits = rel
            .split_once('/')
            .is_some_and(|(first, _)| first == crate::EDITS_DIR);
        let kept_there = matches!(reader_tree::per_user(rel), Some(PerUser::File(_)))
            || reader_tree::history_shape_of_rel(rel) == Some(HistoryShape::File)
            || (edits && crate::personal::personal_name(dest).is_some());
        if kept_there && reader_tree::safe_username(user) {
            out.extend(left(path, now));
        }
    });
    out
}

/// The leftovers in a library on this disk, as its start-up walk finds them. Blocking.
pub fn in_library(library: &Path) -> Vec<Leftover> {
    let mut out = Vec::new();
    crate::personal::walk_library(library, &mut |dir, top, entries, groups| {
        out.extend(in_library_folder(dir, top, entries, groups));
    });
    out
}

/// Show `see` every file below `root`, linked files and folders left out. Blocking.
fn walk(root: &Path, see: &mut dyn FnMut(&Path)) {
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // The entry's own type: a link is neither.
            match entry.file_type() {
                Ok(t) if t.is_dir() => todo.push(entry.path()),
                Ok(t) if t.is_file() => see(&entry.path()),
                _ => {}
            }
        }
    }
}

/// Remove a leftover found, if it still is one, under the write lock of what it was to
/// become: a writer of this process that has it holds that lock. Blocking.
pub(crate) fn remove(locks: &PathWriteLocks, found: &Leftover) {
    let path = &found.path;
    let Some((_, dest)) = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(recognise)
    else {
        return;
    };
    let dest = dest.map_or_else(|| path.clone(), |dest| path.with_file_name(dest));
    let Some(_guard) = locks.try_lock(&dest) else {
        return;
    };
    if left(path, SystemTime::now()).is_none() {
        return;
    }
    match fs::remove_file(path) {
        Ok(()) => tracing::info!(
            "[DAV] removed {} ({} bytes): a write that was cut short left it",
            path.display(),
            found.size
        ),
        // Another Bunko's start took it first.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("[DAV] could not remove {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every writer's name has a row, and says what it was to become.
    #[test]
    fn the_table_recognises_every_name_bunko_makes() {
        for (made, kind, dest) in [
            (
                upload_name("V 1.cbz", [0, 1, 0xab, 0xff, 9, 16]),
                Temp::Upload,
                Some("V 1.cbz"),
            ),
            (copy_name("V.1.cbz"), Temp::Copy, Some("V.1.cbz")),
            (
                ocr_result_name("V.mokuro"),
                Temp::OcrResult,
                Some("V.mokuro"),
            ),
            (
                ocr_rename_name("V.paddle.mokuro"),
                Temp::OcrRename,
                Some("V.paddle.mokuro"),
            ),
            (
                ocr_upgrade_name("V.mokuro.gz"),
                Temp::OcrUpgrade,
                Some("V.mokuro.gz"),
            ),
            (cover_name([0xab; 8]), Temp::Cover, None),
            // `bunko_library::fsutil`'s, eight characters of its alphabet.
            (
                ".series.json.compile-a_9z0b1c.tmp".into(),
                Temp::Compiled,
                Some("series.json"),
            ),
        ] {
            assert_eq!(recognise(&made), Some((kind, dest)), "{made}");
        }
    }

    /// What looks alike is somebody's own file.
    #[test]
    fn the_table_recognises_nothing_else() {
        for name in [
            ".bunko-case-0123456789ab-V.cbz",
            ".bunko-case-0123456789ab-V.upload-0123456789ab.tmp",
            ".bunko-case-0123456789ab-V.upload-0123456789ab.tmp.cbz",
            "V.cbz.upload-0123456789ab.tmp",
            ".V.cbz.upload-0123456789AB.tmp",
            ".V.cbz.upload-0123456789a.tmp",
            ".V.cbz.upload-0123456789ab.tmp.cbz",
            ".V.cbz.upload-notes.tmp",
            ".V.cbz.upload-copy.tmp",
            ".V.cbz.upload-copyx1.tmp",
            "..upload-0123456789ab.tmp",
            ".upload-0123456789ab.tmp",
            ".V.cbz.part",
            "V.mokuro.part",
            ".part",
            ".V.orphan.tmp",
            ".V.upgrade.tmp",
            ".notes.json.compile-a_9z0b1c.tmp",
            ".series.json.compile-a_9z0b1.tmp",
            ".mokuro-bunko-cover-0123.tmp",
            "V.webp.tmp",
            "V.mokuro.tmp",
            ".tmp",
            ".",
            "",
        ] {
            assert_eq!(recognise(name), None, "{name}");
        }
    }

    /// A copy being made can carry its source's old time (a COPY sets it just before the
    /// rename): it is as old as the file itself, which nobody can set back.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_copy_is_as_old_as_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let made = |name: String| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(now - 9 * LEFTOVER_AGE).unwrap();
            path
        };
        let copies = [made(copy_name("v.cbz")), made(ocr_result_name("v.mokuro"))];
        for path in &copies {
            assert_eq!(left(path, now), None, "{}", path.display());
            assert!(left(path, now + 2 * LEFTOVER_AGE).is_some());
        }
        let upload = made(upload_name("v.cbz", [0; 6]));
        assert!(left(&upload, now).is_some());
        assert_eq!(left(&upload, now - 9 * LEFTOVER_AGE), None);
    }
}
