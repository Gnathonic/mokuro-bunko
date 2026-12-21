//! The names this program gives to files and folders it means to delete again, and what
//! may be deleted of them when a stopped run left some behind.
//!
//! One row per name ([`TempName`]). The code that makes such an item gets its name from
//! the row, so a name in use and the name looked for are the same.
//!
//! What a clean-up may rely on:
//!
//! * the whole name, by the grammar its producer writes ([`Of`]), and the kind (a
//!   symbolic link is neither a file nor a folder: it is never one of these);
//! * an [`Attempt`]'s lock: held for as long as anybody works on the item, whatever
//!   process that is. Never whether a process of some number lives: numbers repeat, in a
//!   container at every start;
//! * the newest file inside ([`untouched_for`]), not the folder's own time, which does
//!   not change while a file in it grows.
//!
//! What does not read counts as in use.
//!
//! `bunko-ocr` is also compiled into the OCR backend packs and does not use this crate: it
//! keeps the names of its own partial downloads (`models.rs`, `runtime/library.rs`).

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// What carries a [`TempName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
}

/// What stands between a [`TempName`]'s prefix and suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    /// Nothing: one fixed name.
    Nothing,
    /// An OCR backend variant, and since 0.8.0-beta.4 the attempt (`cu130-<16 hex>`).
    Variant,
    /// A backend pack's folder name (`torch-cu130-2.13.0`, `vulkan-0.8.0`).
    Pack,
    /// What was removed, the process and a counter (`torch-cpu-2.13.0-1234-0`).
    Removed,
    /// A version, and since 0.8.0-beta.4 the attempt (`0.8.0-beta.4-<16 hex>`).
    Release,
}

/// One temporary name: `<prefix><of><suffix>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TempName {
    /// What it is, for a log line.
    pub what: &'static str,
    pub prefix: &'static str,
    pub suffix: &'static str,
    pub kind: Kind,
    pub of: Of,
}

