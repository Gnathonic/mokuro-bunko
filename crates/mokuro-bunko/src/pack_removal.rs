//! Removing the installed OCR backend packs (This server's Remove) without ever leaving
//! one half deleted, and cleaning up after installs and updates that were stopped.
//!
//! * A pack goes in two steps: one rename takes it out of the packs' names
//!   (`<backends>/.removing-<name>-<pid>-<n>`, which no pack lookup reads), then the
//!   directory is deleted ([`temp_names::remove_folder`]). A pack is therefore installed
//!   whole or not at all: a deletion that fails partway leaves only that, which the next
//!   [`sweep`] deletes. A rename that fails leaves the pack as it was.
//! * The server never loads a pack itself: its OCR runs in its worker process, and the
//!   removal runs once that is gone (`server_machine`). So every pack goes at once, on
//!   every system.
//! * [`sweep`] deletes what an install or an update that was stopped left, when all of it
//!   is known for that; what is not stays, and [`kept`] names it for the owner.
//! * An older 0.8 server, which loaded the packs itself, put off the removal of a pack
//!   it had loaded (Windows) to its next start, in `<backends>/.remove-at-start.json`.
//!   [`at_start`] still honours such a record.
//!
//! Everything here is done under the lock of the folder's installs.

use crate::cmd::install_ocr::LOCK_FILE;
use bunko_core::say_once;
use bunko_core::temp_names::{
    self, BACKEND_DOWNLOAD, BACKEND_FAILED, BACKEND_OLD, BACKEND_REMOVING, BACKEND_STAGING, Kind,
    NoLock, is_pack,
};
use bunko_update::backend::{PACK_JSON, PackManifest, sha256_file};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

/// The packs an older 0.8 server left to remove at the next start.
pub const PENDING_FILE: &str = ".remove-at-start.json";
/// How long nothing was written to an unfinished install that a sweep at a start deletes.
const DAY: Duration = Duration::from_secs(24 * 3600);

/// The record of [`PENDING_FILE`].
#[derive(Debug, Default, Serialize, Deserialize)]
struct Pending {
    packs: Vec<String>,
}

/// What a removal did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Removal {
    /// Packs no longer installed.
    pub removed: Vec<String>,
    /// Packs left in place (name, why): they are as they were.
    pub failed: Vec<(String, String)>,
    /// Bytes of the packs, and of the leftovers swept with them, that are gone.
    pub freed: u64,
    /// Folders that stay in the backends folder because nothing proves them Bunko's.
    pub kept: Vec<Kept>,
}

/// Something a clean-up leaves alone: for the owner to look at, and to delete with
/// `mokuro-bunko models prune --delete <path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub path: PathBuf,
    pub size: u64,
    pub why: String,
}

/// The packs a legacy record names. Err: there is a record and it does not read.
fn pending(root: &Path) -> io::Result<Vec<String>> {
    let text = match std::fs::read(root.join(PENDING_FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r?,
    };
    let record: Pending = serde_json::from_slice(&text)?;
    Ok(record.packs.into_iter().filter(|n| is_pack(n)).collect())
}

fn write_pending(root: &Path, packs: &[String]) -> io::Result<()> {
    let path = root.join(PENDING_FILE);
    if packs.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let body = serde_json::to_string_pretty(&Pending {
        packs: packs.to_vec(),
    })?;
    temp_names::write_whole(&path, body.as_bytes())
}

/// Whether `root` is a folder installs of this machine use: a storage's own `backends`,
/// or one the owner chose (`MOKURO_BACKENDS_DIR`, which may hold anything) that an install
/// ran in. Only then is it looked at any closer.
fn is_managed(root: &Path, storages: &[PathBuf]) -> bool {
    storages.iter().any(|s| s.join("backends") == root) || root.join(LOCK_FILE).is_file()
}

/// Remove every pack installed under `root` (the packs [`bunko_update::backend::installed`]
/// lists), and what stopped installs left there ([`sweep`]).
pub fn remove_installed(root: &Path, storages: &[PathBuf]) -> Removal {
    let mut out = Removal::default();
    let installed: Vec<(PathBuf, String)> = bunko_update::backend::installed(root)
        .into_iter()
        .filter_map(|(dir, _)| {
            let name = dir.file_name()?.to_string_lossy().into_owned();
            is_pack(&name).then_some((dir, name))
        })
        .collect();
    let managed = is_managed(root, storages);
    if installed.is_empty() && (!managed || !root.is_dir()) {
        return out;
    }
    let _lock = match temp_names::try_lock(&root.join(LOCK_FILE)) {
        Ok(lock) => lock,
        Err(e) => {
            let why = match e {
                NoLock::Held => "an OCR install is running; try again when it is done".into(),
                NoLock::Failed(e) => format!("{}: {e}", root.join(LOCK_FILE).display()),
            };
            out.failed = installed
                .into_iter()
                .map(|(_, n)| (n, why.clone()))
                .collect();
            return out;
        }
    };
    for (dir, name) in installed {
        match temp_names::remove_folder(root, &dir) {
            Ok(freed) => {
                info!("Removed the OCR backend pack {}", dir.display());
                out.freed += freed;
                out.removed.push(name);
            }
            Err(e) => {
                warn!(
                    "Could not remove the OCR backend pack {} ({e}); it is left as it was",
                    dir.display()
                );
                out.failed.push((name, e.to_string()));
            }
        }
    }
    if managed {
        out.freed += sweep_locked(root, When::Remove, SystemTime::now());
        out.kept = kept(root, storages).unwrap_or_default();
    }
    out
}

/// What asks for a [`sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// A start. `ocr_on`: this machine reads OCR, so what an interrupted install has
    /// downloaded stays: it goes on from there.
    Start { ocr_on: bool },
    /// The owner removes OCR from this machine and wants the space.
    Remove,
}

