//! [`ServerCloudHooks`]: the DB hooks a change made directly in the cloud runs (D20,
//! spec §5.4) — the same ones a WebDAV MOVE, DELETE or PUT runs (`bunko-dav`
//! `methods/write.rs`, `methods/mod.rs`), through the server's [`ServerDavHooks`] so
//! the OCR queue and the library runtime hear about them too.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bunko_dav::{DavHooks, PersonalOverlays, left_names};
use bunko_db::{AuditDetails, Database, NewAuditEvent};
use bunko_library::compat::normalize_volume_title_key;
use bunko_library::store::MetadataStore;
use bunko_library::{SeriesUpdate, UpdateError};
use bunko_remote::{CloudHooks, SubmissionResult};

use crate::davhooks::ServerDavHooks;
use crate::library::LibraryRuntime;

/// The audit reason of an OCR result dropped because the reader wrote a sidecar first.
pub const DISCARDED_REASON: &str = "discarded: a sidecar appeared in the cloud";

/// How often a lasting metadata store fault is logged at `warn`: the remote store asks
/// again every second while it lasts, for every submission waiting.
const STORE_FAULT_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

static LAST_STORE_FAULT_WARN: std::sync::Mutex<Option<std::time::Instant>> =
    std::sync::Mutex::new(None);

/// Whether a store fault at `now` is logged at `warn` (else `debug`): the first, then
/// at most one per [`STORE_FAULT_WARN_EVERY`].
fn store_fault_loud(
    last: &std::sync::Mutex<Option<std::time::Instant>>,
    now: std::time::Instant,
) -> bool {
    let mut last = last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if last.is_some_and(|at| now.saturating_duration_since(at) < STORE_FAULT_WARN_EVERY) {
        return false;
    }
    *last = Some(now);
    true
}

/// The answer to a cloud `series.json` submission.
fn submission_answer(r: Result<SeriesUpdate, UpdateError>) -> SubmissionResult {
    match r {
        Ok(SeriesUpdate::Applied) => SubmissionResult::Applied,
        Ok(SeriesUpdate::Invalid) => {
            SubmissionResult::Refused("the series.json could not be read".into())
        }
        // The library root is unreadable right now, or the server is stopping:
        // the submission waits, nothing is lost.
        Ok(SeriesUpdate::NoFolder) => {
            SubmissionResult::Later("the library folder could not be listed".into())
        }
        Ok(SeriesUpdate::Stopped) => SubmissionResult::Later("the server is stopping".into()),
        Err(UpdateError::Busy(_)) => {
            SubmissionResult::Later("a metadata pass holds the library".into())
        }
        // The server's own store failed (disk full, an SQLite I/O error): that says
        // nothing about the version, and a refusal is final (a duplicate merge trashes
        // a refused losing copy), so it is asked again.
        Err(UpdateError::Store(e)) => {
            if store_fault_loud(&LAST_STORE_FAULT_WARN, std::time::Instant::now()) {
                tracing::warn!("a cloud series.json waits: the metadata store failed: {e}");
            } else {
                tracing::debug!("a cloud series.json waits: the metadata store failed: {e}");
            }
            SubmissionResult::Later(format!("the metadata store failed: {e}"))
        }
    }
}

/// The server's [`CloudHooks`] (installed on the store once the services exist).
pub struct ServerCloudHooks {
    root: PathBuf,
    dav: Arc<ServerDavHooks>,
    library: Arc<LibraryRuntime>,
    db: Arc<Database>,
    /// A cloud library's `.nocover` records (dropped for a merged-away archive).
    thumbs: Option<Arc<crate::thumbs::Thumbnails>>,
    /// Every account's correction overlays (D27): they follow their volume.
    overlays: Option<PersonalOverlays>,
}

/// The volume-file suffix of `p`'s name, read on the fold (sidecar names rule 2).
fn suffix(p: &Path) -> Option<bunko_core::sidecar_names::Suffix> {
    bunko_core::sidecar_names::suffix_of(&p.file_name()?.to_string_lossy())
}