/// In the backends folder: the unpacked pack an install or an update has ready.
pub const BACKEND_STAGING: TempName = TempName {
    what: "an unfinished OCR backend install",
    prefix: ".staging-",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Variant,
};
/// In the backends folder: the archives of a pack while it is downloaded.
pub const BACKEND_DOWNLOAD: TempName = TempName {
    what: "the download of an unfinished OCR backend install",
    prefix: ".download",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Nothing,
};
/// In the backends folder: the pack an update replaced, kept until the new one has loaded.
pub const BACKEND_PREVIOUS: TempName = TempName {
    what: "the OCR backend pack an update replaced",
    prefix: ".prev-",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Pack,
};
/// In the backends folder: the pack an install replaces, for as long as the swap takes.
pub const BACKEND_OLD: TempName = TempName {
    what: "the OCR backend pack an install replaced",
    prefix: ".old-",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Pack,
};
/// In the backends folder: the pack a rolled-back update brought (until 0.8.0-beta.3;
/// now [`BACKEND_REMOVING`]).
pub const BACKEND_FAILED: TempName = TempName {
    what: "the OCR backend pack of an update that was rolled back",
    prefix: ".failed-",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Pack,
};
/// In the backends folder: something on its way out ([`remove_folder`]).
pub const BACKEND_REMOVING: TempName = TempName {
    what: "the rest of a removed folder",
    prefix: ".removing-",
    suffix: "",
    kind: Kind::Folder,
    of: Of::Removed,
};
/// Beside the program: a release's archive while the updater downloads it.
pub const UPDATE_ARCHIVE: TempName = TempName {
    what: "the download of an unfinished update",
    prefix: ".mokuro-bunko-update-",
    suffix: ".part",
    kind: Kind::File,
    of: Of::Release,
};
/// Beside the program: the unpacked release the updater has ready.
pub const UPDATE_STAGING: TempName = TempName {
    what: "an unfinished update",
    prefix: ".mokuro-bunko-update-",
    suffix: ".d",
    kind: Kind::Folder,
    of: Of::Release,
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

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The 16 lower-case hexadecimal digits of [`fresh_id`].
pub fn is_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `1.2.3`, `1.2.3-beta.4`, `1.2.3+cu130`, `2.13.0`; with or without a leading `v`.
pub fn is_version(s: &str) -> bool {
    let s = s.strip_prefix('v').unwrap_or(s);
    let (rest, build) = s.split_once('+').map_or((s, None), |(a, b)| (a, Some(b)));
    let (core, pre) = rest
        .split_once('-')
        .map_or((rest, None), |(a, b)| (a, Some(b)));
    let words = |s: &str| {
        s.split('.')
            .all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    };
    core.split('.').count() == 3
        && core.split('.').all(digits)
        && pre.is_none_or(words)
        && build.is_none_or(words)
}

/// A backend variant: `cpu`, `vulkan`, `cu130`, `rocm7.1`.
pub fn is_variant(s: &str) -> bool {
    matches!(s, "cpu" | "vulkan")
        || s.strip_prefix("cu").is_some_and(digits)
        || s.strip_prefix("rocm")
            .is_some_and(|v| v.split('.').all(digits))
}

/// The folder name of a backend pack: `torch-<variant>-<torch version>` or
/// `vulkan-<version>`.
pub fn is_pack(s: &str) -> bool {
    match s.strip_prefix("torch-") {
        Some(rest) => rest
            .split_once('-')
            .is_some_and(|(variant, version)| is_variant(variant) && is_version(version)),
        None => s.strip_prefix("vulkan-").is_some_and(is_version),
    }
}

/// `s` without the `-<16 hex>` of an [`Attempt`], and whether it had one.
fn without_id(s: &str) -> (&str, bool) {
    match s.rsplit_once('-') {
        Some((of, id)) if is_id(id) => (of, true),
        _ => (s, false),
    }
}

impl Of {
    fn matches(self, s: &str) -> bool {
        match self {
            Of::Nothing => s.is_empty(),
            Of::Variant => is_variant(without_id(s).0),
            Of::Pack => is_pack(s),
            Of::Release => is_version(without_id(s).0),
            Of::Removed => {
                let mut parts = s.rsplitn(3, '-');
                let numbers = parts.next().is_some_and(digits) && parts.next().is_some_and(digits);
                // Everything [`remove_folder`] is called for in the backends folder.
                let what = parts.next().unwrap_or_default();
                numbers
                    && (is_pack(what)
                        || [
                            BACKEND_STAGING,
                            BACKEND_DOWNLOAD,
                            BACKEND_PREVIOUS,
                            BACKEND_OLD,
                            BACKEND_FAILED,
                        ]
                        .iter()
                        .any(|row| row.of(what).is_some()))
            }
        }
    }
}

/// An item with one of these names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    /// The part of the name between prefix and suffix.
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
        self.of.matches(of).then_some(of)
    }

    /// The items in `dir` of this name and kind, sorted. Err: the folder could not be
    /// read to its end, so nothing is known of it. (A folder that is not there is empty.)
    pub fn leftovers(&self, dir: &Path) -> io::Result<Vec<Leftover>> {
        let mut out = Vec::new();
        for (path, name, kind) in entries(dir)? {
            if let Some(of) = self.of(&name).filter(|_| kind == Some(self.kind)) {
                out.push(Leftover {
                    path,
                    of: of.to_string(),
                });
            }
        }
        Ok(out)
    }
}

