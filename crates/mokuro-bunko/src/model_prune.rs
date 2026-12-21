//! Deleting the model files of earlier releases from a role's store (`<storage>/models`).
//!
//! A release that renames or drops a model leaves the old file in the storage, and most
//! ways to a new release (a new Docker image, a package, the install script, a replaced
//! folder) run nothing of ours. So the first start of a release does it: the version that
//! last did is kept in `<storage>/.models-pruned-for`. `mokuro-bunko models prune` does the same
//! by hand.
//!
//! Only files the store itself wrote go ([`bunko_ocr::models::ModelStore::unreferenced`]).
//! Nothing is deleted while an update may still be rolled back, nor by an older release
//! than the one that last did.

use bunko_core::VERSION;
use bunko_ocr::models::{Manifest, ModelStore, StoreOptions};
use bunko_processor::lock::{StorageLock, lock_storage};
use bunko_update::auto::{Marker, is_newer};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tracing::{info, warn};

/// In the storage (not in the models folder, whose size is shown as the models'): the
/// version that last deleted the models it did not use.
const STAMP: &str = ".models-pruned-for";

fn store(storage: &Path) -> ModelStore {
    ModelStore::new(StoreOptions::from_env(storage), Manifest::builtin())
}

/// The version in the stamp. None: there is no stamp. One that cannot be read, or holds
/// no version, is an Err: nothing says then which release the models are for.
fn read_stamp(storage: &Path) -> Result<Option<String>, String> {
    let path = storage.join(STAMP);
    match std::fs::read_to_string(&path) {
        // Every version is newer than this one.
        Ok(text) if is_newer(&text, "0.0.0-0") => Ok(Some(text.trim().into())),
        Ok(_) => Err(format!("{} holds no version", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether models of `storage` may be deleted now. Err says why not: a newer release uses
/// them, an update is not settled, or a processor runs on them. The lock holds a
/// processor, and any other clean-up, off.
pub fn may_prune(storage: &Path) -> Result<StorageLock, String> {
    if let Some(v) = read_stamp(storage)?.filter(|v| is_newer(v, VERSION)) {
        return Err(format!("a newer release ({v}) uses this models folder"));
    }
    if Marker::path(storage).try_exists().unwrap_or(true) {
        return Err("an update of this storage is not settled".into());
    }
    match lock_storage(storage) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err("a processor runs on this storage".into()),
        Err(e) => Err(format!("{} cannot be locked: {e}", storage.display())),
    }
}

/// At the start of a server or a processor, before it opens a model: prune its store when
/// this release has not done so yet. Returns what was deleted.
pub fn at_start(storage: &Path) -> Vec<PathBuf> {
    in_store(storage, &store(storage), SystemTime::now())
}

fn in_store(storage: &Path, store: &ModelStore, now: SystemTime) -> Vec<PathBuf> {
    let root = &store.options().root;
    // No models yet, or a disk that is not mounted: looked at again at the next start.
    if std::fs::read_dir(root).map_or(true, |mut d| d.next().is_none())
        || read_stamp(storage).is_ok_and(|v| v.as_deref() == Some(VERSION))
    {
        return Vec::new();
    }
    let _lock = match may_prune(storage) {
        Ok(lock) => lock,
        Err(why) => {
            info!("The models of earlier releases stay for now: {why}");
            return Vec::new();
        }
    };
    // First: the stamps `prune` deletes say which folders are the store's.
    let partial = store.sweep_partials(now);
    let found = store.unreferenced();
    let bytes = found.size();
    let removed = store.prune();
    for p in &removed {
        info!("Removed {} (no longer part of this release)", p.display());
    }
    if !removed.is_empty() {
        info!(
            "Models of earlier releases: {} freed",
            crate::cmd::models::size(bytes)
        );
    }
    for p in &found.unknown {
        info!(
            "{} is not one of this program's: left as it is",
            p.display()
        );
    }
    let mut all = removed;
    all.extend(partial);
    // What could not be deleted is tried again at the next start.
    if store.unreferenced().files.is_empty()
        && let Err(e) = write_stamp(storage)
    {
        warn!("could not write {}: {e}", storage.join(STAMP).display());
    }
    all
}

fn write_stamp(storage: &Path) -> std::io::Result<()> {
    let tmp = storage.join(format!("{STAMP}.tmp"));
    std::fs::write(&tmp, format!("{VERSION}\n"))?;
    std::fs::rename(&tmp, storage.join(STAMP))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn mtime(p: &Path) -> u128 {
        let t = std::fs::metadata(p).unwrap().modified().unwrap();
        t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos()
    }

    fn stamp(storage: &Path) -> Option<String> {
        read_stamp(storage).unwrap()
    }

    /// A model the store fetched for an earlier release.
    fn retired(models: &Path) -> PathBuf {
        let p = models.join("vulkan/hayai-nova/webgpu/x.bin");
        write(&p, "x");
        write(
            &p.with_file_name("x.bin.verified"),
            &format!("{} 1 {}", "ab".repeat(32), mtime(&p)),
        );
        p
    }

    fn plain_store(storage: &Path) -> ModelStore {
        ModelStore::new(
            StoreOptions {
                root: storage.join("models"),
                override_dir: None,
                download: false,
            },
            Manifest::builtin(),
        )
    }

    /// No update marker (Docker, a package, a replaced folder): the first start of this
    /// release deletes the models it does not use, and only the first looks.
    #[test]
    fn the_first_start_of_a_release_deletes_retired_models() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, models) = (dir.path(), dir.path().join("models"));
        let store = plain_store(storage);
        let start = || in_store(storage, &store, SystemTime::now());
        // no store yet: none is made
        assert!(start().is_empty() && !models.exists());
        for before in [None, Some("0.7.0"), Some("0.8.0-beta.1")] {
            let old = retired(&models);
            let current = models.join(&Manifest::builtin().files[0].path);
            write(&current, "x");
            if let Some(v) = before {
                write(&storage.join(STAMP), v);
            }
            assert_eq!(start().len(), 2);
            assert!(!old.exists() && current.exists());
            assert_eq!(stamp(storage).as_deref(), Some(VERSION));
            assert!(start().is_empty());
        }
        // done for this release: the next start does not look again
        let old = retired(&models);
        assert!(start().is_empty() && old.exists());
    }

    /// While an update may be rolled back, and in a store a newer release has used,
    /// nothing goes.
    #[test]
    fn nothing_goes_while_another_release_may_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, models) = (dir.path(), dir.path().join("models"));
        let store = plain_store(storage);
        let start = || in_store(storage, &store, SystemTime::now());
        let old = retired(&models);
        // even a marker that does not read
        write(&Marker::path(storage), "{");
        assert!(start().is_empty() && old.exists() && stamp(storage).is_none());
        Marker::clear(storage);
        write(&storage.join(STAMP), "99.0.0");
        assert!(start().is_empty() && old.exists());
        assert_eq!(stamp(storage).as_deref(), Some("99.0.0"));
        assert!(may_prune(storage).unwrap_err().contains("99.0.0"));
        // a stamp that says nothing
        write(&storage.join(STAMP), "0.8");
        assert!(start().is_empty() && old.exists());
        std::fs::remove_file(storage.join(STAMP)).unwrap();
        // a processor (of any release) at work here, or another clean-up
        let running = lock_storage(storage).unwrap().unwrap();
        assert!(start().is_empty() && old.exists() && stamp(storage).is_none());
        drop(running);
        assert_eq!(start().len(), 2);
        assert!(!old.exists());
    }
}