/// Delete what installs and updates that were stopped halfway left in the backends folder
/// `root`; returns the bytes that are gone. Deleted is:
///
/// * the rest of a removed folder (`.removing-…`);
/// * the unpacked pack of an unfinished install (`.staging-…`) that nobody works on, not
///   written to for a day (with a Remove at once), and its download, except at a start
///   with OCR on;
/// * the pack an install replaced or a rollback took back (`.old-…`, `.failed-…`), once
///   every file in it has the sha256 its `pack.json` gives; the replaced one, but for a
///   Remove, only while its successor is installed whole.
///
/// Whatever holds a file that is not a pack's stays, and so does what does not read. So
/// does the pack an update keeps for its rollback (`.prev-…`): the update itself deletes
/// that. Nothing is done while an install holds the folder's lock.
pub fn sweep(root: &Path, when: When, storages: &[PathBuf], now: SystemTime) -> u64 {
    // Looked at first: no lock file appears where there is nothing to do.
    let anything = temp_names::entries(root).is_ok_and(|all| {
        all.iter()
            .any(|(_, n, _)| n.starts_with('.') && n != LOCK_FILE)
    });
    if !anything || !is_managed(root, storages) {
        return 0;
    }
    let freed = match temp_names::try_lock(&root.join(LOCK_FILE)) {
        Ok(_lock) => sweep_locked(root, when, now),
        Err(NoLock::Held) => {
            info!(
                "An OCR install into {} is running: what earlier ones left there waits for the next start",
                root.display()
            );
            0
        }
        Err(NoLock::Failed(e)) => {
            say_once::warn(root, "lock", &e, "nothing was cleaned up there");
            0
        }
    };
    if freed > 0 {
        info!(
            "Unfinished OCR installs and updates: {} freed in {}",
            crate::cmd::models::size(freed),
            root.display()
        );
    }
    freed
}

fn sweep_locked(root: &Path, when: When, now: SystemTime) -> u64 {
    let mut freed = 0;
    for row in [
        BACKEND_REMOVING,
        BACKEND_STAGING,
        BACKEND_DOWNLOAD,
        BACKEND_FAILED,
        BACKEND_OLD,
    ] {
        let found = match row.leftovers(root) {
            Ok(found) => found,
            Err(e) => {
                say_once::warn(root, "read", &e, "nothing was cleaned up there");
                return freed;
            }
        };
        for l in found {
            let in_use = temp_names::is_held(root, &BACKEND_STAGING, &l.of)
                || (when != When::Remove && !temp_names::untouched_for(&l.path, DAY, now));
            let go = if row == BACKEND_REMOVING {
                freed += temp_names::delete_folder(&l.path);
                continue;
            } else if row == BACKEND_STAGING {
                !in_use && holds_only(&l.path, Check::Names)
            } else if row == BACKEND_DOWNLOAD {
                when != (When::Start { ocr_on: true }) && !in_use && only_downloads(&l.path)
            } else if row == BACKEND_OLD && when != When::Remove && !is_whole(&root.join(&l.of)) {
                false
            } else {
                holds_only(&l.path, Check::Bytes)
            };
            if !go {
                continue;
            }
            match temp_names::remove_folder(root, &l.path) {
                Ok(bytes) => {
                    info!("Deleted {} ({})", l.path.display(), row.what);
                    freed += bytes;
                }
                Err(e) => {
                    say_once::warn(&l.path, "delete", &e, "it is tried again at the next start");
                }
            }
        }
    }
    if let Err(e) = temp_names::drop_dead_locks(root, &BACKEND_STAGING, DAY, now) {
        say_once::warn(root, "read", &e, "old lock files stay there");
    }
    freed
}

fn manifest(pack: &Path) -> Option<PackManifest> {
    PackManifest::parse(&std::fs::read(pack.join(PACK_JSON)).ok()?).ok()
}

/// The files `m` puts in a pack's folder: path to size and sha256 (none: an alias).
fn listed(m: &PackManifest) -> BTreeMap<PathBuf, Option<(u64, &str)>> {
    let files = m.files.iter().map(|f| (&f.path, f.size, &f.sha256));
    let external = m.external.iter().flat_map(|e| &e.files);
    files
        .chain(external.map(|f| (&f.path, f.size, &f.sha256)))
        .map(|(p, size, sha256)| (PathBuf::from(p), Some((size, sha256.as_str()))))
        .chain(m.links.iter().map(|l| (PathBuf::from(&l.path), None)))
        .collect()
}

