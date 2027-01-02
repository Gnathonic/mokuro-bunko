//! `DavHooks` for the running server: database bookkeeping (audit, upload ownership,
//! OCR provenance, volume identities) plus fan-out of library events to the modules that
//! care (OCR queue, metadata/index runtime).

use bunko_core::sidecar_names::fold;
use bunko_dav::{AuditEvent, DavHooks, HookGuard, PutFollowUp};
use bunko_db::{AuditDetails, Database, NewAuditEvent};
use bunko_library::fsutil::ListedWalk;
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::warn;

pub struct ServerDavHooks {
    db: Arc<Database>,
    /// The library root (the store's mount on a cloud library): series folder owners
    /// look at the folders listed there.
    library: PathBuf,
    /// Non-DB listeners (OCR control, library runtime), added as modules start.
    listeners: RwLock<Vec<Arc<dyn DavHooks>>>,
}

impl ServerDavHooks {
    pub fn new(db: Arc<Database>, library: PathBuf) -> Self {
        Self {
            db,
            library,
            listeners: RwLock::new(Vec::new()),
        }
    }

    pub fn add_listener(&self, l: Arc<dyn DavHooks>) {
        self.listeners.write().push(l);
    }

    fn log<T, E: std::fmt::Display>(what: &str, r: Result<T, E>) {
        if let Err(e) = r {
            warn!("{what} failed after a WebDAV write: {e}");
        }
    }

    /// The volumes at or below `rel` go: so does what a rename left under their old names.
    fn forget_former_names(&self, rel: &str) {
        let walk = ListedWalk::new(&self.library);
        Self::log(
            "forget_former_names",
            self.db
                .forget_former_names(rel, |name| walk.leads_nowhere(name)),
        );
    }

    /// The volume `old` is `new` now: who uploaded it and its id go along. `keep`: `new`
    /// has an uploader already, who stays, or stays without one.
    pub(crate) fn volume_moved(&self, old: &str, new: &str, keep: bool) {
        // Both are the archive's: a cover or text that moves alone leaves them.
        let is_archive = |rel| bunko_core::sidecar_names::cbz_stem(rel).is_some();
        if !is_archive(old) || !is_archive(new) {
            return;
        }
        let walk = ListedWalk::new(&self.library);
        // A volume that lands in a case-variant group (a folder moved whole in the
        // cloud with two spellings of a volume in it) takes its own row only: a row of
        // another spelling is that member's, whose own move follows (the group is
        // frozen: no row of it is re-keyed or dropped for another).
        let frozen = bunko_library::fsutil::frozen(&self.library, new).is_some();
        let left = |k: &str| !frozen && walk.leads_nowhere(k);
        Self::log(
            "rename_volume_upload",
            match keep {
                true => self.db.forget_volume_upload_where(old, left),
                false => self.db.rename_volume_upload_where(old, new, left),
            },
        );
        Self::log("rename_volume_uuid", self.db.rename_volume_uuid(old, new));
    }

    fn each(&self, f: impl Fn(&dyn DavHooks)) {
        for l in self.listeners.read().iter() {
            f(l.as_ref());
        }
    }
}

/// `volume_uuid` of a primary sidecar (plain or gzip), if readable. Capped like every
/// sidecar read (`MAX_SIDECAR_BYTES` inflated): this runs after any uploader's PUT, and an
/// uncapped gunzip let a 1.5 MB upload hold 1.5 GiB.
fn sidecar_volume_uuid(path: &Path) -> Option<String> {
    let bytes = bunko_library::sidecar::read_sidecar_bytes(path).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("volume_uuid")
        .and_then(|u| u.as_str())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
}

impl DavHooks for ServerDavHooks {
    fn audit(&self, e: AuditEvent) {
        let details = match e.details {
            Some(serde_json::Value::Object(m)) => Some(AuditDetails::from(m)),
            _ => None,
        };
        let mut ev = NewAuditEvent::new(e.action)
            .actor(e.actor.as_deref())
            .target_type(e.target_type)
            .target_path(&e.target_path);
        ev.details = details;
        Self::log("audit", self.db.log_audit_event(&ev));
    }

    fn ocr_sidecar_staged(&self, dest: &Path, staged: &Path) {
        crate::ocr::provenance::reattach_on_put(dest, staged);
    }