fn is_cbz(p: &Path) -> bool {
    suffix(p) == Some(bunko_core::sidecar_names::Suffix::Cbz)
}

fn is_sidecar(p: &Path) -> bool {
    use bunko_core::sidecar_names::Suffix;
    matches!(suffix(p), Some(Suffix::Mokuro | Suffix::MokuroGz))
}

/// Every `.cbz` below `dir`, through the store (index reads on a remote store).
fn cbz_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = bunko_store::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(_) if is_cbz(&p) => out.push(p),
                _ => {}
            }
        }
    }
    out.sort();
    out
}

impl ServerCloudHooks {
    pub fn new(
        root: PathBuf,
        dav: Arc<ServerDavHooks>,
        library: Arc<LibraryRuntime>,
        db: Arc<Database>,
    ) -> Self {
        ServerCloudHooks {
            root,
            dav,
            library,
            db,
            thumbs: None,
            overlays: None,
        }
    }

    /// The overlays a rename, merge or delete in the cloud carries or drops.
    pub fn with_overlays(mut self, overlays: PersonalOverlays) -> Self {
        self.overlays = Some(overlays);
        self
    }

    /// What a case merge kept in place of the gone `path` (`Kingdom/Vol 1.cbz` for a
    /// trashed byte-identical `kingdom/Vol 1.cbz`, `Kingdom/` for a folder variant an
    /// admin removed): an existing archive, or folder, whose library path folds like
    /// it. Index reads, only when an archive or a folder goes.
    fn case_twin(&self, path: &Path, is_dir: bool) -> Option<PathBuf> {
        use bunko_core::sidecar_names::fold;
        let rel = path.strip_prefix(&self.root).ok()?;
        let mut found = vec![self.root.clone()];
        for seg in rel.components() {
            let want = fold(&seg.as_os_str().to_string_lossy());
            found = found
                .iter()
                .filter_map(|dir| bunko_store::fs::read_dir(dir).ok())
                .flat_map(|entries| entries.flatten())
                .filter(|e| fold(&e.file_name().to_string_lossy()) == want)
                .map(|e| e.path())
                .collect();
        }
        found.into_iter().find(|p| {
            p != path
                && if is_dir {
                    bunko_store::fs::is_dir(p)
                } else {
                    bunko_store::fs::is_file(p)
                }
        })
    }

    /// The overlays of the gone `path` (library rel `rel`): moved to its case twin
    /// when one stays, else dropped.
    fn overlays_of_removed(&self, path: &Path, rel: &str, is_dir: bool) {
        let Some(o) = &self.overlays else { return };
        let twin = self
            .case_twin(path, is_dir)
            .and_then(|twin| self.rel(&twin));
        match (twin, is_dir) {
            (Some(twin), true) => o.rename_prefix(rel, &twin),
            (Some(twin), false) => o.rename_volume(rel, &twin),
            (None, true) => o.forget_prefix(rel),
            (None, false) => o.forget_volume(rel),
        }
    }

    /// The cover loop whose `.nocover` records a case merge clears (§5.9).
    pub fn with_thumbnails(mut self, thumbs: Arc<crate::thumbs::Thumbnails>) -> Self {
        self.thumbs = Some(thumbs);
        self
    }

    fn forget_nocover(&self, cbz: &Path) {
        if let Some(t) = &self.thumbs {
            t.forget_nocover(cbz);
        }
    }

    /// The `volume_uploads.volume_key` form of `p` (`Series/Vol 1.cbz`).
    fn rel(&self, p: &Path) -> Option<String> {
        crate::ocr::types::rel_of(&self.root, p)
    }

    /// 0.5.2 `_forget_ocr_records` (bunko-dav `forget_ocr_records`).
    fn forget_ocr_records(&self, p: &Path, rel: &str, archive_too: bool) {
        if is_cbz(p) {
            if archive_too {
                self.dav.forget_ocr_sidecars_of_volume(rel);
            }
        } else if is_sidecar(p) {
            self.dav.forget_ocr_sidecar(rel);
        }
    }

