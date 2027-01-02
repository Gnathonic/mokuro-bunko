//! What the DAV layer tells the rest of the server, after each write has committed.
//!
//! The server implements [`DavHooks`] on top of the database (ownership, OCR provenance,
//! audit) and the OCR queue. Every method has a no-op default so a server (or a test)
//! implements only what it has. The DB-shaped methods are named after the 0.5.2
//! `Database` calls they replace (spec §8.6) so the mapping stays one-to-one.
//!
//! **Timing:** every hook runs after the filesystem change it reports has happened
//! (0.5.2 ran the DB calls in the same order, inside the request), except the few named
//! as running before it. Hooks are called from a blocking thread (`spawn_blocking`), so
//! synchronous SQLite work is fine; they must not panic, and they cannot fail the
//! request: a database error after the file is in place is the server's to log (spec
//! 14.14: never answer 500 after commit).

use std::io;
use std::path::{Path, PathBuf};

use bunko_store::Meta;

/// What a hook told of a write about to happen keeps until that write is over: the
/// request drops it once the write is done and its hooks ran, or as soon as the write
/// failed, so nothing it holds outlives the request.
#[derive(Default)]
pub struct HookGuard(Vec<Box<dyn Send>>);

impl HookGuard {
    /// A guard that keeps `held` until the write is over.
    pub fn new(held: impl Send + 'static) -> HookGuard {
        HookGuard(vec![Box::new(held)])
    }

    /// Both guards, kept together.
    pub fn and(mut self, other: HookGuard) -> HookGuard {
        self.0.extend(other.0);
        self
    }
}

/// One audit row (0.5.2 `Database.log_audit_event`).
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEvent {
    /// `upload`, `edit`, `delete`, `move`, `copy`, `mkdir`, `lock_conflict`.
    pub action: &'static str,
    pub actor: Option<String>,
    /// `library`, `progress`, `webdav`, `library_folder`, `webdav_folder`.
    pub target_type: &'static str,
    pub target_path: String,
    /// The `details` object (0.5.2 serialises it compact, ASCII-escaped).
    pub details: Option<serde_json::Value>,
}

/// Follow-up headers of a successful `.cbz` PUT (spec §9): the volume's manifest URL and
/// when to look again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PutFollowUp {
    /// `X-Mokuro-Manifest`, e.g. `/catalog/api/manifest?series=S&volume=V1`.
    pub manifest: String,
    /// `X-Mokuro-Recheck-After`, whole seconds.
    pub recheck_after: u64,
}

/// What [`DavHooks::forget_other_spellings`] is told of when the archive `old` is `new` now, and
/// so is what is known of it. After a rename in letter case only, every other spelling of the
/// old name is one of the new name.
pub fn left_names(old: &str, new: &str) -> Vec<String> {
    let mut names = vec![old.to_string()];
    if crate::fold_name(old) == crate::fold_name(new) {
        names.push(new.to_string());
    }
    names
}