/// What is in `dir`, sorted: path, name and kind (None: a link or something else, never
/// followed). A folder that is not there is empty.
pub fn entries(dir: &Path) -> io::Result<Vec<(PathBuf, String, Option<Kind>)>> {
    let list = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        list => list?,
    };
    let mut out = Vec::new();
    for e in list {
        let e = e?;
        let kind = match e.file_type()? {
            t if t.is_dir() => Some(Kind::Folder),
            t if t.is_file() => Some(Kind::File),
            _ => None,
        };
        out.push((e.path(), e.file_name().to_string_lossy().into_owned(), kind));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Every file under `path` (itself, when it is one) with its metadata; links are listed,
/// not followed. Err when any of it does not read.
pub fn files(path: &Path) -> io::Result<Vec<(PathBuf, std::fs::Metadata)>> {
    let mut out = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(p) = stack.pop() {
        let meta = std::fs::symlink_metadata(&p)?;
        if meta.is_dir() {
            for e in std::fs::read_dir(&p)? {
                stack.push(e?.path());
            }
        } else {
            out.push((p, meta));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// The bytes of the files under `path` (what does not read is not counted).
pub fn size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| size(&e.path()))
        .sum()
}

/// Whether nothing at or under `path` was written for `age` before `now`. An unknown
/// time, one in the future or anything that does not read: no.
pub fn untouched_for(path: &Path, age: Duration, now: SystemTime) -> bool {
    let old = |m: &std::fs::Metadata| {
        m.modified()
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d >= age))
    };
    std::fs::symlink_metadata(path).is_ok_and(|m| old(&m))
        && files(path).is_ok_and(|all| all.iter().all(|(_, m)| old(m)))
}

/// Move the folder `dir` of `root` out of the way with one rename
/// ([`BACKEND_REMOVING`]); a clean-up deletes what has that name. Its new path.
pub fn set_aside(root: &Path, dir: &Path) -> io::Result<PathBuf> {
    static N: AtomicU64 = AtomicU64::new(0);
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let gone = loop {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let of = format!("{name}-{}-{n}", std::process::id());
        let path = root.join(BACKEND_REMOVING.name(&of));
        if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            break path;
        }
    };
    std::fs::rename(dir, &gone)?;
    Ok(gone)
}

/// [`set_aside`] and delete it. Err: the rename failed and nothing changed. Ok: the bytes
/// that are gone; what could not be deleted keeps that name, and the next clean-up goes
/// on with it.
pub fn remove_folder(root: &Path, dir: &Path) -> io::Result<u64> {
    Ok(delete_folder(&set_aside(root, dir)?))
}

/// Delete `dir` and everything in it; returns the bytes that are gone.
pub fn delete_folder(dir: &Path) -> u64 {
    let before = size(dir);
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            crate::say_once::warn(dir, "delete", &e, "it is tried again at the next start");
            before.saturating_sub(size(dir))
        }
        _ => before,
    }
}

/// 16 hexadecimal digits nobody else has.
pub fn fresh_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    static N: AtomicU64 = AtomicU64::new(0);
    // Keyed from the system's random numbers, anew in every process.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(N.fetch_add(1, Ordering::SeqCst));
    h.write_u32(std::process::id());
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    h.write_u128(since.map_or(0, |d| d.as_nanos()));
    format!("{:016x}", h.finish())
}

/// The ownership of one attempt at an install or an update: a name of its own, and
/// `<prefix><of>.lock`, locked for as long as somebody works on what has that name.
/// Dropped, the lock file goes.
#[derive(Debug)]
pub struct Attempt {
    /// What [`TempName::name`] takes: `<variant or version>-<16 hex>`.
    pub of: String,
    lock: PathBuf,
    file: Option<File>,
}

/// Lock `file` if nobody has it. While another thread starts a process, that process
/// holds every lock of this one for a moment, those just given up too: so once more, for
/// a fifth of a second.
fn lock_now(file: &File) -> Result<(), TryLockError> {
    let mut left = 20;
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if left > 0 => {
                left -= 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

fn open_lock(path: &Path, new: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(new)
        .open(path)
}

impl Attempt {
    /// A new attempt at `of` in `dir`, for names of `row`.
    pub fn new(dir: &Path, row: &TempName, of: &str) -> io::Result<Attempt> {
        loop {
            let of = format!("{of}-{}", fresh_id());
            let lock = lock_path(dir, row, &of);
            match open_lock(&lock, true) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
                Ok(file) => {
                    file.lock()?;
                    return Ok(Attempt {
                        of,
                        lock,
                        file: Some(file),
                    });
                }
            }
        }
    }

    /// Go on with the attempt another process made and left ([`Attempt::leave`]). None:
    /// it is not one, or somebody else has it.
    pub fn take_over(dir: &Path, row: &TempName, of: &str) -> Option<Attempt> {
        let lock = lock_path(dir, row, of);
        let file = open_lock(&lock, false).ok()?;
        lock_now(&file).ok()?;
        Some(Attempt {
            of: of.to_string(),
            lock,
            file: Some(file),
        })
    }

    /// Unlock it for whoever takes it over; the lock file stays.
    pub fn leave(mut self) {
        self.file = None;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.lock);
        }
    }
}

