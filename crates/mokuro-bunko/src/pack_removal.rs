//! Removing the installed OCR backend packs (This server's Remove) without ever leaving
//! one half deleted.
//!
//! * A pack goes in two steps: one rename takes it out of the packs' names
//!   (`<backends>/.removing-<name>-<n>`, which no pack lookup reads), then the directory
//!   is deleted. A pack is therefore installed whole or not at all: a deletion that
//!   fails partway leaves only that trash, which the next start removes
//!   ([`at_start`]). A rename that fails leaves the pack as it was.
//! * The server never loads a pack itself: its OCR runs in its worker process, and the
//!   removal runs once that is gone (`server_machine`). So every pack goes at once, on
//!   every system.
//! * What an install, an update or a rollback leaves in the backends folder when it is
//!   stopped halfway goes by [`sweep`], at each start and with a Remove.
//! * An older 0.8 server, which loaded the packs itself, put off the removal of a pack
//!   it had loaded (Windows) to its next start, in `<backends>/.remove-at-start.json`.
//!   [`at_start`] still honours such a record.

use bunko_core::temp_names::{self, Leftover, TempName};
use bunko_update::auto::Marker;
use bunko_update::backend::{PACK_JSON, PackManifest};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

/// The packs an older 0.8 server left to remove at the next start.
pub const PENDING_FILE: &str = ".remove-at-start.json";
/// What a pack is renamed to before it is deleted.
const TRASH: TempName = temp_names::BACKEND_REMOVING;
/// How old at a start a pack folder without its `pack.json` (somebody's copy under way?)
/// or an unfinished install (another program's?) must be to be a leftover.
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
    /// Bytes the removed packs, and the leftovers swept with them, took.
    pub freed: u64,
    /// Folders in the backends folder that are none of this program's: left as they are.
    pub unknown: Vec<String>,
}

/// A pack directory name this module may act on (`torch-*`, `vulkan-*`, nothing else).
fn pack_name(name: &str) -> bool {
    (name.starts_with("torch-") || name.starts_with("vulkan-"))
        && !name.contains(['/', '\\'])
        && name != "."
        && name != ".."
}

/// The packs a legacy record names.
fn pending(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join(PENDING_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<Pending>(&t).ok())
        .map(|p| p.packs.into_iter().filter(|n| pack_name(n)).collect())
        .unwrap_or_default()
}

fn write_pending(root: &Path, packs: &[String]) -> std::io::Result<()> {
    let path = root.join(PENDING_FILE);
    if packs.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = root.join(format!("{PENDING_FILE}.tmp"));
    let body = serde_json::to_string_pretty(&Pending {
        packs: packs.to_vec(),
    })
    .unwrap_or_default();
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, &path)
}

/// A fresh trash name beside the packs for `name`.
fn trash_for(root: &Path, name: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = root.join(TRASH.name(&format!("{name}-{}-{n}", std::process::id())));
        if !p.exists() {
            return p;
        }
    }
}

/// Take `dir` out of the installed packs with one rename, then delete it. Err: the
/// rename failed and the pack is as it was. A deletion that fails after the rename is
/// only logged: the trash goes at the next start.
pub fn remove_dir(root: &Path, dir: &Path, name: &str) -> std::io::Result<()> {
    let trash = trash_for(root, name);
    std::fs::rename(dir, &trash)?;
    if let Err(e) = std::fs::remove_dir_all(&trash) {
        warn!(
            "OCR backend pack {name}: removed, but not all of its files could be deleted yet ({e}); {} goes at the next start",
            trash.display()
        );
    }
    Ok(())
}

