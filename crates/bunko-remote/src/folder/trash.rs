//! The in-folder trash (D16): `<root>/.mokuro-bunko-trash/<UTC stamp>-<op8>/<path>`.
//!
//! Always on the library's own device, so every step is a rename. Every trashed file
//! is called `<name>.bunko-trashed`, and the trash folder's name is reserved: no
//! reader lists anything in it (readers filter by basename suffix). A file goes in one
//! rename, and so does a folder, whole or not at all; the files in it get their marks in
//! the trash. The purge, at connect and daily, removes batches older than [`KEEP_DAYS`]
//! and sets the marks that are missing in the others (Bunko stopped, or the disk went).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backend::BErr;
use crate::names::{FOLDER_TRASH_DIR, TRASHED_SUFFIX};

use super::fsops::{self, Act, io_err};

/// How long a trashed batch stays recoverable.
pub(crate) const KEEP_DAYS: u64 = 30;

/// `yyyymmddThhmmssZ` (UTC) of `t`.
pub(crate) fn stamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// The unix seconds a batch name `yyyymmddThhmmssZ-…` starts with.
pub(crate) fn parse_stamp(name: &str) -> Option<i64> {
    let s = name.get(..16)?;
    let b = s.as_bytes();
    if b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(r)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (y, mo, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    let (h, mi, se) = (num(9..11)?, num(11..13)?, num(13..15)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se)
}

// Howard Hinnant's civil-calendar algorithms (proleptic Gregorian, UTC).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The trash folder of the library at `root`, created (and hidden on Windows). A
/// trash folder that is a link (or not a folder) is refused: what is trashed would
/// leave the library through it.
fn trash_dir(root: &Path) -> Result<PathBuf, BErr> {
    let dir = root.join(FOLDER_TRASH_DIR);
    match std::fs::create_dir(&dir) {
        Ok(()) => fsops::set_hidden(&dir),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if !real_dir(&dir) {
                return Err(BErr::Fatal(format!(
                    "{FOLDER_TRASH_DIR} in the library folder is a link or not a folder: \
                     Bunko does not trash through it"
                )));
            }
        }
        Err(e) => return Err(io_err(&e, Act::Create, FOLDER_TRASH_DIR)),
    }
    Ok(dir)
}

/// `dir` is a folder, not a link to one (nor a junction).
fn real_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
}

/// The path `p` with `more` and the mark of a trashed file behind its name.
fn marked(p: &Path, more: &str) -> PathBuf {
    let mut name = p.file_name().unwrap_or_default().to_os_string();
    name.push(more);
    name.push(TRASHED_SUFFIX);
    p.with_file_name(name)
}

/// Mark every file below `dir`, a batch or a folder in one, that is not marked. A name
/// already taken there gets the `token` before the mark. What fails is left for the next
/// purge.
fn mark(dir: &Path, token: &str) {
    let set = |f: &Path| match super::rename_new(f, &marked(f, ""), false) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            super::rename_new(f, &marked(f, &format!("~{token}")), false)
        }
        r => r,
    };
    let mut failed = None;
    match files_below(dir) {
        Ok(files) => {
            for f in files {
                let name = f.to_string_lossy().to_ascii_lowercase();
                if !name.ends_with(TRASHED_SUFFIX)
                    && let Err(e) = set(&f)
                {
                    failed = Some(e);
                }
            }
        }
        Err(e) => failed = Some(e),
    }
    if let Some(e) = failed {
        tracing::warn!(
            "folder: not every file in {} got its trash name: {e}",
            dir.display()
        );
    }
}

/// Move the folder `abs`, in which the files `seen` were, to `dest`. When one of them did not
/// come along, that was another folder (a disk was mounted there, or went): it goes back.
fn move_folder(abs: &Path, dest: &Path, seen: &[PathBuf], pid: &str) -> Result<(), BErr> {
    std::fs::rename(abs, dest).map_err(|e| io_err(&e, Act::Rename, pid))?;
    whole_or_back(abs, dest, seen, pid)
}

/// [`move_folder`] after its rename.
fn whole_or_back(abs: &Path, dest: &Path, seen: &[PathBuf], pid: &str) -> Result<(), BErr> {
    let there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    let came = |f: &PathBuf| {
        let to = f.strip_prefix(abs).map(|rel| dest.join(rel));
        // A purge can have marked it by now.
        to.is_ok_and(|to| there(&to) || there(&marked(&to, "")))
    };
    // Not even the folder is there: the disk of the library went after it said yes.
    if seen.iter().all(came) || !there(dest) {
        return Ok(());
    }
    if let Err(e) = super::rename_new(dest, abs, true) {
        tracing::warn!("folder: {} stays in the trash: {e}", dest.display());
    }
    Err(changed(pid))
}

fn changed(pid: &str) -> BErr {
    BErr::Transient(format!("{pid} changed while it was deleted"))
}