/// How closely [`holds_only`] looks at a file its `pack.json` names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// It is there (it may be written in part).
    Names,
    /// It has the size and the sha256 `pack.json` gives.
    Bytes,
}

/// Whether everything in the pack folder `dir` is the pack's, by its `pack.json` (which an
/// unpacking writes first). What does not read is not.
fn holds_only(dir: &Path, check: Check) -> bool {
    let Ok(all) = temp_names::files(dir) else {
        return false;
    };
    if all.is_empty() {
        return true;
    }
    let Some(m) = manifest(dir) else {
        return false;
    };
    let listed = listed(&m);
    // Aliases are links, or copies of the file beside them that they name.
    let target = |rel: &Path| {
        let link = m.links.iter().find(|l| Path::new(&l.path) == rel)?;
        listed.get(&rel.with_file_name(&link.target)).copied()?
    };
    let known = |path: &Path, meta: &std::fs::Metadata| {
        let rel = path.strip_prefix(dir).ok()?;
        if rel == Path::new(PACK_JSON) {
            return meta.is_file().then_some(None);
        }
        let entry = *listed.get(rel)?;
        if meta.is_symlink() {
            return entry.is_none().then_some(None);
        }
        let expected = entry.or_else(|| target(rel))?;
        (check == Check::Names || expected.0 == meta.len()).then_some(Some(expected.1))
    };
    // The names and the sizes first: they cost nothing.
    let mut to_hash = Vec::new();
    for (path, meta) in &all {
        match known(path, meta) {
            None => return false,
            Some(Some(sha256)) if check == Check::Bytes => to_hash.push((path, sha256)),
            Some(_) => {}
        }
    }
    to_hash
        .into_iter()
        .all(|(p, want)| sha256_file(p).is_ok_and(|(got, _)| got.eq_ignore_ascii_case(want)))
}

/// Whether the pack in `dir` is there with all its files (by name and size) and is one
/// this release opens.
fn is_whole(dir: &Path) -> bool {
    manifest(dir).is_some_and(|m| {
        bunko_engines::torch::abi::release_opens_pack(&m.bunko_version, bunko_core::VERSION)
            && m.target == bunko_update::TARGET
            && listed(&m).iter().all(|(rel, file)| {
                std::fs::metadata(dir.join(rel))
                    .is_ok_and(|f| f.is_file() && file.is_none_or(|(size, _)| f.len() == size))
            })
    })
}

/// Whether the download folder `dir` holds nothing but what installs download into it: a
/// pack's archive or its parts, and NVIDIA's packages, whole or in part.
fn only_downloads(dir: &Path) -> bool {
    temp_names::files(dir).is_ok_and(|all| {
        all.iter().all(|(path, meta)| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            meta.is_file() && path.parent() == Some(dir) && is_download(&name)
        })
    })
}

/// `mokuro-bunko-backend-<version>-<platform>-<variant>.tar.zst[.<nnn>][.part]` or
/// `nvidia_<package>-<version>-py3-none-<platform>.whl[.part]`.
fn is_download(name: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let name = name.strip_suffix(".part").unwrap_or(name);
    if let Some(rest) = name.strip_prefix("mokuro-bunko-backend-") {
        let rest = match rest.rsplit_once('.') {
            Some((r, n)) if n.len() == 3 && digits(n) => r,
            _ => rest,
        };
        let Some((rest, variant)) = rest
            .strip_suffix(".tar.zst")
            .and_then(|r| r.rsplit_once('-'))
        else {
            return false;
        };
        return temp_names::is_variant(variant)
            && crate::cmd::install_ocr::PACK_PLATFORMS.iter().any(|p| {
                rest.strip_suffix(p)
                    .and_then(|r| r.strip_suffix('-'))
                    .is_some_and(temp_names::is_version)
            });
    }
    let Some(wheel) = name
        .strip_prefix("nvidia_")
        .and_then(|n| n.strip_suffix(".whl"))
    else {
        return false;
    };
    let parts: Vec<&str> = wheel.split('-').collect();
    matches!(parts[..], [package, version, "py3", "none", platform]
        if !package.is_empty() && !platform.is_empty() && version.split('.').all(digits))
}

/// The folders in the backends folder `root` that no clean-up takes, with the reason:
/// everything but the installed packs and an install under way. Nothing in a folder no
/// install ran in.
pub fn kept(root: &Path, storages: &[PathBuf]) -> io::Result<Vec<Kept>> {
    let mut out = Vec::new();
    if !is_managed(root, storages) {
        return Ok(out);
    }
    for (path, name, kind) in temp_names::entries(root)? {
        if kind != Some(Kind::Folder) || (is_pack(&name) && manifest(&path).is_some()) {
            continue;
        }
        let row = temp_names::ALL.iter().find(|r| r.of(&name).is_some());
        let why = match row {
            Some(r) if *r == BACKEND_STAGING => {
                let of = r.of(&name).unwrap_or_default();
                if temp_names::is_held(root, r, of) {
                    continue;
                }
                r.what
            }
            Some(r) => r.what,
            None if is_pack(&name) => "an OCR backend pack without a pack.json that reads",
            None => "not one of Bunko's names",
        };
        out.push(Kept {
            size: temp_names::size(&path),
            path,
            why: why.into(),
        });
    }
    Ok(out)
}

