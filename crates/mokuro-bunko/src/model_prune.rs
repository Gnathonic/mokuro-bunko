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

/// The release that last pruned the store of `storage`, when it is newer than this one:
/// the store is (also) its.
pub fn newer_release(storage: &Path) -> Option<String> {
    stamp(storage).filter(|v| is_newer(v, VERSION))
}

fn stamp(storage: &Path) -> Option<String> {
    let text = std::fs::read_to_string(storage.join(STAMP)).ok()?;
    Some(text.trim().to_string()).filter(|v| !v.is_empty())
}

/// At the start of a server or a processor, before it opens a model: prune its store when
/// this release has not done so yet. Returns what was deleted.
pub fn at_start(storage: &Path) -> Vec<PathBuf> {
    in_store(storage, &store(storage), SystemTime::now())
}

fn in_store(storage: &Path, store: &ModelStore, now: SystemTime) -> Vec<PathBuf> {
    let root = &store.options().root;
    if !root.is_dir()
        || Marker::path(storage).exists()
        || stamp(storage).as_deref() == Some(VERSION)
        || newer_release(storage).is_some()
    {
        return Vec::new();
    }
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
    all.extend(store.sweep_partials(now));
    if let Err(e) = std::fs::write(storage.join(STAMP), format!("{VERSION}\n")) {
        warn!("could not write {}: {e}", storage.join(STAMP).display());
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    /// A model the store fetched for an earlier release.
    fn retired(models: &Path) -> PathBuf {
        let p = models.join("vulkan/hayai-nova/webgpu/x.bin");
        write(&p, "x");
        write(
            &p.with_file_name("x.bin.verified"),
            &format!("{} 1 123", "ab".repeat(32)),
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
        assert_eq!(newer_release(storage).as_deref(), Some("99.0.0"));
        std::fs::remove_file(storage.join(STAMP)).unwrap();
        assert_eq!(start().len(), 2);
        assert!(!old.exists());
    }
}