    /// What is deleted at `path` (library rel `rel`) goes with all that is recorded of it by
    /// that name.
    fn one_removed(&self, path: &Path, rel: &str, is_dir: bool) {
        tracing::info!("[STORAGE] Deleted in the cloud: {}", path.display());
        if is_dir {
            // bunko-dav `delete_resource` (folder).
            crate::library::owners::folder_removed(&self.db, &self.root, rel);
            self.dav.forget_volume_uploads_under_prefix(rel);
            self.dav.forget_ocr_sidecars_under_prefix(rel);
            self.dav.forget_volume_uuids_under_prefix(rel);
            self.overlays_of_removed(path, rel, true);
            self.dav.archives_removed(&[path.to_path_buf()]);
        } else if is_cbz(path) {
            // A case merge trashes a byte-identical loser archive: its volume lives on
            // under the other spelling, and so do the corrections of it.
            self.overlays_of_removed(path, rel, false);
            // bunko-dav `delete_file` (archive).
            self.dav.forget_volume_upload(rel);
            self.dav.forget_volume_uuid(rel);
            self.dav.forget_ocr_sidecars_of_volume(rel);
            self.forget_nocover(path);
            self.dav.archives_removed(&[path.to_path_buf()]);
        } else if is_sidecar(path) {
            // The file is gone from the index by now, so its volume id cannot be read
            // back (`primary_sidecar_leaving` needs the bytes); the reader's replacement
            // carries the same `volume_uuid`.
            self.dav.forget_ocr_sidecar(rel);
        }
        self.dav.library_changed(&[path.to_path_buf()]);
    }
}

impl CloudHooks for ServerCloudHooks {
    fn moved(&self, from: &Path, to: &Path, is_dir: bool) {
        tracing::info!(
            "[STORAGE] Moved in the cloud: {} -> {}",
            from.display(),
            to.display()
        );
        let (old, new) = (self.rel(from), self.rel(to));
        if is_dir {
            // Asked while the records are still under the old name.
            let joins = new
                .as_deref()
                .is_some_and(|new| crate::library::owners::joins_hidden(&self.db, &self.root, new));
            // bunko-dav `move_folder`: ownership per volume, then the prefixes.
            let volumes = cbz_under(to);
            if let (Some(old), None) = (old.as_deref(), new.as_deref()) {
                crate::library::owners::folder_removed(&self.db, &self.root, old);
            }
            if let (Some(old), Some(new)) = (old.as_deref(), new.as_deref()) {
                let mut left = Vec::new();
                for cbz in &volumes {
                    let Some(new_rel) = self.rel(cbz) else {
                        continue;
                    };
                    let suffix = new_rel[new.len().min(new_rel.len())..].trim_start_matches('/');
                    let old_rel = if suffix.is_empty() {
                        old.to_string()
                    } else {
                        format!("{old}/{suffix}")
                    };
                    self.dav.volume_moved(&old_rel, &new_rel, false);
                    left.extend(left_names(&old_rel, &new_rel));
                }
                self.dav.rename_ocr_sidecars_under_prefix(old, new);
                self.dav.rename_volume_uuids_under_prefix(old, new);
                // After the upload records: a folder joining a series is judged by
                // the uploaders of what it holds (OWN-5).
                crate::library::owners::folder_moved(&self.db, &self.root, old, new, joins);
                self.dav.forget_other_spellings(&left);
                if let Some(o) = &self.overlays {
                    o.rename_prefix(old, new);
                }
            } else if let Some(old) = old.as_deref() {
                self.dav.forget_ocr_sidecars_under_prefix(old);
                self.dav.forget_volume_uuids_under_prefix(old);
                if let Some(o) = &self.overlays {
                    o.forget_prefix(old);
                }
            }
            self.dav.archives_removed(&[from.to_path_buf()]);
            for cbz in &volumes {
                self.dav.archive_arrived(cbz);
            }
        } else {
            // bunko-dav `move_file`.
            if let (Some(old), Some(new)) = (old.as_deref(), new.as_deref()) {
                self.dav.volume_moved(old, new, false);
                if is_cbz(from)
                    && let Some(o) = &self.overlays
                {
                    o.rename_volume(old, new);
                }
            }
            if let Some(old) = old.as_deref() {
                self.forget_ocr_records(from, old, true);
            }
            if let Some(new) = new.as_deref() {
                self.forget_ocr_records(to, new, false);
            }
            if let (Some(old), Some(new)) = (old, new)
                && is_cbz(from)
                && is_cbz(to)
            {
                self.dav.forget_other_spellings(&left_names(&old, &new));
                self.dav.archive_moved(from, to);
            }
            if is_cbz(from) {
                self.dav.archives_removed(&[from.to_path_buf()]);
            }
            if is_cbz(to) {
                self.dav.archive_arrived(to);
            }
        }
        self.dav
            .library_changed(&[from.to_path_buf(), to.to_path_buf()]);
    }