/// Delete `path`, which [`kept`] lists, because the owner asked for it by name; not while
/// an update of one of `storages` may still need it. Returns the bytes that are gone.
pub fn delete_kept(root: &Path, storages: &[PathBuf], path: &Path) -> Result<u64, String> {
    use bunko_update::auto::Marker;
    let unsettled = |s: &PathBuf| Marker::path(s).try_exists().unwrap_or(true);
    if let Some(s) = storages.iter().find(|s| unsettled(s)) {
        return Err(format!("an update of {} is not settled", s.display()));
    }
    let _lock = temp_names::try_lock(&root.join(LOCK_FILE)).map_err(|e| e.to_string())?;
    let all = kept(root, storages).map_err(|e| format!("{}: {e}", root.display()))?;
    if !all.iter().any(|k| k.path == path) {
        return Err("it is not one of the folders that were kept".into());
    }
    Ok(temp_names::delete_folder(path))
}

/// At the start of either role, before anything opens a pack: honour a legacy record of an
/// older 0.8 (see the module docs), unless OCR on this machine was turned on again since
/// (`local_on`: that removal is called off and the packs stay, as that release did); and
/// put a pack back that a stopped install had moved out of the way. Returns the packs
/// removed. What takes longer is [`sweep`]'s.
pub fn at_start(root: &Path, local_on: bool, storages: &[PathBuf]) -> Vec<String> {
    let mut removed = Vec::new();
    let old = BACKEND_OLD.leftovers(root).unwrap_or_default();
    let recorded = root.join(PENDING_FILE).exists();
    if (!recorded && old.is_empty()) || !is_managed(root, storages) {
        return removed;
    }
    let _lock = match temp_names::try_lock(&root.join(LOCK_FILE)) {
        Ok(lock) => lock,
        Err(e) => {
            info!("{}: {e}; looked at again at the next start", root.display());
            return removed;
        }
    };
    if recorded {
        removed = honour_record(root, local_on);
    }
    for l in old {
        let dest = root.join(&l.of);
        // No pack of that name, and the old one is whole: an install was stopped between
        // its two renames.
        let free =
            std::fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
        if !free || removed.contains(&l.of) || !is_whole(&l.path) {
            continue;
        }
        match std::fs::rename(&l.path, &dest) {
            Ok(()) => warn!(
                "Put the OCR backend pack {} back: an install that was stopped had moved it away",
                l.of
            ),
            Err(e) => say_once::warn(&l.path, "put back", &e, "it stays there"),
        }
    }
    removed
}