/// Every non-folder entry below `dir` (symbolic links are not followed), deepest
/// first. An entry whose path would lead to another one ([`super::has_own_path`]) is left
/// out, with what is below it: it moves with its folder.
fn files_below(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            if !super::has_own_path(&e.file_name()) {
                continue;
            }
            let t = e.file_type()?;
            if t.is_dir() {
                stack.push((e.path(), depth + 1));
            } else {
                out.push((depth + 1, e.path()));
            }
        }
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.0));
    Ok(out.into_iter().map(|(_, p)| p).collect())
}

/// Move the entry at `abs`, below `root`, into a new trash batch. The caller checked
/// that it exists. A folder comes with the `archives` that must be in it: without one of
/// them it is another folder (its disk went), and stays.
pub(crate) fn trash(
    root: &Path,
    abs: &Path,
    archives: Option<&[PathBuf]>,
    now: SystemTime,
    token: &str,
) -> Result<(), BErr> {
    let rel = abs
        .strip_prefix(root)
        .map_err(|_| BErr::Fatal("a path outside the library folder".into()))?;
    let pid = &*rel.to_string_lossy();
    let dest = trash_dir(root)?
        .join(format!("{}-{token}", stamp(now)))
        .join(rel);
    let seen = match archives {
        Some(_) => files_below(abs).map_err(|e| io_err(&e, Act::Read, pid))?,
        None => Vec::new(),
    };
    let mut missing: HashSet<&PathBuf> = archives.unwrap_or_default().iter().collect();
    seen.iter().for_each(|f| _ = missing.remove(f));
    if !missing.is_empty() {
        return Err(changed(pid));
    }
    dest.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .map_err(|e| io_err(&e, Act::Create, FOLDER_TRASH_DIR))?;
    if archives.is_some() {
        move_folder(abs, &dest, &seen, pid)?;
        mark(&dest, token);
    } else {
        std::fs::rename(abs, marked(&dest, "")).map_err(|e| io_err(&e, Act::Rename, pid))?;
    }
    if let Some(parent) = abs.parent() {
        fsops::fsync_dir(parent);
    }
    Ok(())
}

/// Remove the trash batches older than [`KEEP_DAYS`], and mark the files in the others; a
/// batch whose name is not a stamp is left alone. Returns how many went.
pub(crate) fn purge(root: &Path, now: SystemTime) -> usize {
    let dir = root.join(FOLDER_TRASH_DIR);
    // A link would have the purge empty a folder elsewhere.
    if !real_dir(&dir) {
        return 0;
    }
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let now_s = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let keep = Duration::from_secs(KEEP_DAYS * 86_400).as_secs() as i64;
    let mut gone = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(at) = name.to_str().and_then(parse_stamp) else {
            continue;
        };
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        if now_s - at <= keep {
            if is_dir {
                let token = name.to_str().and_then(|n| n.rsplit('-').next());
                mark(&e.path(), token.unwrap_or_default());
            }
            continue;
        }
        let r = if is_dir {
            std::fs::remove_dir_all(e.path())
        } else {
            std::fs::remove_file(e.path())
        };
        match r {
            Ok(()) => gone += 1,
            Err(err) => tracing::warn!(batch = ?name, "folder: cannot purge a trash batch: {err}"),
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Its disk went while a folder was on its way to the trash: the empty folder it was
    /// mounted on goes back.
    #[test]
    fn a_folder_that_moved_without_its_files_goes_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (abs, dest) = (tmp.path().join("S"), tmp.path().join("trash"));
        std::fs::create_dir(&abs).unwrap();
        std::fs::write(abs.join("a.cbz"), b"a").unwrap();
        let mut seen = files_below(&abs).unwrap();
        seen.push(abs.join("b.cbz"));
        let r = move_folder(&abs, &dest, &seen, "S");
        assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
        assert!(abs.join("a.cbz").exists() && !dest.exists());
        seen.pop();
        move_folder(&abs, &dest, &seen, "S").unwrap();
        assert!(dest.join("a.cbz").exists() && !abs.exists());
    }

    /// The rename was done, and the disk of the library went with all that was moved: the
    /// folder is in the trash there.
    #[test]
    fn a_folder_that_moved_before_its_disk_went_is_in_the_trash() {
        let tmp = tempfile::tempdir().unwrap();
        let (abs, dest) = (tmp.path().join("S"), tmp.path().join("trash"));
        whole_or_back(&abs, &dest, &[abs.join("a.cbz")], "S").unwrap();
    }

    #[test]
    fn stamps_round_trip() {
        for secs in [0u64, 951_782_400, 1_760_000_000, 4_102_444_800] {
            let t = UNIX_EPOCH + Duration::from_secs(secs);
            let s = stamp(t);
            assert_eq!(
                parse_stamp(&format!("{s}-deadbeef")),
                Some(secs as i64),
                "{s}"
            );
        }
        assert_eq!(
            stamp(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "20000229T000000Z"
        );
        for bad in [
            "",
            "2020",
            "20201301T000000Z-x",
            "2020010lT000000Z",
            "20200101 000000Z",
        ] {
            assert_eq!(parse_stamp(bad), None, "{bad}");
        }
    }
}
