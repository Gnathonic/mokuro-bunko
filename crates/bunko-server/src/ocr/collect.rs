//! Installing a finished sidecar (spec ocr-scheduling §11.2, OCR-WORKER "Collection").
//!
//! Runs on a helper thread, never on the scheduler: archive-still-current check, the
//! result's sha256, JSON validity, normalisation (title, volume, uuids, `ocr_engine`
//! stamp), the move beside the archive under the DAV write lock (or the generation
//! upgrade's swap), provenance, audit, metadata recompile. Nothing here may fail an
//! OCR result for a database error: those are logged and swallowed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bunko_core::generations::Generation;
use bunko_db::{AuditDetails, Database, NewAuditEvent, OcrSidecar};
use bunko_store::{Durability, Mode, Origin, Version, WriteIntent, fs};
use serde_json::{Map, Value};
use sha2::Digest;

use super::owed::{listed_sidecar_paths, sidecar_paths};
use super::types::{Job, LibraryFacts, PathLocks, Stamp, stamp_of};

/// Everything one installation needs, owned (it crosses to a helper thread).
pub struct CollectRequest {
    pub job: Job,
    pub row: Generation,
    pub rows: Vec<Generation>,
    pub library: PathBuf,
    pub inbox: PathBuf,
    /// The finished sidecar on disk (`<storage>/.processing/<sid>/<claim>/<name>`).
    pub result: PathBuf,
    /// What the processor announced (`volume_done.sidecar_sha256`, or the upload's own).
    pub expected_sha256: Option<String>,
    /// The archive as the claim / the processor's verified download pinned it.
    pub stamp: Option<Stamp>,
    pub machine: String,
    pub account: Option<String>,
    pub runner_build: Option<String>,
    pub pages: Option<i64>,
    pub failed_pages: Option<i64>,
    pub generator: String,
    pub db: Option<Arc<Database>>,
    pub facts: Arc<dyn LibraryFacts>,
    pub locks: PathLocks,
    pub sid: String,
    pub claim: String,
    pub congestion: Option<Map<String, Value>>,
    pub upgrade: Option<Arc<super::upgrade::Upgrade>>,
}

impl CollectRequest {
    /// The archive `cbz` is still the one the claim read.
    fn archive_stands(&self, cbz: &Path) -> bool {
        still_the_archive(cbz, self.stamp)
    }
}