fn honour_record(root: &Path, local_on: bool) -> Vec<String> {
    let mut removed = Vec::new();
    let wanted = match pending(root) {
        Ok(wanted) => wanted,
        Err(e) => {
            let record = root.join(PENDING_FILE);
            say_once::warn(&record, "read", &e, "nothing it may name is removed");
            return removed;
        }
    };
    let mut left = Vec::new();
    if local_on {
        info!(
            "OCR on this machine is on: the OCR backend pack(s) {} recorded for removal stay",
            wanted.join(", ")
        );
    } else {
        for name in wanted {
            let dir = root.join(&name);
            if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            match temp_names::remove_folder(root, &dir) {
                Ok(_) => {
                    info!(
                        "Removed the OCR backend pack {} (asked for before this start)",
                        dir.display()
                    );
                    removed.push(name);
                }
                Err(e) => {
                    warn!(
                        "Could not remove the OCR backend pack {} ({e}); trying again at the next start",
                        dir.display()
                    );
                    left.push(name);
                }
            }
        }
    }
    if let Err(e) = write_pending(root, &left) {
        warn!(
            "could not update {}: {e}",
            root.join(PENDING_FILE).display()
        );
    }
    removed
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bunko_core::temp_names::{Attempt, BACKEND_PREVIOUS, fresh_id};

    /// A pack as `install-ocr` leaves it (a pack.json the lookup reads, a library).
    pub(crate) fn pack(root: &Path, name: &str, variant: &str) -> PathBuf {
        let dir = root.join(name);
        let library = vec![0u8; 1000];
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/libtorch.so"), &library).unwrap();
        let man = serde_json::json!({
            "format": bunko_update::backend::PACK_FORMAT,
            "name": name,
            "variant": variant,
            "torch": "2.13.0",
            "target": bunko_update::TARGET,
            "os": "linux",
            "arch": "x86_64",
            "abi": 1,
            "library": "lib/libtorch.so",
            "bunko_version": bunko_core::VERSION,
            "lib_dir": "lib",
            "files": [{
                "path": "lib/libtorch.so",
                "size": library.len(),
                "sha256": sha256_file(&dir.join("lib/libtorch.so")).unwrap().0,
            }],
        });
        std::fs::write(
            dir.join(bunko_update::backend::PACK_JSON),
            serde_json::to_vec(&man).unwrap(),
        )
        .unwrap();
        assert!(
            manifest(&dir).is_some(),
            "the fixture reads as a pack: {:?}",
            std::fs::read_to_string(dir.join(bunko_update::backend::PACK_JSON))
        );
        dir
    }

    const TORCH: &str = "torch-cpu-2.13.0";

    /// What is in `root`, but not the lock file.
    fn names(root: &Path) -> Vec<String> {
        let all = temp_names::entries(root).unwrap();
        let names = all.into_iter().map(|(_, n, _)| n);
        names.filter(|n| n != LOCK_FILE).collect()
    }

    fn installed(root: &Path) -> Vec<String> {
        bunko_update::backend::installed(root)
            .into_iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    /// `<tmp>/backends`, the backends folder of the storage `<tmp>`.
    fn own(tmp: &tempfile::TempDir) -> (PathBuf, Vec<PathBuf>) {
        let root = tmp.path().join("backends");
        std::fs::create_dir_all(&root).unwrap();
        (root, vec![tmp.path().to_path_buf()])
    }

    fn days(n: u64) -> SystemTime {
        SystemTime::now() + DAY * n as u32
    }

    /// Every file under `dir` with its bytes.
    fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let all = temp_names::files(dir).unwrap();
        all.into_iter()
            .filter(|(p, _)| p.file_name().unwrap() != LOCK_FILE)
            .map(|(p, m)| {
                let bytes = if m.is_file() {
                    std::fs::read(&p).unwrap()
                } else {
                    Vec::new()
                };
                (p, bytes)
            })
            .collect()
    }

    /// Every pack goes at once and leaves nothing behind.
    #[test]
    fn packs_go_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        pack(root, "torch-rocm7.1-2.13.0", "rocm7.1");
        pack(root, "vulkan-0.8.0", "vulkan");
        let size = temp_names::size(root);
        let r = remove_installed(root, &[]);
        assert_eq!(r.removed.len(), 2, "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(r.freed, size);
        assert!(installed(root).is_empty());
        assert!(names(root).is_empty(), "{:?}", names(root));
    }

    /// A record an older 0.8 left (a pack it had loaded when it was removed): the next
    /// start with OCR on this machine still off removes that pack, record included; the
    /// other packs stay.
    #[test]
    fn a_legacy_record_is_honoured_at_the_next_start() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        pack(&root, "torch-rocm7.1-2.13.0", "rocm7.1");
        pack(&root, "vulkan-0.8.0", "vulkan");
        write_pending(&root, &["torch-rocm7.1-2.13.0".into()]).unwrap();
        assert_eq!(at_start(&root, false, &storages), ["torch-rocm7.1-2.13.0"]);
        assert_eq!(installed(&root), ["vulkan-0.8.0"]);
        assert_eq!(names(&root), ["vulkan-0.8.0"], "no record, no trash");
    }

    /// Turned on again before that start, OCR on this machine keeps the pack (as that
    /// release did), and the record goes.
    #[test]
    fn a_legacy_record_is_called_off_when_ocr_is_on() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        let torch = pack(&root, "torch-cu130-2.13.0", "cu130");
        write_pending(&root, &["torch-cu130-2.13.0".into()]).unwrap();
        assert_eq!(at_start(&root, true, &storages), Vec::<String>::new());
        assert_eq!(installed(&root), ["torch-cu130-2.13.0"]);
        assert!(torch.join("lib/libtorch.so").is_file());
        assert!(pending(&root).unwrap().is_empty());
        // Turned off again, then the server restarts: the pack stays.
        assert!(at_start(&root, false, &storages).is_empty());
        assert_eq!(installed(&root), ["torch-cu130-2.13.0"]);
    }

    /// A pack that cannot be taken out of place (here: a folder that refuses changes)
    /// is left whole and still installed, never half deleted, and nothing counts as freed.
    #[cfg(unix)]
    #[test]
    fn a_failed_removal_never_leaves_a_broken_pack() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let torch = pack(root, TORCH, "cpu");
        std::fs::write(root.join(LOCK_FILE), b"").unwrap();
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::write(root.join("probe"), b"").is_ok();
        let r = remove_installed(root, &[]);
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            return; // Running as root: permissions refuse nothing.
        }
        assert_eq!(r.failed.len(), 1, "{r:?}");
        assert!(r.removed.is_empty());
        assert_eq!(r.freed, 0);
        assert_eq!(installed(root), [TORCH]);
        assert!(torch.join("lib/libtorch.so").is_file(), "whole");
    }

    /// A Remove or a sweep whose deletion was stopped right after its rename, of anything
    /// they rename, is finished by the next Remove and by the next start. Only what is
    /// gone counts as freed.
    #[cfg(unix)]
    #[test]
    fn a_stopped_deletion_is_finished_by_the_next() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        for what in [
            TORCH,
            ".download",
            ".staging-cpu",
            ".old-vulkan-0.8.0",
            ".failed-torch-cu130-2.13.0",
        ] {
            for by_remove in [true, false] {
                let rest = root.join(BACKEND_REMOVING.name(&format!("{what}-4711-0")));
                std::fs::create_dir_all(rest.join("lib")).unwrap();
                std::fs::write(rest.join("lib/libtorch.so"), b"0123456789").unwrap();
                assert_eq!(installed(&root), Vec::<String>::new());
                let freed = if by_remove {
                    remove_installed(&root, &storages).freed
                } else {
                    sweep(
                        &root,
                        When::Start { ocr_on: true },
                        &storages,
                        SystemTime::now(),
                    )
                };
                assert_eq!(freed, 10, "{what}");
                assert_eq!(names(&root), Vec::<String>::new(), "{what}");
            }
        }
        // A file that cannot be deleted yet (on Windows: one in use).
        let torch = pack(&root, TORCH, "cpu");
        std::fs::set_permissions(torch.join("lib"), std::fs::Permissions::from_mode(0o555))
            .unwrap();
        if std::fs::write(torch.join("lib/probe"), b"").is_ok() {
            return; // Running as root.
        }
        let r = remove_installed(&root, &storages);
        assert_eq!(r.removed, [TORCH], "no pack any more");
        assert!(r.freed < 1000, "the library is still there: {r:?}");
        let rest = root.join(&names(&root)[0]);
        std::fs::set_permissions(rest.join("lib"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(remove_installed(&root, &storages).freed >= 1000);
        assert_eq!(names(&root), Vec::<String>::new());
    }

    /// A record naming anything but a pack directory is ignored, and one that does not
    /// read stays as it is.
    #[test]
    fn the_record_names_only_packs() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::create_dir_all(root.join("torch-notes")).unwrap();
        let record = root.join(PENDING_FILE);
        std::fs::write(
            &record,
            r#"{"packs": ["../models", "models", "torch-notes", "torch-x/../../y"]}"#,
        )
        .unwrap();
        assert!(pending(&root).unwrap().is_empty());
        at_start(&root, false, &storages);
        assert_eq!(names(&root), ["models", "torch-notes"]);
        std::fs::write(&record, b"{").unwrap();
        at_start(&root, false, &storages);
        assert_eq!(std::fs::read(&record).unwrap(), b"{");
    }

    /// What stopped installs, updates and rollbacks leave, `n`-th time; the attempt of an
    /// unfinished install.
    fn leftovers(root: &Path) {
        let staging = format!(".staging-cpu-{}", fresh_id());
        for (name, of) in [
            (staging.as_str(), "cpu"),
            (".staging-cu130", "cu130"),
            (".old-torch-cpu-2.13.0", "cpu"),
            (".failed-torch-rocm7.1-2.13.0", "rocm7.1"),
        ] {
            pack(root, name, of);
        }
        // Stopped while it was unpacked: a file is there in part.
        std::fs::write(root.join(&staging).join("lib/libtorch.so"), b"0").unwrap();
        std::fs::create_dir_all(root.join(".download")).unwrap();
        for f in [
            "mokuro-bunko-backend-0.8.0-beta.3-linux-x64-cu130.tar.zst.001",
            "mokuro-bunko-backend-0.8.0-beta.3-linux-x64-cu130.tar.zst.002.part",
            "nvidia_cudnn_cu13-9.20.0.48-py3-none-manylinux_2_27_x86_64.whl",
        ] {
            std::fs::write(root.join(".download").join(f), b"0123456789").unwrap();
        }
    }

    /// What a stopped install or update left goes, at a start and with a Remove, and is
    /// counted; with OCR on, the download an install goes on from stays. As often as it
    /// happens, nothing adds up.
    #[test]
    fn leftovers_go_and_are_counted() {
        for rounds in [2, 6] {
            let tmp = tempfile::tempdir().unwrap();
            let (root, storages) = own(&tmp);
            pack(&root, TORCH, "cpu");
            let at = |when, n| sweep(&root, when, &storages, days(n));
            let on = When::Start { ocr_on: true };
            let off = When::Start { ocr_on: false };
            for _ in 0..rounds {
                leftovers(&root);
                let size = temp_names::size(&root);
                // Nobody writes to the packs that were replaced or rolled back; a staging
                // or a download just written may be another program's.
                let mut freed = at(off, 0);
                let there = names(&root);
                assert_eq!(there.len(), 4, "{there:?}");
                assert_eq!(there[0], ".download");
                assert!(there[1].starts_with(".staging-") && there[2].starts_with(".staging-"));
                freed += at(on, 2);
                assert_eq!(names(&root), [".download", TORCH]);
                assert_eq!(freed, size - temp_names::size(&root));
                assert_eq!(at(off, 2), 30);
                assert_eq!(names(&root), [TORCH]);
            }
            leftovers(&root);
            let size = temp_names::size(&root);
            let r = remove_installed(&root, &storages);
            assert_eq!(r.freed, size);
            assert_eq!(names(&root), Vec::<String>::new());
            assert_eq!(r.kept, []);
        }
    }

    /// The pack an update keeps for a rollback is nobody else's to delete, whatever asks
    /// and whatever other pack is there: it is reported.
    #[test]
    fn a_pack_kept_for_a_rollback_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        pack(&root, TORCH, "cpu");
        let prev = pack(&root, &BACKEND_PREVIOUS.name(TORCH), "cpu");
        let before = contents(&prev);
        for ocr_on in [true, false] {
            at_start(&root, ocr_on, &storages);
            sweep(&root, When::Start { ocr_on }, &storages, days(90));
        }
        let r = remove_installed(&root, &storages);
        assert_eq!(contents(&prev), before);
        assert_eq!(r.kept.len(), 1);
        assert_eq!(r.kept[0].path, prev);
        assert!(r.kept[0].size > 1000 && r.kept[0].why.contains("an update replaced"));
        // Until the owner asks for it by name.
        let delete = |path: &Path| delete_kept(&root, &storages, path);
        assert!(delete(&root.join("nothing")).is_err());
        // and not while an update may need it
        let marker = bunko_update::auto::Marker::path(&storages[0]);
        std::fs::write(&marker, b"{").unwrap();
        assert!(delete(&prev).unwrap_err().contains("not settled"));
        assert_eq!(contents(&prev), before);
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(delete(&prev).unwrap(), r.kept[0].size);
        assert_eq!(names(&root), Vec::<String>::new());
    }

    /// The only pack that works, moved away by an install that was then stopped, is put
    /// back; one whose files are not all there is not.
    #[test]
    fn the_only_pack_is_put_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        let old = pack(&root, &BACKEND_OLD.name(TORCH), "cpu");
        at_start(&root, true, &storages);
        assert_eq!(installed(&root), [TORCH]);
        assert_eq!(names(&root), [TORCH]);
        // Next to an installed one it is of no use; next to a broken one it stays.
        pack(&root, &BACKEND_OLD.name(TORCH), "cpu");
        let library = root.join(TORCH).join("lib/libtorch.so");
        std::fs::remove_file(&library).unwrap();
        at_start(&root, true, &storages);
        sweep(&root, When::Start { ocr_on: true }, &storages, days(2));
        assert!(old.join("lib/libtorch.so").is_file());
        std::fs::remove_dir_all(root.join(TORCH)).unwrap();
        std::fs::write(old.join("lib/libtorch.so"), b"half").unwrap();
        at_start(&root, true, &storages);
        assert_eq!(names(&root), [BACKEND_OLD.name(TORCH)]);
    }

    /// Whatever is not proven Bunko's stays byte for byte, whatever asks, and is reported:
    /// near misses of its names, its names around somebody's files or a changed one, a
    /// pack without its pack.json, links.
    #[test]
    fn what_is_not_proven_ours_stays_and_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        let folders = [
            "photos",
            "torch-notes",
            "vulkan-1-backup",
            "vulkan-0.8.0",
            ".removing-torch-notes",
            ".removing-torch-notes-1-2",
            ".failed-torch-notes",
            ".failed-torch-cpu-2.13.0",
            ".old-vulkan-notes",
            ".staging-photos",
            ".staging-rocm7.1",
            ".download",
        ];
        for f in folders {
            std::fs::create_dir_all(root.join(f).join("lib")).unwrap();
            std::fs::write(root.join(f).join("lib/personal.txt"), f).unwrap();
        }
        // Real leftovers with one file more, or with other bytes of the same length.
        pack(&root, ".staging-cpu", "cpu");
        std::fs::write(root.join(".staging-cpu/notes.txt"), b"mine").unwrap();
        pack(&root, ".failed-torch-cu130-2.13.0", "cu130");
        std::fs::write(
            root.join(".failed-torch-cu130-2.13.0/lib/libtorch.so"),
            vec![1u8; 1000],
        )
        .unwrap();
        let mut kept_ones: Vec<String> = folders.iter().map(|f| f.to_string()).collect();
        kept_ones.extend([".staging-cpu".into(), ".failed-torch-cu130-2.13.0".into()]);
        kept_ones.sort();
        std::fs::write(root.join(".removing-vulkan-0.8.0-1-2"), b"a file").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("photos"), root.join(".staging-cu130")).unwrap();
        let before = contents(&root);
        for ocr_on in [true, false] {
            at_start(&root, ocr_on, &storages);
            assert_eq!(sweep(&root, When::Start { ocr_on }, &storages, days(90)), 0);
        }
        let r = remove_installed(&root, &storages);
        assert_eq!(contents(&root), before);
        assert_eq!((r.freed, r.removed.len()), (0, 0));
        let named: Vec<String> = r
            .kept
            .iter()
            .map(|k| k.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(named, kept_ones);
    }

    /// In a folder the owner chose and no install ran in, nothing is even looked at.
    #[test]
    fn a_folder_no_install_ran_in_is_left() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("chosen");
        std::fs::create_dir_all(&root).unwrap();
        leftovers(&root);
        std::fs::create_dir_all(root.join(BACKEND_REMOVING.name("torch-cpu-2.13.0-1-2"))).unwrap();
        write_pending(&root, &[TORCH.into()]).unwrap();
        let there = names(&root);
        let storages = [tmp.path().to_path_buf()];
        for ocr_on in [true, false] {
            at_start(&root, ocr_on, &storages);
            sweep(&root, When::Start { ocr_on }, &storages, days(90));
        }
        let r = remove_installed(&root, &storages);
        assert_eq!(r, Removal::default());
        assert_eq!(names(&root), there);
        assert!(!root.join(LOCK_FILE).exists());
        // An install did run in it: the same as in a storage's own folder.
        std::fs::write(root.join(LOCK_FILE), b"").unwrap();
        at_start(&root, false, &storages);
        sweep(&root, When::Start { ocr_on: false }, &storages, days(90));
        assert_eq!(names(&root), [TORCH], "put back: it had no successor");
    }

    /// While an install holds the folder, neither a sweep nor a Remove changes it. A pack
    /// made ready for a switch is held without that lock.
    #[test]
    fn a_running_install_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        pack(&root, TORCH, "cpu");
        leftovers(&root);
        write_pending(&root, &[TORCH.into()]).unwrap();
        let lock = temp_names::try_lock(&root.join(LOCK_FILE)).unwrap();
        let there = names(&root);
        at_start(&root, false, &storages);
        assert_eq!(sweep(&root, When::Remove, &storages, days(90)), 0);
        let r = remove_installed(&root, &storages);
        assert_eq!(r.failed.len(), 1);
        assert!(r.failed[0].1.contains("an OCR install is running"), "{r:?}");
        assert_eq!(names(&root), there);
        drop(lock);
        std::fs::remove_file(root.join(PENDING_FILE)).unwrap();
        let ready = Attempt::new(&root, &BACKEND_STAGING, "vulkan").unwrap();
        let staging = pack(&root, &BACKEND_STAGING.name(&ready.of), "vulkan");
        let r = remove_installed(&root, &storages);
        assert!(staging.join("lib/libtorch.so").is_file());
        assert_eq!((r.removed.len(), r.kept.len()), (1, 0));
        ready.leave();
        remove_installed(&root, &storages);
        assert!(!staging.exists());
    }

    const ROOT_ENV: &str = "BUNKO_TEST_KILLED_INSTALL";

    /// The process [`an_install_that_is_killed_is_cleaned_up`] kills.
    #[test]
    #[ignore = "run by an_install_that_is_killed_is_cleaned_up"]
    fn an_install_to_kill() {
        let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
        let attempt = Attempt::new(&root, &BACKEND_STAGING, "cpu").unwrap();
        pack(&root, &BACKEND_STAGING.name(&attempt.of), "cpu");
        println!("\nready");
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    /// A process that is killed gives its attempt up: what it had made ready is left alone
    /// as long as it runs, whatever its age, and goes after that.
    #[test]
    fn an_install_that_is_killed_is_cleaned_up() {
        use std::io::BufRead;
        use std::process::Stdio;
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        let name = "pack_removal::tests::an_install_to_kill";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--ignored", "--nocapture"])
            .env(ROOT_ENV, &root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|l| l.unwrap() == "ready"));
        let on = When::Start { ocr_on: true };
        assert_eq!(sweep(&root, on, &storages, days(90)), 0, "it runs");
        assert_eq!(names(&root).len(), 2, "the folder and its lock");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(sweep(&root, on, &storages, days(2)) > 1000);
        assert_eq!(names(&root), Vec::<String>::new());
    }

    /// A download that is still written to is not old, whatever the folder's own time.
    #[test]
    fn a_download_that_goes_on_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, storages) = own(&tmp);
        leftovers(&root);
        let part = "mokuro-bunko-backend-0.8.0-beta.3-linux-x64-cu130.tar.zst.002.part";
        let file = std::fs::File::options()
            .append(true)
            .open(root.join(".download").join(part))
            .unwrap();
        file.set_modified(days(2)).unwrap();
        drop(file); // (Windows moves no folder with an open file in it.)
        let off = When::Start { ocr_on: false };
        sweep(&root, off, &storages, days(2));
        assert!(root.join(".download").join(part).is_file());
        sweep(&root, off, &storages, days(4));
        assert!(!root.join(".download").exists());
    }

    #[test]
    fn the_names_of_downloads() {
        for good in [
            "mokuro-bunko-backend-0.8.0-windows-cpu.tar.zst",
            "mokuro-bunko-backend-0.8.0-beta.4-linux-x64-rocm7.1.tar.zst.012",
            "nvidia_cuda_runtime-13.0.96-py3-none-win_amd64.whl.part",
        ] {
            assert!(is_download(good), "{good}");
        }
        for (target, version) in [
            ("x86_64-unknown-linux-gnu", "0.8.0"),
            ("aarch64-apple-darwin", "0.8.0-beta.4"),
        ] {
            let made = crate::cmd::install_ocr::pack_file_name(target, "cpu", version);
            assert!(is_download(&made), "{made}");
        }
        for bad in [
            "photos.whl",
            "my.tar.zst",
            "nvidia_notes.whl",
            "mokuro-bunko-backend-notes.tar.zst",
            "mokuro-bunko-backend-0.8.0-linux-x64-photos.tar.zst",
            "notes.part",
        ] {
            assert!(!is_download(bad), "{bad}");
        }
    }
}