    fn merged(&self, from: &Path, to: &Path, is_dir: bool) {
        // A case merge (§5.9): the per-volume forms only. Blocked volumes may stay in
        // the losing folder, so no folder prefix is ever renamed. A series folder owner
        // record is keyed by the series, which both spellings share: it stays.
        let (Some(old), Some(new)) = (self.rel(from), self.rel(to)) else {
            return;
        };
        let volumes: Vec<(String, PathBuf)> = if is_dir {
            cbz_under(to)
                .into_iter()
                .filter_map(|cbz| {
                    let new_rel = self.rel(&cbz)?;
                    let suffix = new_rel
                        .get(new.len()..)?
                        .trim_start_matches('/')
                        .to_string();
                    Some((format!("{old}/{suffix}"), cbz))
                })
                .collect()
        } else if is_cbz(to) {
            vec![(old.clone(), to.to_path_buf())]
        } else {
            Vec::new()
        };
        // Every account's corrections move in with what they correct: a whole folder
        // under its new prefix, an archive under its new stem.
        if let Some(o) = &self.overlays {
            if is_dir {
                o.rename_prefix(&old, &new);
            } else if is_cbz(from) {
                o.rename_volume(&old, &new);
            }
        }
        for (old_rel, cbz) in &volumes {
            let Some(new_rel) = self.rel(cbz) else {
                continue;
            };
            self.dav.volume_moved(old_rel, &new_rel, false);
            if let Err(e) = self.db.rename_ocr_sidecars_of_volume(old_rel, &new_rel) {
                tracing::warn!("case merge: OCR rows of {old_rel}: {e}");
            }
            if let Err(e) = self.db.rename_volume_uuid(old_rel, &new_rel) {
                tracing::warn!("case merge: the volume id of {old_rel}: {e}");
            }
        }
        if !is_dir && is_sidecar(to) {
            // A sidecar or layer moved in on its own (under the winner's stem).
            let volume = bunko_db::uploads::layer_sidecar_volume_path(&new)
                .or_else(|| bunko_db::uploads::normalize_volume_key(&new))
                .unwrap_or_else(|| new.clone());
            if let Err(e) = self.db.rename_ocr_sidecar(&old, &new, &volume) {
                tracing::warn!("case merge: the OCR row of {old}: {e}");
            }
        }
        if is_cbz(from) {
            // The record was keyed by the old path.
            self.forget_nocover(from);
        }
        if is_dir || is_cbz(from) {
            self.dav.archives_removed(&[from.to_path_buf()]);
        }
        for (_, cbz) in &volumes {
            self.dav.archive_arrived(cbz);
        }
        self.dav
            .library_changed(&[from.to_path_buf(), to.to_path_buf()]);
    }

    fn removed(&self, path: &Path, is_dir: bool) {
        self.all_removed(&[(path.to_path_buf(), is_dir)]);
    }

    fn all_removed(&self, gone: &[(PathBuf, bool)]) {
        let volumes = gone.iter().filter_map(|(path, is_dir)| {
            let rel = self.rel(path)?;
            self.one_removed(path, &rel, *is_dir);
            (*is_dir || is_cbz(path)).then_some(rel)
        });
        let volumes: Vec<String> = volumes.collect();
        if !volumes.is_empty() {
            self.dav.forget_other_spellings(&volumes);
        }
    }