/// Remove every pack installed under `root` (the packs [`bunko_update::backend::installed`]
/// lists), and what installs and updates left there ([`sweep`]). `size` measures a
/// folder before it goes; `storages`: see [`sweep`].
pub fn remove_installed(root: &Path, size: impl Fn(&Path) -> u64, storages: &[PathBuf]) -> Removal {
    let mut out = Removal::default();
    for (dir, man) in bunko_update::backend::installed(root) {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| man.name.clone());
        if !pack_name(&name) {
            continue;
        }
        let bytes = size(&dir);
        match remove_dir(root, &dir, &name) {
            Ok(()) => {
                info!("Removed the OCR backend pack {}", dir.display());
                out.freed += bytes;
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
    let swept = sweep(root, When::Remove, storages, &size, SystemTime::now());
    out.freed += swept.freed;
    out.unknown = swept.unknown;
    out
}

/// What asks for a [`sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// A start, before OCR opens a pack. `ocr_on`: this machine reads OCR, so what an
    /// interrupted install has downloaded and unpacked stays: it goes on from there.
    Start { ocr_on: bool },
    /// The owner removes OCR from this machine and wants the space.
    Remove,
}

/// What a [`sweep`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Swept {
    pub freed: u64,
    /// Packs put back in place: a stopped install or update had moved the only one that
    /// works out of the way.
    pub restored: Vec<String>,
    /// Folders left as they are: not known, or not to be told from somebody's own.
    pub unknown: Vec<String>,
}

/// Delete what installs, updates and rollbacks that were stopped halfway left in the
/// backends folder `root`:
///
/// * always: a rolled-back update's pack (`.failed-*`), the pack an install or an update
///   replaced (`.old-*`, `.prev-*`) and a pack a deletion took half of;
/// * when no install goes on from it ([`When`]): the download and the unpacked pack of
///   an unfinished install (`.download`, `.staging-*`).
///
/// A replaced pack goes only when it is of no use. The one an update marker names is
/// kept (`storages`: every storage on this machine with one, [`crate::ocr_target`]), and
/// so is one that works in this release while no installed pack of its variant does: a
/// start puts it back. Installed packs are never touched, and neither is a folder that
/// is not known for one of these: those are named in [`Swept::unknown`]. Nothing is done
/// while an install holds the folder's lock.
pub fn sweep(
    root: &Path,
    when: When,
    storages: &[PathBuf],
    size: &dyn Fn(&Path) -> u64,
    now: SystemTime,
) -> Swept {
    let mut out = Swept::default();
    // A folder the owner chose (`MOKURO_BACKENDS_DIR`) may hold anything: without the lock
    // file no install ever ran in it, and nothing there is a leftover.
    let ours = storages.iter().any(|s| s.join("backends") == root);
    if !ours && !root.join(crate::cmd::install_ocr::LOCK_FILE).is_file() {
        return out;
    }
    // Looked at first: no lock file appears where there is nothing to do.
    if !has_leftovers(root) {
        return out;
    }
    let Some(_lock) = crate::cmd::install_ocr::try_lock_installs(root) else {
        info!(
            "An OCR install into {} is running: what earlier ones left there waits for the next start",
            root.display()
        );
        return out;
    };
    let mut delete = |path: &Path, name: &str, what: &str| {
        let bytes = size(path);
        match remove_dir(root, path, name) {
            Ok(()) => {
                info!("Deleted {} ({what})", path.display());
                out.freed += bytes;
            }
            Err(e) => warn!("could not delete {} yet: {e}", path.display()),
        }
    };
    let mut rows = vec![temp_names::BACKEND_FAILED];
    if when == When::Remove || when == (When::Start { ocr_on: false }) {
        rows.extend([temp_names::BACKEND_DOWNLOAD, temp_names::BACKEND_STAGING]);
    }
    for row in rows {
        for l in row.leftovers(root, now) {
            if row == temp_names::BACKEND_FAILED {
                if !pack_name(&l.of) {
                    continue;
                }
            } else if when != When::Remove && !untouched_for_a_day(&l.path, now) {
                // Another program's update may have its pack ready here, without the
                // lock, until it switches: only an old one is left over.
                continue;
            }
            delete(&l.path, &plain_name(&l.path), row.what);
        }
    }
    // Before the replaced packs: one may go back under the name of a half-deleted one.
    for (path, name) in folders(root) {
        let half = half_pack(&path, &name) && ours;
        if half && (when == When::Remove || untouched_for_a_day(&path, now)) {
            delete(
                &path,
                &name,
                "an OCR backend pack that was only partly there",
            );
        } else if !half && !known(&path, &name) {
            out.unknown.push(name);
        }
    }
    let pending = pending_previous(storages);
    for row in [temp_names::BACKEND_PREVIOUS, temp_names::BACKEND_OLD] {
        for l in row.leftovers(root, now) {
            let named = row == temp_names::BACKEND_PREVIOUS
                && pending.as_ref().is_none_or(|p| p.contains(&l.of));
            if named || !pack_name(&l.of) {
                continue;
            }
            match replaced(root, &l, when) {
                Replaced::Useless => delete(&l.path, &l.of, row.what),
                Replaced::PutBack => match std::fs::rename(&l.path, root.join(&l.of)) {
                    Ok(()) => {
                        warn!(
                            "Put the OCR backend pack {} back: an install or an update that was stopped had moved it away",
                            l.of
                        );
                        out.restored.push(l.of);
                    }
                    Err(e) => warn!("could not put {} back: {e}", l.path.display()),
                },
                Replaced::Keep => out.unknown.push(plain_name(&l.path)),
            }
        }
    }
    for name in &out.unknown {
        info!(
            "{} is not known to this release: left as it is",
            root.join(name).display()
        );
    }
    out
}