fn lock_path(dir: &Path, row: &TempName, of: &str) -> PathBuf {
    dir.join(format!("{}{of}.lock", row.prefix))
}

/// Whether somebody works on the attempt `of` in `dir`. A lock that cannot be looked at
/// counts as held; without a lock file it is nobody's.
pub fn is_held(dir: &Path, row: &TempName, of: &str) -> bool {
    match open_lock(&lock_path(dir, row, of), false) {
        Ok(file) => lock_now(&file).is_err(),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

/// Delete the lock files in `dir` of attempts at `row` that ended without doing so,
/// `age` or longer ago, and whose item is gone.
pub fn drop_dead_locks(
    dir: &Path,
    row: &TempName,
    age: Duration,
    now: SystemTime,
) -> io::Result<()> {
    for (path, name, kind) in entries(dir)? {
        let of = name
            .strip_prefix(row.prefix)
            .and_then(|n| n.strip_suffix(".lock"))
            .filter(|of| without_id(of).1 && row.of.matches(of));
        if let Some(of) = of
            && kind == Some(Kind::File)
            && untouched_for(&path, age, now)
            && std::fs::symlink_metadata(dir.join(row.name(of)))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            && !is_held(dir, row, of)
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

/// Why a lock was not taken: somebody has it, or it cannot be had.
#[derive(Debug)]
pub enum NoLock {
    Held,
    Failed(io::Error),
}

impl std::fmt::Display for NoLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoLock::Held => f.write_str("another process is working there"),
            NoLock::Failed(e) => write!(f, "it cannot be locked: {e}"),
        }
    }
}

/// Lock the file `path` (made when it is not there) unless somebody has it.
pub fn try_lock(path: &Path) -> Result<File, NoLock> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        // Windows locks no file that is open for appending alone.
        .read(true)
        .open(path)
        .map_err(NoLock::Failed)?;
    match lock_now(&file) {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(NoLock::Held),
        Err(TryLockError::Error(e)) => Err(NoLock::Failed(e)),
    }
}

