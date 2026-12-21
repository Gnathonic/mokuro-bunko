//! The temporary files Bunko writes inside a library and under `users/`, in one table,
//! and the start-up sweep of those a hard stop left behind (a power cut, a kill): their
//! writers remove them on every other way out, and no listing shows an upload's.
//!
//! Every writer takes its name from here, so a name with no row cannot be made. The
//! sweep deletes only what a row recognises exactly, once it is a day old, under the
//! write lock of the file it was to become. [`crate::paths::is_staging_name`] is looser
//! (it hides names) and must never decide a delete: it also covers `.bunko-case-*`, the
//! user's own file in the middle of a case-only rename.

use std::path::Path;
use std::time::{Duration, SystemTime};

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

/// The temporary name of the cover `name`.
pub fn cover_name(name: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(name.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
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

/// One temporary file found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leftover {
    pub kind: Temp,
    pub size: u64,
}

/// `path`, when it is one of Bunko's temporaries and has been left alone for
/// [`LEFTOVER_AGE`]. A folder, a link, a file whose time is unknown or in the future is
/// not. Blocking.
pub fn left(path: &Path) -> Option<Leftover> {
    let (kind, _) = recognise(path.file_name()?.to_str()?)?;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let age = SystemTime::now()
        .duration_since(meta.modified().ok()?)
        .ok()?;
    (age >= LEFTOVER_AGE).then(|| Leftover {
        kind,
        size: meta.len(),
    })
}

/// Show `see` every file below `root`, linked files and folders left out. Blocking.
pub fn walk(root: &Path, see: &mut dyn FnMut(&Path)) {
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

/// Remove `path` if it is still a leftover, under the write lock of what it was to
/// become: a writer that has it holds that lock. The bytes freed. Blocking.
pub(crate) fn remove(locks: &PathWriteLocks, path: &Path) -> Option<u64> {
    let (_, dest) = recognise(path.file_name()?.to_str()?)?;
    let dest = dest.map_or_else(|| path.to_path_buf(), |dest| path.with_file_name(dest));
    let _guard = locks.try_lock(&dest)?;
    let found = left(path)?;
    match fs::remove_file(path) {
        Ok(()) => {
            tracing::info!(
                "[DAV] removed {} ({} bytes): a write that was cut short left it",
                path.display(),
                found.size
            );
            Some(found.size)
        }
        Err(e) => {
            tracing::warn!("[DAV] could not remove {}: {e}", path.display());
            None
        }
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
            (cover_name("V.webp"), Temp::Cover, None),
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
}