fn untouched_for_a_day(path: &Path, now: SystemTime) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| temp_names::older_than(&m, DAY, now))
}

/// The folders (no links) in `root` with their names, sorted.
fn folders(root: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| (e.path(), e.file_name().to_string_lossy().into_owned()))
        .collect();
    out.sort();
    out
}

fn plain_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Anything in `root` a [`sweep`] would look at twice.
fn has_leftovers(root: &Path) -> bool {
    folders(root)
        .iter()
        .any(|(p, n)| n.starts_with('.') || !known(p, n))
}

/// A pack with a `pack.json` this release reads, or a temporary folder of this program.
fn known(path: &Path, name: &str) -> bool {
    use temp_names::{BACKEND_DOWNLOAD, BACKEND_FAILED, BACKEND_OLD, BACKEND_PREVIOUS};
    let of_a_pack = [BACKEND_FAILED, BACKEND_OLD, BACKEND_PREVIOUS, TRASH];
    let of_an_install = [BACKEND_DOWNLOAD, temp_names::BACKEND_STAGING];
    of_a_pack.iter().any(|r| r.of(name).is_some_and(pack_name))
        || of_an_install.iter().any(|r| r.of(name).is_some())
        || (pack_name(name) && manifest(path).is_some())
}

fn manifest(pack: &Path) -> Option<PackManifest> {
    PackManifest::parse(&std::fs::read(pack.join(PACK_JSON)).ok()?).ok()
}

/// The rest of a pack whose deletion stopped halfway: a pack's name
/// (`torch-<variant>-<version>`, `vulkan-<version>`), no `pack.json`, and nothing in it
/// that is not in a pack. (A `pack.json` this release cannot read is another release's.)
fn half_pack(path: &Path, name: &str) -> bool {
    let version = match name.strip_prefix("torch-") {
        Some(rest) => rest.split_once('-').map(|(_, v)| v),
        None => name.strip_prefix("vulkan-"),
    };
    let named = version.is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()));
    let gone = std::fs::symlink_metadata(path.join(PACK_JSON))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    named
        && gone
        && entries.flatten().all(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n == "lib" || n == "licenses" || n.trim_start_matches("lib").starts_with("bunko_")
        })
}