/// `cbz` is there, and the one `stamp` pinned.
pub(crate) fn still_the_archive(cbz: &Path, stamp: Option<Stamp>) -> bool {
    match stamp {
        Some(stamp) => stamp_of(cbz) == Some(stamp),
        None => fs::is_file(cbz),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Installed at this path.
    Installed(PathBuf),
    /// A real failure of the volume (bad JSON, no sidecar, move failed).
    Failed(String),
    /// The archive changed under the claim: give the job back unrecorded.
    Discarded,
    /// The destination is locked by a WebDAV write: retry the job this scan.
    Busy(String),
    /// A remote library store did not take the result (offline, or a write it cannot
    /// do yet), or the archive itself is locked by a WebDAV write ([`locked`]): not a
    /// failure of the volume; the job goes back to the queue and is tried again next scan
    /// (spec §3.5: the queue holds, nothing is recorded).
    Held(String),
    /// A sidecar arrived at the destination while the job ran (a reader's rename, a
    /// person's upload) and stays: the result is discarded, nothing is recorded, and
    /// the next walk finds the row done.
    Superseded(String),
}

/// Why a result was discarded for a volume where nothing may be written: a frozen
/// case-variant group, or a name another volume owns.
pub const SHADOWED: &str = "the volume is in a case-variant group (frozen until it is merged by hand) or its name is another volume's; the result was discarded";

/// Why a result was discarded for a file already at its destination.
pub const SUPERSEDED: &str = "a sidecar was already at the destination; the result was discarded";

/// What is at a result's destination: nothing, a file that stays, or Bunko's own older
/// output that the result replaces (on a remote store, exactly the version read).
pub(crate) enum Existing {
    Absent,
    Keep,
    Replace(Option<Version>),
}

/// Never `<stem>_<n>.mokuro` beside a file already there (a reader's rename moved a
/// volume's sidecars in during the job, a person uploaded one): only Bunko's own sealed
/// output of the same engine at a lower revision is replaced
/// ([`super::upgrade::superseded_own_output`]); anything else is kept, and so is a
/// `.gz` alone (the result would sit beside it as a second copy).
///
/// What is there is decided from a fresh listing of the folder, never by opening the
/// names: an entry listed in another spelling of either name (or a folder of that
/// name) is kept, so a host that would open it (casefold, APFS, NTFS) and one that
/// would not (a case-sensitive disk, a remote store) answer alike. The caller holds
/// the write lock of `plain` and resolved `plain`/`gz` under it.
pub(crate) fn reconcile_existing(
    plain: &Path,
    gz: &Path,
    result: Option<&(String, u32)>,
) -> Existing {
    let directory = plain.parent().unwrap_or_else(|| Path::new(""));
    let Some(listed) = bunko_library::sidecar::Listed::of(directory) else {
        return Existing::Keep;
    };
    let name_of = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string()
    };
    let (plain_name, gz_name) = (name_of(plain), name_of(gz));
    let taken_otherwise = |name: &str| {
        let fold = bunko_core::names::fold_name(name);
        listed.entries().any(|(n, dir)| {
            (n != name || dir) && (n == name || bunko_core::names::fold_name(n) == fold)
        })
    };
    if taken_otherwise(&plain_name) || taken_otherwise(&gz_name) {
        return Existing::Keep;
    }
    if !listed.files.contains(&plain_name) {
        return if listed.files.contains(&gz_name) {
            Existing::Keep
        } else {
            Existing::Absent
        };
    }
    let Some(meta) = fs::metadata(plain).ok() else {
        return Existing::Keep;
    };
    let Some((engine, revision)) = result else {
        return Existing::Keep;
    };
    let remote = bunko_store::store_for(plain).filter(|s| s.caps().remote);
    let max = bunko_library::sidecar::MAX_SIDECAR_BYTES;
    let bytes = match (remote, meta.version()) {
        (Some(store), Some(version)) => store
            .local_path(plain, Some(version))
            .ok()
            .and_then(|pinned| bunko_library::sidecar::read_capped(pinned.path(), max).ok()),
        (Some(_), None) => None,
        (None, _) => bunko_library::sidecar::read_capped(plain, max).ok(),
    };
    match bytes {
        Some(b) if super::upgrade::superseded_own_output(&b, engine, *revision) => {
            Existing::Replace(meta.version().cloned())
        }
        _ => Existing::Keep,
    }
}

#[derive(Debug)]
pub struct CollectDone {
    pub job: Job,
    pub sid: String,
    pub claim: String,
    pub outcome: Outcome,
    pub congestion: Option<Map<String, Value>>,
}

/// `/mokuro-reader/<rel>` of a library path (the audit target).
fn target_of(library: &Path, path: &Path) -> String {
    match crate::ocr::types::rel_of(library, path) {
        Some(rel) => format!("{}{rel}", bunko_proto::ARCHIVES_ROOT),
        None => path.to_string_lossy().into_owned(),
    }
}

