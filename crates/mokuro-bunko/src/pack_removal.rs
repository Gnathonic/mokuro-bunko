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
//! * An older 0.8 server, which loaded the packs itself, put off the removal of a pack
//!   it had loaded (Windows) to its next start, in `<backends>/.remove-at-start.json`.
//!   [`at_start`] still honours such a record.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{info, warn};

/// The packs an older 0.8 server left to remove at the next start.
pub const PENDING_FILE: &str = ".remove-at-start.json";
/// What a pack is renamed to before it is deleted.
const TRASH_PREFIX: &str = ".removing-";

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
    /// Bytes the removed packs took.
    pub freed: u64,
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
        let p = root.join(format!("{TRASH_PREFIX}{name}-{}-{n}", std::process::id()));
        if !p.exists() {
            return p;
        }
    }
}

/// Take `dir` out of the installed packs with one rename, then delete it. Err: the
/// rename failed and the pack is as it was. A deletion that fails after the rename is
/// only logged: the trash goes at the next start.
fn remove_dir(root: &Path, dir: &Path, name: &str) -> std::io::Result<()> {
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
/// lists). `size` measures a pack before it goes.
pub fn remove_installed(root: &Path, size: impl Fn(&Path) -> u64) -> Removal {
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
    out
}

/// At the start of the server: delete what an earlier removal left (trash), and the
/// packs a legacy record (an older 0.8's, see the module docs) names, unless OCR on this
/// machine was turned on again since (`local_on`: that removal is called off and the
/// packs stay, as that release did). Returns the packs removed.
pub fn at_start(root: &Path, local_on: bool) -> Vec<String> {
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
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(TRASH_PREFIX) && e.file_type().is_ok_and(|t| t.is_dir()) {
            match std::fs::remove_dir_all(e.path()) {
                Ok(()) => info!("Deleted the rest of a removed OCR backend pack ({name})"),
                Err(err) => warn!("could not delete {} yet: {err}", e.path().display()),
            }
        }
    }
    removed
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
        let r = remove_installed(root, |_| 7);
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
        assert_eq!(at_start(root, false), ["torch-rocm7.1-2.13.0"]);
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
        assert_eq!(at_start(root, true), Vec::<String>::new());
        assert_eq!(installed(root), ["torch-cu130-2.13.0"]);
        assert!(torch.join("lib/libtorch.so").is_file());
        assert!(pending(root).is_empty());
        // Turned off again, then the server restarts: the pack stays.
        assert!(at_start(root, false).is_empty());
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
        let r = remove_installed(root, |_| 1);
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            return; // Running as root: permissions refuse nothing.
        }
        assert_eq!(r.failed.len(), 1, "{r:?}");
        assert!(r.removed.is_empty());
        assert_eq!(installed(root), ["torch-cpu-2.13.0"]);
        assert!(torch.join("lib/libtorch.so").is_file(), "whole");

        // Trash a deletion could not finish: not a pack, and gone at the next start.
        let trash = root.join(format!("{TRASH_PREFIX}torch-cuda-x-1-0"));
        std::fs::create_dir_all(trash.join("lib")).unwrap();
        std::fs::write(trash.join("lib/libtorch.so"), b"x").unwrap();
        assert_eq!(installed(root), ["torch-cpu-2.13.0"]);
        at_start(root, false);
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
        at_start(root, false);
        assert!(root.join("models").is_dir());
    }
}