/// The packs the pending updates of `storages` keep for a rollback. None: a marker is
/// there that does not read (it may be being written), so any may be.
fn pending_previous(storages: &[PathBuf]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for s in storages {
        match std::fs::read(Marker::path(s)) {
            Ok(bytes) => {
                let m: Marker = serde_json::from_slice(&bytes).ok()?;
                out.extend(m.prev_pack);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(out)
}

/// What becomes of a replaced pack no update marker names.
enum Replaced {
    Useless,
    PutBack,
    Keep,
}

fn replaced(root: &Path, kept: &Leftover, when: When) -> Replaced {
    if when == When::Remove {
        return Replaced::Useless;
    }
    let opens = |m: &PackManifest| {
        bunko_engines::torch::abi::release_opens_pack(&m.bunko_version, bunko_core::VERSION)
    };
    let Some(m) = manifest(&kept.path) else {
        // Half deleted; or another release's, which only that one can judge.
        return if kept.path.join(PACK_JSON).exists() {
            Replaced::Keep
        } else {
            Replaced::Useless
        };
    };
    let served = bunko_update::backend::installed(root)
        .iter()
        .any(|(_, i)| i.variant == m.variant && opens(i));
    if served || !opens(&m) {
        Replaced::Useless
    } else if root.join(&kept.of).exists() {
        Replaced::Keep
    } else {
        Replaced::PutBack
    }
}

/// At the start of the server: delete what an earlier removal left (trash), and the
/// packs a legacy record (an older 0.8's, see the module docs) names, unless OCR on this
/// machine was turned on again since (`local_on`: that removal is called off and the
/// packs stay, as that release did). Then [`sweep_at_start`]. Returns the packs removed.
pub fn at_start(root: &Path, local_on: bool, storages: &[PathBuf]) -> Vec<String> {
    let mut removed = Vec::new();
    let wanted = pending(root);
    if !wanted.is_empty() {
        let mut left = Vec::new();
        if local_on {
            info!(
                "OCR on this machine is on: the OCR backend pack(s) {} recorded for removal stay",
                wanted.join(", ")
            );
        } else {
            for name in wanted {
                let dir = root.join(&name);
                if !dir.exists() {
                    continue;
                }
                match remove_dir(root, &dir, &name) {
                    Ok(()) => {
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
    }
    sweep_at_start(root, local_on, storages);
    removed
}

/// At the start of either role, before anything opens a pack: delete what removals,
/// installs and updates left in the backends folder ([`sweep`]).
pub fn sweep_at_start(root: &Path, ocr_on: bool, storages: &[PathBuf]) {
    let now = SystemTime::now();
    TRASH.sweep(root, now, |of| !pack_name(of));
    let swept = sweep(
        root,
        When::Start { ocr_on },
        storages,
        &crate::server_machine::dir_size,
        now,
    );
    if swept.freed > 0 {
        info!(
            "Unfinished OCR installs and updates: {} freed in {}",
            crate::cmd::models::size(swept.freed),
            root.display()
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A pack as `install-ocr` leaves it (a pack.json the lookup reads, a library).
    pub(crate) fn pack(root: &Path, name: &str, variant: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/libtorch.so"), vec![0u8; 1000]).unwrap();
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
            "files": [],
        });
        std::fs::write(
            dir.join(bunko_update::backend::PACK_JSON),
            serde_json::to_vec(&man).unwrap(),
        )
        .unwrap();
        assert!(
            bunko_update::backend::installed(root)
                .iter()
                .any(|(p, _)| p == &dir),
            "the fixture reads as installed: {:?}",
            std::fs::read_to_string(dir.join(bunko_update::backend::PACK_JSON))
        );
        dir
    }

    fn names(root: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn installed(root: &Path) -> Vec<String> {
        bunko_update::backend::installed(root)
            .into_iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    /// Every pack goes at once and leaves nothing behind.
    #[test]
    fn packs_go_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        pack(root, "torch-rocm7.1-2.13.0", "rocm7.1");
        pack(root, "vulkan-0.8.0", "vulkan");
        let r = remove_installed(root, |_| 7, &[]);
        assert_eq!(r.removed.len(), 2, "{r:?}");
        assert!(r.failed.is_empty(), "{r:?}");
        assert_eq!(r.freed, 14);
        assert!(installed(root).is_empty());
        assert!(names(root).is_empty(), "{:?}", names(root));
    }

    /// A record an older 0.8 left (a pack it had loaded when it was removed): the next
    /// start with OCR on this machine still off removes that pack, record included; the
    /// other packs stay.
    #[test]
    fn a_legacy_record_is_honoured_at_the_next_start() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        pack(root, "torch-rocm7.1-2.13.0", "rocm7.1");
        pack(root, "vulkan-0.8.0", "vulkan");
        write_pending(root, &["torch-rocm7.1-2.13.0".into()]).unwrap();
        assert_eq!(at_start(root, false, &[]), ["torch-rocm7.1-2.13.0"]);
        assert_eq!(installed(root), ["vulkan-0.8.0"]);
        assert_eq!(names(root), ["vulkan-0.8.0"], "no record, no trash");
    }

    /// Turned on again before that start, OCR on this machine keeps the pack (as that
    /// release did), and the record goes.
    #[test]
    fn a_legacy_record_is_called_off_when_ocr_is_on() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let torch = pack(root, "torch-cu130-2.13.0", "cu130");
        write_pending(root, &["torch-cu130-2.13.0".into()]).unwrap();
        assert_eq!(at_start(root, true, &[]), Vec::<String>::new());
        assert_eq!(installed(root), ["torch-cu130-2.13.0"]);
        assert!(torch.join("lib/libtorch.so").is_file());
        assert!(pending(root).is_empty());
        // Turned off again, then the server restarts: the pack stays.
        assert!(at_start(root, false, &[]).is_empty());
        assert_eq!(installed(root), ["torch-cu130-2.13.0"]);
    }

    /// A pack that cannot be taken out of place (here: a folder that refuses changes)
    /// is left whole and still installed, never half deleted; a deletion that failed
    /// after the rename leaves only trash, which no lookup reads and the next start
    /// removes.
    #[cfg(unix)]
    #[test]
    fn a_failed_removal_never_leaves_a_broken_pack() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let torch = pack(root, "torch-cpu-2.13.0", "cpu");
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::write(root.join("probe"), b"").is_ok();
        let r = remove_installed(root, |_| 1, &[]);
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            return; // Running as root: permissions refuse nothing.
        }
        assert_eq!(r.failed.len(), 1, "{r:?}");
        assert!(r.removed.is_empty());
        assert_eq!(installed(root), ["torch-cpu-2.13.0"]);
        assert!(torch.join("lib/libtorch.so").is_file(), "whole");

        // Trash a deletion could not finish: not a pack, and gone at the next start.
        let trash = root.join(TRASH.name("torch-cuda-x-1-0"));
        std::fs::create_dir_all(trash.join("lib")).unwrap();
        std::fs::write(trash.join("lib/libtorch.so"), b"x").unwrap();
        assert_eq!(installed(root), ["torch-cpu-2.13.0"]);
        at_start(root, false, &[]);
        assert!(!trash.exists());
        assert_eq!(installed(root), ["torch-cpu-2.13.0"]);
    }

    /// A record naming anything but a pack directory is ignored.
    #[test]
    fn the_record_names_only_packs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("models")).unwrap();
        std::fs::write(
            root.join(PENDING_FILE),
            r#"{"packs": ["../models", "models", "torch-x/../../y"]}"#,
        )
        .unwrap();
        assert!(pending(root).is_empty());
        at_start(root, false, &[]);
        assert!(root.join("models").is_dir());
    }

    /// A folder of one 10-byte file.
    fn folder(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/x"), b"0123456789").unwrap();
        dir
    }

    /// What stopped installs, updates, rollbacks and removals leave.
    fn leftovers(root: &Path) {
        for n in [
            ".download",
            ".staging-cpu",
            ".prev-torch-cpu-1.0",
            ".old-torch-cpu-2.0",
            ".failed-torch-cpu-3.0",
            "torch-cpu-9.0",
        ] {
            folder(root, n);
        }
    }

    fn at(root: &Path, when: When, storages: &[PathBuf], after: Duration) -> Swept {
        let size = crate::server_machine::dir_size;
        sweep(root, when, storages, &size, SystemTime::now() + after)
    }

    /// Everything a stopped install or update left goes, at a start with OCR off and with
    /// a Remove, and is counted; with OCR on, what an install goes on from stays. As
    /// often as it happens, nothing adds up.
    #[test]
    fn leftovers_go_and_are_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().to_path_buf();
        let root = &storage.join("backends");
        std::fs::create_dir_all(root).unwrap();
        let here = std::slice::from_ref(&storage);
        for _ in 0..3 {
            leftovers(root);
            let r = at(root, When::Start { ocr_on: true }, here, DAY * 2);
            assert_eq!(r.freed, 40, "{r:?}");
            assert_eq!(names(root), [".download", ".install.lock", ".staging-cpu"]);

            leftovers(root);
            let r = at(root, When::Start { ocr_on: false }, here, DAY * 2);
            assert_eq!((r.freed, names(root).len()), (60, 1), "{r:?}");

            // The owner's Remove: the installed pack and all of these, in one number.
            leftovers(root);
            pack(root, "torch-cpu-2.13.0", "cpu");
            let r = remove_installed(root, |_| 1, here);
            assert_eq!(r.removed, ["torch-cpu-2.13.0"]);
            assert_eq!((r.freed, names(root).len()), (7, 1), "{r:?}");
        }
        // Without leftovers no lock file appears.
        std::fs::remove_file(root.join(".install.lock")).unwrap();
        pack(root, "torch-cpu-2.13.0", "cpu");
        at(root, When::Start { ocr_on: false }, here, DAY * 2);
        assert_eq!(names(root), ["torch-cpu-2.13.0"]);
    }

    /// A pack any installation on this machine still names stays through every sweep, and
    /// so do the models of this release.
    #[test]
    fn what_an_installation_names_survives_every_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        // The library, and a processor whose update may still be rolled back, share one
        // backends folder.
        let (library, processor) = (tmp.path().join("library"), tmp.path().join("processor"));
        let root = &library.join("backends");
        std::fs::create_dir_all(&processor).unwrap();
        for (name, variant) in [
            ("torch-cu130-2.13.0", "cu130"),
            ("torch-cpu-2.13.0", "cpu"),
            ("vulkan-0.8.0", "vulkan"),
        ] {
            pack(root, name, variant);
        }
        let kept = root.join(".prev-torch-cpu-2.13.0");
        std::fs::rename(pack(root, "torch-cpu-0.0.1", "cpu"), &kept).unwrap();
        let marker = Marker {
            kind: "binary".into(),
            from: "0.0.1".into(),
            to: bunko_core::VERSION.into(),
            at: "x".into(),
            pack: Some("torch-cpu-2.13.0".into()),
            prev_pack: Some("torch-cpu-2.13.0".into()),
            pack_root: Some(root.clone()),
            reason: None,
            checks: 0,
        };
        marker.write(&processor).unwrap();
        let model = library
            .join("models")
            .join(&bunko_ocr::models::Manifest::builtin().files[0].path);
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        std::fs::write(&model, b"x").unwrap();

        let storages = [library.clone(), processor.clone()];
        let every = |storages: &[PathBuf]| {
            for when in [
                When::Start { ocr_on: true },
                When::Start { ocr_on: false },
                When::Remove,
            ] {
                let r = at(root, when, storages, DAY * 400);
                assert!(r.restored.is_empty() && r.unknown.is_empty(), "{r:?}");
            }
            at_start(root, false, storages);
            crate::model_prune::at_start(&library);
            assert_eq!(installed(root).len(), 3);
            assert!(model.is_file());
        };
        every(&storages);
        assert!(kept.is_dir(), "named by the processor's update");
        // One that does not read may name any.
        std::fs::write(Marker::path(&processor), "{").unwrap();
        every(&storages);
        assert!(kept.is_dir());
        // The update is settled: only the kept pack goes.
        Marker::clear(&processor);
        every(&storages);
        assert!(!kept.exists());
    }

    /// The only pack that works, moved away by an install that was then stopped, is put
    /// back; a Remove deletes it.
    #[test]
    fn the_only_pack_is_put_back() {
        for (aside, name) in [
            (".old-torch-cpu-2.13.0", "torch-cpu-2.13.0"),
            (".prev-vulkan-0.8.0", "vulkan-0.8.0"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let variant = if name.starts_with("torch") {
                "cpu"
            } else {
                "vulkan"
            };
            std::fs::rename(pack(root, name, variant), root.join(aside)).unwrap();
            std::fs::write(root.join(".install.lock"), b"").unwrap();
            let r = at(root, When::Start { ocr_on: true }, &[], Duration::ZERO);
            assert_eq!((r.freed, r.restored), (0, vec![name.to_string()]));
            assert_eq!(installed(root), [name]);

            std::fs::rename(root.join(name), root.join(aside)).unwrap();
            let r = at(root, When::Remove, &[], Duration::ZERO);
            assert!(r.freed > 0 && r.restored.is_empty(), "{r:?}");
            assert!(installed(root).is_empty() && !root.join(aside).exists());
        }
    }

    /// Folders that are not known are named and left, whatever asks: somebody's own, a
    /// pack of a newer release, a pack-like folder in a place the owner chose, one being
    /// copied in just now, and a link.
    #[test]
    fn unknown_folders_are_named_and_left() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().to_path_buf();
        let root = &storage.join("backends");
        let here = std::slice::from_ref(&storage);
        folder(root, "torch-experiments");
        folder(root, "my-files");
        let mixed = folder(root, "torch-cpu-8.0");
        std::fs::write(mixed.join("notes.txt"), b"mine").unwrap();
        let newer = folder(root, "torch-cpu-99.0");
        std::fs::write(newer.join(PACK_JSON), r#"{"format": 99}"#).unwrap();
        folder(root, ".mine");
        let unknown = [
            ".mine",
            "my-files",
            "torch-cpu-8.0",
            "torch-cpu-99.0",
            "torch-experiments",
        ];
        for when in [When::Start { ocr_on: false }, When::Remove] {
            let r = at(root, when, here, DAY * 400);
            assert_eq!(
                (r.freed, r.unknown),
                (0, unknown.map(String::from).to_vec())
            );
        }
        assert_eq!(names(root).len(), 6, "with the lock file");

        // Half a pack: not at a start within a day, nor in a folder that is not a
        // storage's own.
        let half = folder(root, "torch-cpu-9.0");
        let start = When::Start { ocr_on: false };
        assert_eq!(at(root, start, here, DAY / 2).freed, 0);
        assert_eq!(at(root, start, &[], DAY * 400).freed, 0);
        assert!(half.is_dir());
        assert_eq!(at(root, start, here, DAY * 2).freed, 10);
        assert!(!half.exists());

        #[cfg(unix)]
        {
            let outside = folder(&storage, "outside");
            std::os::unix::fs::symlink(&outside, root.join(".failed-torch-cpu-3.0")).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("torch-cpu-9.0")).unwrap();
            assert_eq!(at(root, When::Remove, here, DAY * 400).freed, 0);
            assert!(outside.join("lib/x").is_file());
        }
    }

    /// Every file under `dir` with its bytes.
    fn contents(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() {
                out.extend(contents(&e.path()));
            } else {
                out.push((e.path(), std::fs::read(e.path()).unwrap()));
            }
        }
        out.sort();
        out
    }

    /// The names of the leftovers on what is not one: in a folder the owner chose and no
    /// install ran in, one level down, around something that is no pack, and as files.
    /// All stay byte for byte, whatever asks.
    #[test]
    fn the_same_names_elsewhere_are_left() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().join("storage");
        let root = &storage.join("backends");
        let chosen = &tmp.path().join("chosen");
        std::fs::create_dir_all(root).unwrap();
        leftovers(chosen);
        leftovers(&root.join("my-files"));
        for n in [
            ".failed-photos",
            ".old-photos",
            ".prev-photos",
            ".removing-x",
        ] {
            folder(root, n);
        }
        std::fs::write(root.join(".failed-torch-cpu-3.0"), b"a file").unwrap();
        std::fs::write(root.join(".staging-cpu"), b"a file").unwrap();
        let here = std::slice::from_ref(&storage);
        let before = (contents(&storage), contents(chosen));
        for when in [When::Start { ocr_on: false }, When::Remove] {
            assert_eq!(at(root, when, here, DAY * 400).freed, 0);
            assert_eq!(at(chosen, when, here, DAY * 400), Swept::default());
        }
        sweep_at_start(root, false, here);
        sweep_at_start(chosen, false, here);
        std::fs::remove_file(root.join(".install.lock")).unwrap();
        assert!(before == (contents(&storage), contents(chosen)));
    }

    /// An update of another program here that has its pack ready is not a leftover of a
    /// start with OCR off, until a day later.
    #[test]
    fn a_pack_made_ready_just_now_stays_at_a_start() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().to_path_buf();
        let root = &storage.join("backends");
        let here = std::slice::from_ref(&storage);
        folder(root, ".staging-cpu");
        folder(root, ".download");
        let start = When::Start { ocr_on: false };
        assert_eq!(at(root, start, here, DAY / 2).freed, 0);
        assert_eq!(at(root, start, here, DAY * 2).freed, 20);
    }

    /// While an install holds the folder, nothing in it is touched.
    #[test]
    fn a_running_install_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().to_path_buf();
        let root = &storage.join("backends");
        let here = std::slice::from_ref(&storage);
        std::fs::create_dir_all(root).unwrap();
        leftovers(root);
        let install = crate::cmd::install_ocr::try_lock_installs(root).unwrap();
        assert_eq!(at(root, When::Remove, here, DAY * 2), Swept::default());
        assert_eq!(names(root).len(), 7);
        drop(install);
        assert_eq!(at(root, When::Remove, here, DAY * 2).freed, 60);
    }
}