/// Write `bytes` to `path`, whole or not at all: to a new file beside it that is nobody
/// else's (never through a name that is there already, which may be a link), then a
/// rename.
pub fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let (tmp, mut file) = loop {
        let tmp = path.with_file_name(format!("{name}.{}.tmp", fresh_id()));
        match open_lock(&tmp, true) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            r => break (tmp, r?),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let r = written.and_then(|()| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 3600);

    #[test]
    fn a_name_made_from_a_row_is_found_by_it_and_by_no_other() {
        let id = fresh_id();
        for r in ALL {
            let made: Vec<String> = match r.of {
                Of::Nothing => vec!["".into()],
                Of::Variant => vec!["rocm7.1".into(), format!("cu130-{id}")],
                Of::Pack => vec!["torch-cpu-2.13.0".into(), "vulkan-0.8.0-beta.2".into()],
                Of::Release => vec!["v0.8.0-beta.4".into(), format!("0.8.0-beta.4-{id}")],
                Of::Removed => vec!["torch-cpu-2.13.0-1234-0".into()],
            };
            for of in &made {
                let name = r.name(of);
                for other in ALL {
                    let found = other.of(&name);
                    assert_eq!(found, (other == r).then_some(of.as_str()), "{name}");
                }
            }
        }
    }

    /// Whatever [`remove_folder`] is given in the backends folder, its rest is recognised.
    #[test]
    fn everything_on_its_way_out_is_recognised() {
        let id = fresh_id();
        for what in [
            "torch-rocm7.1-2.13.0".to_string(),
            "vulkan-0.8.0".into(),
            ".download".into(),
            ".staging-cpu".into(),
            format!(".staging-cpu-{id}"),
            ".prev-torch-cpu-2.13.0".into(),
            ".old-vulkan-0.8.0".into(),
            ".failed-torch-cu130-2.13.0".into(),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir(tmp.path().join(&what)).unwrap();
            // The deletion is stopped right after the rename.
            let stopped = tmp
                .path()
                .join(BACKEND_REMOVING.name(&format!("{what}-7-3")));
            std::fs::rename(tmp.path().join(&what), &stopped).unwrap();
            let found = BACKEND_REMOVING.leftovers(tmp.path()).unwrap();
            assert_eq!(found.len(), 1, "{what}");
        }
    }

    #[test]
    fn near_misses_are_nobodys() {
        for name in [
            ".removing-torch-notes",
            ".removing-torch-notes-1-2",
            ".removing-torch-cpu-2.13.0",
            ".removing-torch-cpu-2.13.0-12",
            ".removing-torch-cpu-2.13.0-pid-0",
            ".removing-photos-1-2",
            ".failed-torch-notes",
            ".failed-photos",
            ".old-vulkan-notes",
            ".old-vulkan-1-backup",
            ".prev-torch-cpu",
            ".staging-photos",
            ".staging-cpu-old",
            ".staging-cpu-0123",
            ".download-mine",
            ".mokuro-bunko-update-2025-notes.d",
            ".mokuro-bunko-update-2025.part",
            ".mokuro-bunko-update-.d",
            ".mokuro-bunko-update-0.8.0.d.mine",
            "mokuro-bunko-update-0.8.0.d",
            ".mokuro-bunko-previous",
        ] {
            for r in ALL {
                assert_eq!(r.of(name), None, "{name} by {r:?}");
            }
        }
    }

    #[test]
    fn versions_variants_and_packs() {
        for v in [
            "0.8.0",
            "v0.8.0",
            "0.8.0-beta.12",
            "2.13.0+cu130",
            "1.0.0-rc-1",
        ] {
            assert!(is_version(v), "{v}");
        }
        for v in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "2025-notes",
            "1.2.3-",
            "1.2.3-a b",
        ] {
            assert!(!is_version(v), "{v}");
        }
        for v in ["cpu", "vulkan", "cu130", "rocm7.1"] {
            assert!(is_variant(v), "{v}");
        }
        for v in ["", "cu", "rocm", "rocm7.", "cpu2", "photos"] {
            assert!(!is_variant(v), "{v}");
        }
    }

    /// Only the row's kind counts, and a link is neither.
    #[cfg(unix)]
    #[test]
    fn a_link_or_another_kind_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("in")).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join(".download")).unwrap();
        std::fs::write(tmp.path().join(".staging-cpu"), b"x").unwrap();
        assert_eq!(BACKEND_DOWNLOAD.leftovers(tmp.path()).unwrap(), []);
        assert_eq!(BACKEND_STAGING.leftovers(tmp.path()).unwrap(), []);
        assert!(!untouched_for(
            &tmp.path().join("nothing"),
            DAY,
            SystemTime::now()
        ));
    }

    /// The age is the newest file's, however old the folder looks; the wall clock is not
    /// asked.
    #[test]
    fn the_newest_file_inside_says_how_old_a_folder_is() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(".download");
        std::fs::create_dir(&dir).unwrap();
        let part = dir.join("pack.tar.zst.part");
        std::fs::write(&part, b"x").unwrap();
        let start = std::fs::metadata(&part).unwrap().modified().unwrap();
        let later = start + DAY * 3;
        assert!(untouched_for(&dir, DAY, later));
        assert!(!untouched_for(&dir, DAY * 4, later));
        // The download goes on; the folder's own time does not change.
        File::options()
            .append(true)
            .open(&part)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(!untouched_for(&dir, DAY, later));
        assert!(!untouched_for(&dir, DAY, start), "a time in the future");
    }

    #[test]
    fn an_attempt_is_held_until_it_ends_and_can_change_hands() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let a = Attempt::new(dir, &BACKEND_STAGING, "cpu").unwrap();
        let b = Attempt::new(dir, &BACKEND_STAGING, "cpu").unwrap();
        assert_ne!(a.of, b.of, "each its own");
        let of = a.of.clone();
        assert_eq!(
            BACKEND_STAGING.of(&BACKEND_STAGING.name(&of)),
            Some(of.as_str())
        );
        assert!(is_held(dir, &BACKEND_STAGING, &of));
        assert!(Attempt::take_over(dir, &BACKEND_STAGING, &of).is_none());
        a.leave();
        assert!(!is_held(dir, &BACKEND_STAGING, &of));
        let a = Attempt::take_over(dir, &BACKEND_STAGING, &of).unwrap();
        assert!(is_held(dir, &BACKEND_STAGING, &of));
        // The lock of a run that was killed goes when it is old and its folder is gone.
        b.leave();
        let later = SystemTime::now() + DAY * 2;
        drop_dead_locks(dir, &BACKEND_STAGING, DAY, later).unwrap();
        assert!(is_held(dir, &BACKEND_STAGING, &of), "not a held one");
        assert_eq!(entries(dir).unwrap().len(), 1);
        drop(a);
        assert_eq!(entries(dir).unwrap(), []);
    }

    /// Nothing already there is written to, under any name the former code used, and two
    /// writers at once publish one whole record.
    #[test]
    fn a_record_is_written_through_no_name_that_is_there() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let record = dir.join(".update.json");
        std::fs::write(dir.join("mine"), b"mine").unwrap();
        std::fs::write(dir.join(".update.json.tmp"), b"mine").unwrap();
        std::fs::hard_link(dir.join("mine"), &record).unwrap();
        write_whole(&record, b"one").unwrap();
        assert_eq!(std::fs::read(dir.join("mine")).unwrap(), b"mine");
        assert_eq!(
            std::fs::read(dir.join(".update.json.tmp")).unwrap(),
            b"mine"
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&record).unwrap();
            std::os::unix::fs::symlink(dir.join("mine"), &record).unwrap();
            write_whole(&record, b"one").unwrap();
            assert_eq!(std::fs::read(dir.join("mine")).unwrap(), b"mine");
        }
        let texts = ["a".repeat(100_000), "b".repeat(100_000)];
        std::thread::scope(|s| {
            for t in &texts {
                s.spawn(|| write_whole(&record, t.as_bytes()).unwrap());
            }
        });
        assert!(texts.contains(&std::fs::read_to_string(&record).unwrap()));
        assert_eq!(entries(dir).unwrap().len(), 3, "no temporary file stays");
        assert!(write_whole(&dir.join("missing/record"), b"x").is_err());
    }

    /// The code that works in the backends folder and beside the program takes every name
    /// it deletes again from [`ALL`]: a hidden name written out there is either listed
    /// here, as one that stays, or a leftover nothing would ever find.
    #[test]
    fn every_temporary_name_comes_from_the_table() {
        const STAY: &[&str] = &[
            ".install.lock",
            ".models-incomplete",
            ".remove-at-start.json",
            ".update.lock",
            ".hardware.json",
            ".mokuro-bunko-previous{}",
            ".{name}.previous",
        ];
        const ENDINGS: &[&str] = &[".part", ".tar.zst", ".whl", ".sig", ".lock", ".exe", ".tmp"];
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut names = 0;
        for file in [
            "mokuro-bunko/src/autoupdate.rs",
            "mokuro-bunko/src/pack_removal.rs",
            "mokuro-bunko/src/cmd/install_ocr.rs",
            "bunko-update/src/lib.rs",
            "bunko-update/src/backend.rs",
        ] {
            let text = std::fs::read_to_string(crates.join(file)).unwrap();
            let code = text.split("mod tests {").next().unwrap();
            for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
                for literal in line.split('"').skip(1).step_by(2) {
                    let hidden = literal.strip_prefix('.').is_some_and(|rest| {
                        rest.starts_with(|c: char| c.is_ascii_alphabetic() || c == '{')
                    });
                    if hidden {
                        names += 1;
                        assert!(
                            STAY.contains(&literal)
                                || ENDINGS.iter().any(|e| literal.starts_with(e)),
                            "{file}: {literal:?} is not from the table"
                        );
                    }
                }
            }
        }
        assert!(names > 5, "the code was read");
    }
}