/// Library-relative paths (`rel`) use `/` separators and no leading slash, exactly the
/// `volume_uploads.volume_key` form (`Series/Vol 1.cbz`).
pub trait DavHooks: Send + Sync + 'static {
    fn audit(&self, _event: AuditEvent) {}

    /// A PUT committed a library file. 0.5.2 calls this for every library file; the DB
    /// only creates a row for a `.cbz` (sidecars update `last_modified_*` of an existing
    /// row).
    fn record_volume_upload(&self, _rel: &str, _actor: &str, _existed_before: bool) {}
    /// A library `.cbz` was deleted.
    fn forget_volume_upload(&self, _rel: &str) {}
    /// A library `.cbz` was deleted: a new upload under its name is a new volume.
    fn forget_volume_uuid(&self, _rel: &str) {}
    /// A library `.cbz` left (deleted or moved away): its OCR provenance rows go.
    fn forget_ocr_sidecars_of_volume(&self, _rel: &str) {}
    /// A `.mokuro`/`.mokuro.gz` was written, deleted or moved over WebDAV.
    fn forget_ocr_sidecar(&self, _rel: &str) {}
    /// Is each of the archives `rels`, in any spelling, the name of a volume that the server
    /// has a record of and the library does not list now, or can nobody say? No upload is
    /// recorded for a file that is put there then: that volume's uploader, or none, stays. And
    /// a file that can be that volume's stays when another one goes. One answer for each, asked
    /// once for all of a request.
    fn are_volumes_out_of_sight(&self, rels: &[String]) -> Vec<bool> {
        vec![false; rels.len()]
    }
    /// [`Self::are_volumes_out_of_sight`] for one.
    fn is_volume_out_of_sight(&self, rel: &str) -> bool {
        self.are_volumes_out_of_sight(&[rel.to_string()]) != [false]
    }
    /// A library file was moved: ownership follows it (upsert), unless `out_of_sight`:
    /// what [`Self::are_volumes_out_of_sight`] said of the new name before.
    fn rename_volume_upload(&self, _old_rel: &str, _new_rel: &str, _out_of_sight: bool) {}
    /// A library folder was deleted (or overwritten by a folder MOVE).
    fn forget_volume_uploads_under_prefix(&self, _prefix: &str) {}
    fn forget_ocr_sidecars_under_prefix(&self, _prefix: &str) {}
    fn forget_volume_uuids_under_prefix(&self, _prefix: &str) {}
    /// The archives and folders `rels` were deleted, or have another name now ([`left_names`]),
    /// and are forgotten by their names: so is all that the server knows of their volumes by
    /// another spelling, their uploaders too, but for a name that the library lists. Told once
    /// for all that a request deleted, and once for all that it moved.
    fn forget_other_spellings(&self, _rels: &[String]) {}
    /// The volumes at or below `rel` (an archive, its sidecar, or a folder) that the server
    /// has a record of and the library does not list now. `None`: nobody can say.
    fn hidden_volumes(&self, _rel: &str) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    /// `rel` names something that the library does not list. Does the library show that its
    /// place is there, so that it is gone, and not on a disk that is away? `false`: nobody can
    /// say.
    fn is_gone(&self, _rel: &str) -> bool {
        false
    }
    /// Are the files `left` what a delete of the archive `rel` left there, each unchanged
    /// since? The audit event of such a delete has them ([`crate::left_versions`]), and nothing
    /// that is known of `rel` now. `false`: nobody can say.
    fn left_by_a_delete(&self, _rel: &str, _left: &[PathBuf]) -> bool {
        false
    }
    /// A library folder was moved inside the library (its sidecars moved with it).
    fn rename_ocr_sidecars_under_prefix(&self, _old_prefix: &str, _new_prefix: &str) {}
    fn rename_volume_uuids_under_prefix(&self, _old_prefix: &str, _new_prefix: &str) {}
    /// A client's MKCOL or PUT created the top-level library folder `rel` (a series folder):
    /// `actor` owns it (0.8), unless volumes of the series are hidden. Only for the request
    /// that created it, never for one that found it there already.
    fn series_folder_created(&self, _rel: &str, _actor: &str) {}
    /// A library folder was deleted (or overwritten by a folder MOVE), or moved out of
    /// the library.
    fn series_folder_removed(&self, _rel: &str) {}
    /// A library folder is about to be moved to `new_rel`, where no folder is: is that a
    /// series with hidden volumes, which it joins then?
    fn series_folder_moving(&self, _new_rel: &str) -> bool {
        false
    }
    /// A library folder was moved inside the library. `joins`: what
    /// [`Self::series_folder_moving`] said before.
    fn series_folder_moved(&self, _old_rel: &str, _new_rel: &str, _joins: bool) {}
    /// A PUT of a plain `.mokuro` has staged its body at `staged` and checked it (size,
    /// digest), and is about to publish it as `dest`. The one hook that runs BEFORE the
    /// write: the server may rewrite the staged file (critique C5: it puts Bunko's
    /// `ocr_engine` block back on a main an older reader regenerated without it). Called
    /// under `dest`'s write lock; blocking; it must leave a readable file at `staged`.
    fn ocr_sidecar_staged(&self, _dest: &Path, _staged: &Path) {}
    /// A volume's primary sidecar (`<stem>.mokuro[.gz]` with its archive `cbz` beside it) is
    /// about to be deleted or moved away (0.5.2 `_remember_primary_uuid`). Called BEFORE
    /// the file goes, so the server can read the volume id out of it.
    fn primary_sidecar_leaving(&self, _rel: &str, _sidecar: &Path, _cbz: &Path) {}

    /// The texts beside the library archive `cbz` that Bunko wrote for that volume under a
    /// number (`V_1.mokuro`): they go with it. Each with what it was before it was read. Asked
    /// before anything is locked, as a storage elsewhere can take long. An error when that does
    /// not give one now.
    fn numbered_texts(&self, _cbz: &Path) -> io::Result<Vec<(PathBuf, Meta)>> {
        Ok(Vec::new())
    }
    /// Library paths (a `.cbz`, or a whole folder) a DELETE or MOVE took away: cancel their
    /// OCR.
    fn archives_removed(&self, _paths: &[PathBuf]) {}
    /// A library `.cbz` is now in place (PUT, or MOVE/COPY into place): queue its OCR.
    fn archive_arrived(&self, _cbz: &Path) {}
    /// A file MOVE is about to rename the library `.cbz` `from` to the library `.cbz`
    /// `to`. Called BEFORE the rename, under both paths' write locks, with `to`'s folder
    /// in place. The guard it returns is dropped right after `archive_moved` ran, or as
    /// soon as the rename failed (no `archive_moved` then): the archive is under `to`
    /// for a moment before `archive_moved` runs, and a store's change event may already
    /// have announced it there.
    fn archive_moving(&self, _from: &Path, _to: &Path) -> HookGuard {
        HookGuard::default()
    }
    /// A file MOVE renamed the library `.cbz` `from` to the library `.cbz` `to` (its
    /// sidecars stay where they are). Called right after the rename, under both paths'
    /// write locks, before `archives_removed`.
    fn archive_moved(&self, _from: &Path, _to: &Path) {}
    /// After `archive_arrived` for a PUT only: the follow-up headers, if any OCR is owed.
    /// `series` is the archive's parent relative to the library (`.` for a loose root
    /// file), `volume` its stem.
    fn put_follow_up(&self, _cbz: &Path, _series: &str, _volume: &str) -> Option<PutFollowUp> {
        None
    }
    /// Something under the library changed through DAV (physical paths). The PROPFIND
    /// cache is already invalidated; this is for the library index / metadata scheduler.
    fn library_changed(&self, _paths: &[PathBuf]) {}
}

/// Hooks that do nothing (tests, or a server with no database attached).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHooks;

impl DavHooks for NoHooks {}