pub fn audit_rejected(req: &CollectRequest, reason: &str) {
    let Some(db) = &req.db else { return };
    let cbz = req.job.path(&req.library);
    let (plain, _) = sidecar_paths(&cbz, &req.row.sidecar_suffix());
    let target = target_of(&req.library, &plain);
    let details = AuditDetails::new()
        .with("generation", req.row.name.clone())
        .with("generation_id", req.row.id.clone())
        .with("machine", req.machine.clone())
        .with("engine", req.row.engine.clone())
        .with("reason", reason.chars().take(500).collect::<String>());
    let event = NewAuditEvent::new("ocr_sidecar_rejected")
        .actor(req.account.as_deref())
        .target_type("sidecar")
        .target_path(&target)
        .details(details);
    if let Err(e) = db.log_audit_event(&event) {
        tracing::warn!("could not audit a rejected sidecar: {e}");
    }
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn sidecar_volume_uuid(path: &Path) -> Option<String> {
    let loaded = bunko_library::sidecar::load_sidecar(path);
    loaded
        .data?
        .get("volume_uuid")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `volume_uuid_for(cbz, row)`: the primary's, the remembered one, the oldest layer's,
/// else the reader's deterministic id of `<Series>/<Volume>`.
pub fn volume_uuid_for(
    cbz: &Path,
    row: &Generation,
    rows: &[Generation],
    library: &Path,
    inbox: &Path,
    db: Option<&Database>,
) -> String {
    if !row.primary {
        for suffix in [".mokuro", ".mokuro.gz"] {
            if let Some(found) =
                bunko_library::sidecar::sibling(cbz, suffix).and_then(|p| sidecar_volume_uuid(&p))
            {
                return found;
            }
        }
    }
    if let (Some(db), Some(rel)) = (db, crate::ocr::types::rel_of(library, cbz))
        && let Ok(Some(found)) = db.remembered_volume_uuid(&rel)
    {
        return found;
    }
    let mut found: Vec<(f64, String)> = Vec::new();
    for other in rows {
        if other.primary || other.id == row.id {
            continue;
        }
        let Some((plain, gz)) = listed_sidecar_paths(cbz, &other.sidecar_suffix()) else {
            continue;
        };
        for candidate in [plain, gz] {
            let Some(uuid) = sidecar_volume_uuid(&candidate) else {
                continue;
            };
            let Some(mtime) = fs::metadata(&candidate)
                .ok()
                .and_then(|m| m.modified().ok())
            else {
                continue;
            };
            let secs = mtime
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64());
            found.push((secs, uuid));
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if let Some((_, uuid)) = found.into_iter().next() {
        return uuid;
    }
    let series = bunko_layout::sidecar::derive_series_name(cbz, library, inbox);
    let stem = cbz
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    bunko_layout::sidecar::deterministic_uuid(&format!("{series}/{stem}"))
}

/// Move `from` to `to`: a publish (a rename on a local library), or a copy into a temp
/// file beside `to` then a publish when the store cannot take `from` as it is (a local
/// library on another filesystem: the rename's `CrossesDevices`). `intent` is what the
/// store is told about the write.
///
/// A store that refused the write itself ([`refused_now`], [`refused_there`], or a
/// conflict) is answered with that refusal: a copy would be refused the same way, and its
/// error would hide the real one. Neither is a copy tried when `from` is gone after the
/// publish.
pub fn move_into_place(from: &Path, to: &Path, intent: &WriteIntent) -> std::io::Result<()> {
    let first = match fs::publish(from, to, intent) {
        Ok(_) => return Ok(()),
        Err(e) => e,
    };
    if refused_now(&first)
        || refused_there(to, &first)
        || bunko_store::is_conflict(&first)
        || !fs::is_file(from)
    {
        return Err(first);
    }
    let tmp = to.with_file_name(format!(
        ".{}.part",
        to.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    fs::copy(from, &tmp)?;
    if let Err(e) = fs::publish(&tmp, to, intent) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    let _ = fs::remove_file(from);
    Ok(())
}

/// The store refused a write for now, not for its content: this Bunko is still
/// claiming the library or another one holds it, the provider is out, throttled or
/// full, or its sign-in expired. The result is good; the job runs again later.
pub fn refused_now(e: &std::io::Error) -> bool {
    use bunko_store::ErrorClass as C;
    matches!(
        bunko_store::classify(e),
        C::LeaseClaiming { .. }
            | C::LeaseHeld
            | C::Unavailable { .. }
            | C::NeedsAuth
            | C::StorageFull
            | C::TransferQuota { .. }
    )
}

/// A remote store did not take the file at `dest`, and not because it cannot write now:
/// its provider refuses the name, or the file for another reason that stays, or the store
/// works (a health the scheduler claims in), holds the library, and the file was refused
/// after all its tries (a folder that refuses writes).
/// Running the job again at once would only be refused again, so it is a failure, with
/// its record and growing back-off.
pub fn refused_there(dest: &Path, e: &std::io::Error) -> bool {
    use bunko_store::{ErrorClass, Health};
    let class = bunko_store::classify(e);
    bunko_store::store_for(dest).is_some_and(|s| {
        s.caps().remote
            && match class {
                ErrorClass::InvalidName => true,
                // The provider's own answer, not trouble on this machine.
                ErrorClass::Other => e.get_ref().is_some_and(|e| e.is::<bunko_remote::BErr>()),
                ErrorClass::Unavailable { retry_after: None } => {
                    matches!(
                        s.health(),
                        Health::Online | Health::Syncing { .. } | Health::Suspect
                    ) && !s.claiming()
                }
                _ => false,
            }
    })
}

/// Nothing is installed for the archive `cbz` while a WebDAV write holds the lock of
/// `path`. Another archive on its way over `cbz` can take long, and this one would be read
/// again and again meanwhile: so not in this scan.
pub(crate) fn locked(path: &Path, cbz: &Path) -> Outcome {
    let why = format!("{} is locked by a WebDAV write", path.display());
    match path == cbz {
        true => Outcome::Held(why),
        false => Outcome::Busy(why),
    }
}

/// DAV write locks that are held.
pub(super) type Guards = Vec<Box<dyn Send>>;

/// Try the DAV write locks of both paths for a while: most writes in flight are short. None
/// is held while the other is waited for. The error is the path that stayed locked.
fn lock_both<'a>(
    locks: &PathLocks,
    a: &'a Path,
    b: &'a Path,
) -> Result<[Box<dyn Send>; 2], &'a Path> {
    let both = || {
        let first = locks.try_lock(a).ok_or(a)?;
        Ok([first, locks.try_lock(b).ok_or(b)?])
    };
    for _ in 0..50 {
        if let Ok(guards) = both() {
            return Ok(guards);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    both()
}

/// Install one result.
// unmounted: the cleanup removes the result's `.processing` spool directory.
#[allow(clippy::disallowed_methods)]
pub fn run(req: CollectRequest) -> CollectDone {
    let outcome = install(&req);
    match &outcome {
        Outcome::Installed(_) => {}
        Outcome::Discarded => audit_rejected(&req, super::sched::DISCARDED),
        Outcome::Failed(reason)
        | Outcome::Busy(reason)
        | Outcome::Held(reason)
        | Outcome::Superseded(reason) => audit_rejected(&req, reason),
    }
    if !matches!(outcome, Outcome::Installed(_)) {
        let _ = std::fs::remove_file(&req.result);
    }
    if let Some(dir) = req.result.parent() {
        let _ = std::fs::remove_dir_all(dir);
        if let Some(session_dir) = dir.parent() {
            let _ = std::fs::remove_dir(session_dir);
        }
    }
    CollectDone {
        job: req.job.clone(),
        sid: req.sid.clone(),
        claim: req.claim.clone(),
        outcome,
        congestion: req.congestion.clone(),
    }
}

fn install(req: &CollectRequest) -> Outcome {
    let cbz = req.job.path(&req.library);
    // 1. The archive is still the one the claim read.
    if !req.archive_stands(&cbz) {
        return Outcome::Discarded;
    }
    let row = &req.row;
    // 2. The bytes are the ones announced.
    // unmounted: the result is in the `.processing` spool.
    #[allow(clippy::disallowed_methods)]
    let arrived = req.result.is_file();
    if !arrived {
        return Outcome::Failed(format!("no valid {} sidecar generated", row.name));
    }
    if let Some(expected) = &req.expected_sha256 {
        match sha256_file(&req.result) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
            Ok(_) => {
                return Outcome::Failed(format!(
                    "the {} sidecar that arrived does not match the sha256 its processor announced",
                    row.name
                ));
            }
            Err(e) => {
                return Outcome::Failed(format!("the {} sidecar could not be read: {e}", row.name));
            }
        }
    }
    // 3. Facts before normalisation (the runner's own `ocr_engine` block).
    let loaded = bunko_library::sidecar::load_sidecar(&req.result);
    let Some(data) = loaded.data else {
        return Outcome::Failed(format!(
            "the {} sidecar it wrote is not readable JSON",
            row.name
        ));
    };
    let facts_pages = data
        .get("pages")
        .and_then(|p| p.as_array())
        .map(|a| a.len() as i64);
    let engine_block = data.get("ocr_engine").and_then(|b| b.as_object());
    let block_str = |k: &str| {
        engine_block
            .and_then(|b| b.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let detector = block_str("detector").or_else(|| Some(row.effective_detector().to_string()));
    let precision =
        block_str("precision").or_else(|| row.precision_applies().then(|| row.precision.clone()));
    drop(data);
    // 4. Normalise.
    let series_name = bunko_layout::sidecar::derive_series_name(&cbz, &req.library, &req.inbox);
    let volume_uuid = volume_uuid_for(
        &cbz,
        row,
        &req.rows,
        &req.library,
        &req.inbox,
        req.db.as_deref(),
    );
    let stamp = (!row.primary).then(|| bunko_layout::sidecar::LayerStamp {
        engine: row.engine.clone(),
        generator: req.generator.clone(),
        generation: row.name.clone(),
    });
    let norm = bunko_layout::sidecar::Normalization {
        series_name,
        volume: req.job.volume().to_string(),
        volume_uuid,
        stamp,
        // `ocr_engine.created`: when this library installed the file (inside the seal).
        created: Some(bunko_sched::py::iso_utc(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
        )),
    };
    if let Err(e) = bunko_layout::sidecar::normalize_sidecar_file(&req.result, &norm) {
        return Outcome::Failed(format!(
            "the {} sidecar it wrote is not readable JSON ({e})",
            row.name
        ));
    }
    // D4's proof that the file is Bunko's own output: the content seal
    // (`ocr_engine.seal`), set before it leaves the spool. Taken AFTER normalisation,
    // which stamps `generation` into a layer's block (the block is inside the seal). It
    // travels with the file, so any Bunko or reader can check it; an edit of the pages
    // or the block breaks it, a rename or a re-serialisation does not.
    if let Err(e) = bunko_layout::seal::seal_sidecar_file(&req.result) {
        return Outcome::Failed(format!("the {} sidecar could not be sealed: {e}", row.name));
    }
    // 5. Into place, under the DAV write lock. Never into a frozen case-variant group,
    // in any folder on the way (the volume's own folder is the listing's below).
    if bunko_library::fsutil::frozen_path(&req.library, &cbz).is_some() {
        return Outcome::Superseded(SHADOWED.into());
    }
    let mut mode = None;
    // Until the result is in place and recorded: a DELETE of the volume waits for the
    // archive's, and takes both along.
    let guards: Guards;
    let destination = if req.job.upgrade {
        match super::upgrade::swap_in_generated(req, &cbz) {
            Ok((path, swapped, held)) => {
                guards = held;
                if swapped == super::upgrade::Swapped::EditedMainLayer {
                    mode = Some("edited-main-layer");
                }
                path
            }
            Err(outcome) => return outcome,
        }
    } else {
        // The spelling the folder lists (a client's `v.mokuro` for `V.cbz` is this
        // volume's primary on every host): never a second spelling beside it.
        let Some((plain, gz)) = listed_sidecar_paths(&cbz, &row.sidecar_suffix()) else {
            return Outcome::Superseded(SHADOWED.into());
        };
        // The archive's lock too: a DELETE of the volume always holds that one, but not
        // always the text's.
        guards = match lock_both(&req.locks, &cbz, &plain) {
            Ok(both) => both.into(),
            Err(path) => return locked(path, &cbz),
        };
        // Whoever held a lock may have deleted the volume, or put another in its place.
        if !req.archive_stands(&cbz) {
            return Outcome::Discarded;
        }
        // Under the lock, from a fresh listing: a client's upload that landed while the
        // lock was awaited (in any spelling) is the volume's sidecar now, and stays.
        match listed_sidecar_paths(&cbz, &row.sidecar_suffix()) {
            None => return Outcome::Superseded(SHADOWED.into()),
            Some(now) if now != (plain.clone(), gz.clone()) => {
                return Outcome::Superseded(SUPERSEDED.into());
            }
            Some(_) => {}
        }
        let result_facts = bunko_library::sidecar::read_capped(
            &req.result,
            bunko_library::sidecar::MAX_SIDECAR_BYTES,
        )
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .as_ref()
        .and_then(super::upgrade::engine_of);
        let (mode, durability) = match reconcile_existing(&plain, &gz, result_facts.as_ref()) {
            Existing::Absent => {
                // A storage can hold a volume and take no new file of such a name. Asked
                // now: a Deferred write is refused when nobody listens any more.
                if let Err(e) = fs::takes_name(&plain)
                    && bunko_store::classify(&e) == bunko_store::ErrorClass::InvalidName
                {
                    return Outcome::Failed(format!(
                        "the storage does not take the {} sidecar as {}: {e}",
                        row.name,
                        plain.display()
                    ));
                }
                (Mode::CreateNew, Durability::Deferred)
            }
            Existing::Keep => {
                // The census owed this result for what it judged at `plain`; what is
                // there is judged again, on its bytes.
                if let Some(up) = &req.upgrade {
                    up.refresh_sidecar(&plain);
                }
                return Outcome::Superseded(SUPERSEDED.into());
            }
            Existing::Replace(base) => (Mode::Replace { base }, Durability::Sync),
        };
        let dest = plain;
        let intent = WriteIntent::new(
            mode,
            Origin::Ocr {
                claim: req.claim.clone(),
            },
            durability,
        );
        if let Err(e) = move_into_place(&req.result, &dest, &intent) {
            if bunko_store::store_for(&dest).is_some_and(|s| s.caps().remote)
                && !refused_there(&dest, &e)
            {
                return Outcome::Held(format!(
                    "the cloud library did not take the {} sidecar: {e}",
                    row.name
                ));
            }
            return Outcome::Failed(format!(
                "could not move the {} sidecar to {}: {e}",
                row.name,
                dest.display()
            ));
        }
        dest
    };
    // 6. Provenance + audit; 7. metadata.
    record_written(
        req,
        &cbz,
        &destination,
        Written {
            detector,
            precision,
            facts_pages,
            mode,
        },
    );
    drop(guards);
    req.facts.sidecar_installed(&cbz);
    Outcome::Installed(destination)
}

/// What one installation wrote, for its provenance row.
struct Written {
    detector: Option<String>,
    precision: Option<String>,
    facts_pages: Option<i64>,
    /// `edited-main-layer` for an EDITED main's new OCR written beside it.
    mode: Option<&'static str>,
}

fn record_written(req: &CollectRequest, cbz: &Path, sidecar: &Path, written: Written) {
    let Written {
        detector,
        precision,
        facts_pages,
        mode,
    } = written;
    let Some(db) = &req.db else { return };
    let (Some(sidecar_rel), Some(volume_key)) = (
        crate::ocr::types::rel_of(&req.library, sidecar),
        crate::ocr::types::rel_of(&req.library, cbz),
    ) else {
        return;
    };
    let archive = stamp_of(cbz);
    let pages = req.pages.or(facts_pages);
    let row = OcrSidecar {
        sidecar_path: sidecar_rel,
        volume_key,
        generation_id: req.row.id.clone(),
        generation_name: req.row.name.clone(),
        machine: req.machine.clone(),
        account: req.account.clone(),
        engine: Some(req.row.engine.clone()),
        detector: detector.clone(),
        precision: precision.clone(),
        runner_build: req.runner_build.clone(),
        pages,
        failed_pages: req.failed_pages,
        archive_size: archive.map(|a| a.0 as i64),
        archive_mtime_ns: archive.map(|a| a.1 as i64),
        written_at: String::new(),
    };
    if let Err(e) = db.record_ocr_sidecar(&row) {
        tracing::warn!(
            "could not record the provenance of {}: {e}",
            sidecar.display()
        );
    }
    let target = target_of(&req.library, sidecar);
    let details = AuditDetails::new()
        .with("generation", req.row.name.clone())
        .with("generation_id", req.row.id.clone())
        .with("machine", req.machine.clone())
        .with("engine", req.row.engine.clone())
        .with("detector", detector.map_or(Value::Null, Value::String))
        .with("precision", precision.map_or(Value::Null, Value::String))
        .with("pages", pages.map_or(Value::Null, Value::from))
        .with(
            "failed_pages",
            req.failed_pages.map_or(Value::Null, Value::from),
        )
        .with(
            "runner_build",
            req.runner_build.clone().map_or(Value::Null, Value::String),
        );
    let details = match mode {
        Some(mode) => details.with("mode", mode),
        None => details,
    };
    let event = NewAuditEvent::new("ocr_sidecar_written")
        .actor(req.account.as_deref())
        .target_type("sidecar")
        .target_path(&target)
        .details(details);
    if let Err(e) = db.log_audit_event(&event) {
        tracing::warn!("could not audit {}: {e}", sidecar.display());
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// The write locks while a client's DELETE is at work when the result comes. It has
    /// ended (`end`) by the next try.
    struct Deleting {
        /// What the DELETE holds.
        held: Vec<PathBuf>,
        end: Box<dyn Fn() + Send + Sync>,
        over: AtomicBool,
    }

    impl bunko_library::service::PathWriteLocks for Deleting {
        fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
            if self.held.iter().any(|h| h == path) && !self.over.swap(true, Ordering::SeqCst) {
                (self.end)();
                return None;
            }
            Some(Box::new(()))
        }
    }

    /// A result for `S/V.cbz` with `text`, handed over under `locks`.
    fn install_under(library: &Path, text: &str, locks: PathLocks) -> Outcome {
        let dir = tempfile::tempdir().unwrap();
        let result = dir.path().join("c-1/result.mokuro");
        std::fs::create_dir(result.parent().unwrap()).unwrap();
        std::fs::write(&result, text).unwrap();
        let row = bunko_core::generations::default_generation("g-1");
        run(CollectRequest {
            job: Job::new("S/V.cbz", &row.id),
            rows: vec![row.clone()],
            row,
            library: library.to_path_buf(),
            inbox: library.join("inbox"),
            result,
            expected_sha256: None,
            stamp: stamp_of(&library.join("S/V.cbz")),
            machine: "local".into(),
            account: None,
            runner_build: None,
            pages: None,
            failed_pages: None,
            generator: "mokuro-bunko test".into(),
            db: None,
            facts: Arc::new(super::super::types::FileFacts),
            locks,
            sid: "s-1".into(),
            claim: "c-1".into(),
            congestion: None,
            upgrade: None,
        })
        .outcome
    }

    fn install_during(library: &Path, held: &[&str], end: impl Fn() + Send + Sync + 'static) {
        let locks = Deleting {
            held: held.iter().map(|p| library.join(p)).collect(),
            end: Box::new(end),
            over: AtomicBool::new(false),
        };
        let done = install_under(
            library,
            r#"{"version":"0.2.5","pages":[]}"#,
            Arc::new(locks),
        );
        assert_eq!(done, Outcome::Discarded);
        let left = std::fs::read_dir(library.join("S")).unwrap();
        let left: Vec<_> = left.map(|e| e.unwrap().file_name()).collect();
        assert!(!left.contains(&"V.mokuro".into()), "{left:?}");
    }

    /// A result that waits while its volume is deleted is not written, also when another
    /// volume has the name by then.
    #[test]
    fn a_result_is_not_written_for_a_volume_deleted_while_it_waited() {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().to_path_buf();
        std::fs::create_dir(library.join("S")).unwrap();
        let cbz = library.join("S/V.cbz");
        // A volume's DELETE holds the archive only.
        std::fs::write(&cbz, "one").unwrap();
        let gone = cbz.clone();
        install_during(&library, &["S/V.cbz"], move || {
            std::fs::remove_file(&gone).unwrap()
        });
        // A series' DELETE holds all of it.
        std::fs::write(&cbz, "one").unwrap();
        let anew = cbz.clone();
        install_during(&library, &["S/V.cbz", "S/V.mokuro"], move || {
            std::fs::remove_dir_all(anew.parent().unwrap()).unwrap();
            std::fs::create_dir(anew.parent().unwrap()).unwrap();
            std::fs::write(&anew, "another").unwrap();
        });
    }

    /// The write locks, and what the sidecar held when each was given back.
    struct Watching {
        sidecar: PathBuf,
        given_back: Arc<parking_lot::Mutex<Vec<(PathBuf, String)>>>,
    }

    struct Watched {
        path: PathBuf,
        locks: Watching,
    }

    impl Drop for Watched {
        fn drop(&mut self) {
            let text = std::fs::read_to_string(&self.locks.sidecar).unwrap_or_default();
            let mut given_back = self.locks.given_back.lock();
            given_back.push((self.path.clone(), text));
        }
    }

    impl bunko_library::service::PathWriteLocks for Watching {
        fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
            Some(Box::new(Watched {
                path: path.to_path_buf(),
                locks: Watching {
                    sidecar: self.sidecar.clone(),
                    given_back: self.given_back.clone(),
                },
            }))
        }
    }

    /// The archive is locked until the result is in place, whether that is a new file or
    /// takes the place of an older result: its DELETE waits, and takes the new file along.
    #[test]
    fn the_archive_stays_locked_until_the_result_is_there() {
        let revision = bunko_layout::sidecar::engine_revision("hayai-nova");
        assert!(revision > 1);
        let result = |revision: u32| {
            format!(
                r#"{{"version":"0.2.5","ocr_engine":{{"id":"hayai-nova","revision":{revision}}},"pages":[]}}"#
            )
        };
        for older in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let library = dir.path().to_path_buf();
            std::fs::create_dir(library.join("S")).unwrap();
            let (cbz, plain) = (library.join("S/V.cbz"), library.join("S/V.mokuro"));
            std::fs::write(&cbz, "one").unwrap();
            if older {
                let mut v = bunko_layout::json::Value::parse(&result(1)).unwrap();
                std::fs::write(&plain, bunko_layout::seal::seal(&mut v).unwrap()).unwrap();
            }
            let given_back = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let locks = Watching {
                sidecar: plain.clone(),
                given_back: given_back.clone(),
            };
            let done = install_under(&library, &result(revision), Arc::new(locks));
            assert_eq!(done, Outcome::Installed(plain.clone()), "{older}");
            let new = std::fs::read_to_string(&plain).unwrap();
            let mut given_back = given_back.lock().clone();
            given_back.sort();
            assert_eq!(given_back, [(cbz, new.clone()), (plain, new)], "{older}");
        }
    }
}