    /// Gone while the rest of the library shows that its place is there: that is a delete.
    /// Otherwise its disk can be away, and the records stay. It can be there again by now:
    /// this can come from before a restart.
    fn unlisted(&self, path: &Path, is_dir: bool) {
        let there = bunko_store::fs::exists(path);
        if !there && self.rel(path).is_some_and(|rel| self.dav.is_gone(&rel)) {
            return self.removed(path, is_dir);
        }
        tracing::info!("[STORAGE] Not listed any more: {}", path.display());
        if is_cbz(path) {
            self.forget_nocover(path);
        }
        if is_dir || is_cbz(path) {
            self.dav.archives_removed(&[path.to_path_buf()]);
        }
        self.dav.library_changed(&[path.to_path_buf()]);
    }

    fn sidecar_overwritten(&self, path: &Path) {
        // As a DAV PUT of a sidecar does: the provenance row no longer describes it.
        if let Some(rel) = self.rel(path) {
            self.dav.forget_ocr_sidecar(&rel);
        }
    }

    fn series_submission(&self, series_dir: &Path, bytes: &[u8]) -> SubmissionResult {
        let Some(title) = series_dir.file_name().map(|n| n.to_string_lossy()) else {
            return SubmissionResult::Refused("not a series folder".into());
        };
        submission_answer(self.library.service().ingest_series_submission(
            &title,
            bytes,
            Some("cloud"),
        ))
    }

    fn ocr_discarded(&self, path: &Path) {
        let target = self
            .rel(path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let event = NewAuditEvent::new("ocr_sidecar_discarded")
            .target_type("sidecar")
            .target_path(&target)
            .details(AuditDetails::new().with("reason", DISCARDED_REASON));
        if let Err(e) = self.db.log_audit_event(&event) {
            tracing::warn!("could not audit a discarded OCR result: {e}");
        }
    }

    fn has_series_facts(&self, series_dir: &Path) -> bool {
        let Some(title) = series_dir.file_name().map(|n| n.to_string_lossy()) else {
            return true;
        };
        let key = normalize_volume_title_key(&title);
        // An error reads as "has facts": nothing is re-ingested on a DB hiccup.
        self.library
            .store()
            .series_facts(&key)
            .map_or(true, |row| row.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a version the server cannot read is refused for good (a refusal is a
    /// `lost-write` conflict, and a duplicate merge trashes a refused losing copy). A
    /// fault of the server's own store (disk full, an SQLite I/O error) is asked again:
    /// it says nothing about the version.
    #[test]
    fn only_an_unreadable_series_json_is_refused() {
        assert!(matches!(
            submission_answer(Ok(SeriesUpdate::Invalid)),
            SubmissionResult::Refused(_)
        ));
        assert!(matches!(
            submission_answer(Ok(SeriesUpdate::Applied)),
            SubmissionResult::Applied
        ));
        let store = UpdateError::Store("database or disk is full".into());
        assert!(
            matches!(submission_answer(Err(store)), SubmissionResult::Later(_)),
            "a store fault is asked again"
        );
        assert!(matches!(
            submission_answer(Err(UpdateError::Busy(std::time::Duration::from_secs(1)))),
            SubmissionResult::Later(_)
        ));
    }

    #[test]
    fn a_lasting_store_fault_warns_once_a_minute() {
        let last = std::sync::Mutex::new(None);
        let t0 = std::time::Instant::now();
        let s = std::time::Duration::from_secs;
        assert!(store_fault_loud(&last, t0), "the first fault warns");
        assert!(
            !store_fault_loud(&last, t0 + s(1)),
            "a retry a second later does not"
        );
        assert!(!store_fault_loud(&last, t0 + s(59)));
        assert!(
            store_fault_loud(&last, t0 + s(60)),
            "a minute on it warns again"
        );
        assert!(!store_fault_loud(&last, t0 + s(61)));
    }
}