    fn record_volume_upload(&self, rel: &str, actor: &str, existed_before: bool) {
        let walk = ListedWalk::new(&self.library);
        let key = bunko_db::normalize_volume_key(rel).unwrap_or_default();
        // A row under this very name keeps its uploader. A row under another spelling of the
        // name is taken over only when this write replaced an existing file (the volume,
        // respelled outside Bunko). Otherwise that row stays as it is. Not asked for a new
        // archive with the name of a volume out of sight, which is that one's uploader's.
        Self::log(
            "record_volume_upload",
            self.db.record_volume_upload_where(rel, actor, |k| {
                existed_before && walk.same_entry(k, &key)
            }),
        );
    }
    fn forget_volume_upload(&self, rel: &str) {
        let walk = ListedWalk::new(&self.library);
        Self::log(
            "forget_volume_upload",
            self.db
                .forget_volume_upload_where(rel, |k| walk.leads_nowhere(k)),
        );
    }
    fn forget_volume_uuid(&self, rel: &str) {
        self.forget_former_names(rel);
        Self::log("forget_volume_uuid", self.db.forget_volume_uuid(rel));
    }
    fn forget_ocr_sidecars_of_volume(&self, rel: &str) {
        Self::log(
            "forget_ocr_sidecars_of_volume",
            self.db.forget_ocr_sidecars_of_volume(rel),
        );
    }
    fn forget_ocr_sidecar(&self, rel: &str) {
        Self::log("forget_ocr_sidecar", self.db.forget_ocr_sidecar(rel));
    }
    fn numbered_texts(&self, cbz: &Path) -> std::io::Result<Vec<(PathBuf, bunko_store::Meta)>> {
        crate::ocr::orphans::numbered_texts(&self.library, &self.db, cbz)
    }
    fn are_volumes_out_of_sight(&self, rels: &[String]) -> Vec<bool> {
        crate::library::hidden::are_out_of_sight(&self.db, &self.library, rels)
    }
    fn rename_volume_upload(&self, old: &str, new: &str, out_of_sight: bool) {
        // A MOVE onto a listed volume deletes that one first. A row that the new name has
        // now is of a volume that is not listed: as after a PUT, its first uploader stays.
        let taken =
            fold(old) != fold(new) && !matches!(self.db.get_volume_owner_exact(new), Ok(None));
        self.volume_moved(old, new, taken || out_of_sight);
    }
    fn forget_volume_uploads_under_prefix(&self, p: &str) {
        let walk = ListedWalk::new(&self.library);
        Self::log(
            "forget_volume_uploads_under_prefix",
            self.db
                .forget_volume_uploads_under_prefix_where(p, |k| walk.leads_nowhere(k)),
        );
    }
    fn forget_ocr_sidecars_under_prefix(&self, p: &str) {
        Self::log(
            "forget_ocr_sidecars_under_prefix",
            self.db.forget_ocr_sidecars_under_prefix(p),
        );
    }
    fn forget_volume_uuids_under_prefix(&self, p: &str) {
        self.forget_former_names(p);
        Self::log(
            "forget_volume_uuids_under_prefix",
            self.db.forget_volume_uuids_under_prefix(p),
        );
    }
    fn forget_other_spellings(&self, rels: &[String]) {
        for key in crate::library::hidden::left_of(&self.db, &self.library, rels) {
            Self::log("forget_volume_upload", self.db.forget_volume_upload(&key));
            Self::log("forget_volume_uuid", self.db.forget_volume_uuid(&key));
            self.forget_ocr_sidecars_of_volume(&key);
        }
    }
    fn hidden_volumes(&self, rel: &str) -> Option<Vec<String>> {
        crate::library::hidden::hidden_volumes(&self.db, &self.library, rel)
    }
    fn is_gone(&self, rel: &str) -> bool {
        crate::library::hidden::is_gone(&self.db, &self.library, rel)
    }
    fn left_by_a_delete(&self, rel: &str, left: &[PathBuf]) -> bool {
        crate::library::hidden::left_by_a_delete(&self.db, &self.library, rel, left, None)
    }
    fn rename_ocr_sidecars_under_prefix(&self, old: &str, new: &str) {
        Self::log(
            "rename_ocr_sidecars_under_prefix",
            self.db.rename_ocr_sidecars_under_prefix(old, new),
        );
    }
    fn rename_volume_uuids_under_prefix(&self, old: &str, new: &str) {
        Self::log(
            "rename_volume_uuids_under_prefix",
            self.db.rename_volume_uuids_under_prefix(old, new),
        );
    }
    fn series_folder_created(&self, rel: &str, actor: &str) {
        crate::library::owners::folder_created(&self.db, &self.library, rel, actor);
    }
    fn series_folder_removed(&self, rel: &str) {
        crate::library::owners::folder_removed(&self.db, &self.library, rel);
    }
    fn series_folder_moving(&self, new: &str) -> bool {
        crate::library::owners::joins_hidden(&self.db, &self.library, new)
    }
    fn series_folder_moved(&self, old: &str, new: &str, joins: bool) {
        crate::library::owners::folder_moved(&self.db, &self.library, old, new, joins);
    }

    fn primary_sidecar_leaving(&self, rel: &str, sidecar: &Path, cbz: &Path) {
        // 0.5.2 `_remember_primary_uuid`: a re-uploaded volume keeps its id (and reading
        // progress) even though its sidecar went away first. Not when the volume was deleted
        // while this was read, which takes the sidecar first, or renamed, which leaves it.
        if let Some(uuid) = sidecar_volume_uuid(sidecar) {
            let there = || {
                bunko_store::fs::exists(cbz)
                    && bunko_store::fs::exists(sidecar)
                    && !bunko_store::fs::is_removed(sidecar)
            };
            Self::log(
                "remember_volume_uuid",
                self.db.remember_volume_uuid_if(rel, &uuid, there),
            );
        }
        self.each(|l| l.primary_sidecar_leaving(rel, sidecar, cbz));
    }

    fn archives_removed(&self, paths: &[PathBuf]) {
        self.each(|l| l.archives_removed(paths));
    }
    fn archive_arrived(&self, cbz: &Path) {
        self.each(|l| l.archive_arrived(cbz));
    }
    fn archive_moving(&self, from: &Path, to: &Path) -> HookGuard {
        self.listeners
            .read()
            .iter()
            .fold(HookGuard::default(), |held, l| {
                held.and(l.archive_moving(from, to))
            })
    }
    fn archive_moved(&self, from: &Path, to: &Path) {
        self.each(|l| l.archive_moved(from, to));
    }
    fn put_follow_up(&self, cbz: &Path, series: &str, volume: &str) -> Option<PutFollowUp> {
        self.listeners
            .read()
            .iter()
            .find_map(|l| l.put_follow_up(cbz, series, volume))
    }
    fn library_changed(&self, paths: &[PathBuf]) {
        self.each(|l| l.library_changed(paths));
    }
}
