//! Compiling, publishing and updating the reader's metadata files
//! (`metadata/service.py`), minus the timers: the server owns scheduling
//! (tokio) and calls [`MetadataService::recompile_all`] /
//! [`MetadataService::recompile_series`] when its debounce fires. The debounce
//! *policy* is here ([`DebouncePolicy`], [`Debouncer`]) so both agree.
//!
//! Locking mirrors 0.5.2: `pass_lock` guards each series' read-merge-publish
//! critical section (a full pass takes it PER SERIES so a waiting PUT gets in
//! between series), `full_pass_lock` keeps full passes from interleaving.
//! Hooks fire outside `pass_lock`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bunko_store::{Health, fs};
use parking_lot::{Mutex, MutexGuard};

use crate::compat::normalize_volume_title_key;
use crate::compiler::{
    SeriesFolder, archive_names, compile_series_volumes, empty_folders_where, iter_series_folders,
    volume_key_for,
};
use crate::fsutil;
use crate::paths::{CATALOG_FILE_NAME, SERIES_FILE_NAME};
use crate::schema::{
    FACTLESS_UPDATED_AT, SeriesFacts, SeriesIndexData, VolumeEntry, dump_catalog_file,
    dump_series_file,
};
use crate::store::{CatalogSeriesRow, MetadataStore, SeriesFactsRow, StoreError};
use crate::update::{
    MAX_UNKNOWN_OFFSETS, MAX_UNKNOWN_UUID_CHARS, SeriesUpdate as ParsedUpdate, StoredSeries,
    merge_series_update, parse_series_update,
};

/// Timing policy of the metadata service (0.5.2's fixed constants).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DebouncePolicy {
    /// Quiet period before a scheduled pass fires.
    pub debounce: Duration,
    /// A pending pass never drifts more than this past its first scheduling.
    pub max_debounce: Duration,
    /// Self-reschedule after a busy path; the first wait after an unwritable file or an
    /// unreadable root (doubled per failed full pass, up to `periodic_rescan`).
    pub retry_delay: Duration,
    /// First full pass after startup.
    pub startup_delay: Duration,
    /// Periodic full pass (routed through the debounced path).
    pub periodic_rescan: Duration,
    /// How long a PUT waits for the pass lock before answering 503.
    pub update_lock_timeout: Duration,
}

impl Default for DebouncePolicy {
    fn default() -> Self {
        Self {
            debounce: Duration::from_secs(10),
            max_debounce: Duration::from_secs(60),
            retry_delay: Duration::from_secs(5),
            startup_delay: Duration::from_secs(20),
            periodic_rescan: Duration::from_secs(6 * 3600),
            update_lock_timeout: Duration::from_secs(10),
        }
    }
}

/// `Retry-After` sent with the busy 503.
pub const BUSY_RETRY_AFTER_SECONDS: u64 = 30;

/// The capped-debounce state of ONE timer (the full pass, or one series'
/// timer keyed by `normalize_volume_title_key`).
///
/// Usage: on every trigger call [`Debouncer::schedule`] and (re)arm the timer
/// with the returned delay, cancelling the previous one; when the timer fires
/// call [`Debouncer::fired`] and run the pass.
#[derive(Debug, Clone, Default)]
pub struct Debouncer {
    deadline: Option<Instant>,
}

impl Debouncer {
    /// The delay to arm the timer with. `delay` overrides the base debounce
    /// (e.g. the 5 s retry); never past `first schedule + max_debounce`.
    pub fn schedule(
        &mut self,
        policy: &DebouncePolicy,
        now: Instant,
        delay: Option<Duration>,
    ) -> Duration {
        let deadline = *self.deadline.get_or_insert(now + policy.max_debounce);
        let base = delay.unwrap_or(policy.debounce);
        base.min(deadline.saturating_duration_since(now))
    }

    /// The timer fired: the next schedule starts a fresh cap window.
    pub fn fired(&mut self) {
        self.deadline = None;
    }

    pub fn is_pending(&self) -> bool {
        self.deadline.is_some()
    }
}

/// Callbacks into the server. All fire outside the pass lock.
pub trait MetadataHooks: Send + Sync {
    /// The service wants a (debounced) full pass, e.g. `Some(5 s)` after a
    /// busy path or an unreadable library root.
    fn schedule_regeneration(&self, delay: Option<Duration>) {
        let _ = delay;
    }
    /// The disk or the store refused something: the service wants a full pass in
    /// `delay`, however long that is (the debounce's cap does not apply). Any full pass
    /// before then replaces it.
    fn schedule_retry(&self, delay: Duration) {
        self.schedule_regeneration(Some(delay));
    }
    /// One or more compiled files changed on disk (invalidate the library
    /// index, refresh PROPFIND caches). Must not trigger a regeneration.
    fn on_published(&self) {}
    /// An accepted update introduced or changed external ids (community
    /// fetch nudge).
    fn on_external_ids_changed(&self, series_key: &str) {
        let _ = series_key;
    }
}

/// Hooks that do nothing.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHooks;

impl MetadataHooks for NoHooks {}

/// The WebDAV per-path write lock the compiled files share with uploads and
/// MOVEs (0.5.2 `path_write_lock`). `try_lock` returns a guard (released on
/// drop) or `None` when the path or an ancestor is busy.
pub trait PathWriteLocks: Send + Sync {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>>;
}

/// No DAV layer: every path is free.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoPathLocks;

impl PathWriteLocks for NoPathLocks {
    fn try_lock(&self, _path: &Path) -> Option<Box<dyn Send>> {
        Some(Box::new(()))
    }
}

/// Why a compiled file was not written.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// A DAV write holds the path; retry on the next pass.
    #[error("path is locked by a WebDAV write: {0}")]
    Busy(PathBuf),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// `write_if_changed`: publish `data` unless the file already holds exactly
/// those bytes (clients key caches on size/mtime). `Ok(true)` when written.
pub fn write_if_changed(
    path: &Path,
    data: &[u8],
    locks: &dyn PathWriteLocks,
) -> Result<bool, WriteError> {
    let current = fs::metadata(path).ok();
    // Publish only over the version compared here (always `None` for a local file).
    let base = current.as_ref().and_then(|meta| meta.version().cloned());
    let same_length = current
        .as_ref()
        .is_some_and(|meta| meta.is_file() && meta.len() == data.len() as u64);
    if same_length && fs::read(path).is_ok_and(|current| current == data) {
        return Ok(false);
    }
    let _guard = locks
        .try_lock(path)
        .ok_or_else(|| WriteError::Busy(path.to_path_buf()))?;
    fsutil::atomic_write_bytes_with(path, data, base)?;
    Ok(true)
}

/// What became of a `series.json` update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeriesUpdate {
    /// Merged (also when nothing changed).
    Applied,
    /// Unparseable, or a folder name that is no series key.
    Invalid,
    /// No folder of that title holds a volume right now.
    NoFolder,
    /// The service is stopping.
    Stopped,
}

/// Where a `series.json` to merge comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A client PUT: a request, which may be refused.
    ClientPut,
    /// The cloud library: the user's own file. Merged whole, whatever it holds.
    Cloud,
}

/// Why a client update could not be applied.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    /// The pass lock was not acquired in time: answer 503 +
    /// `Retry-After: 30` ("Server is busy compiling metadata; retry shortly").
    #[error("pass lock not acquired within {0:?}")]
    Busy(Duration),
    /// Persisting the facts row failed.
    #[error(transparent)]
    Store(StoreError),
    /// The PUT adds shelf offsets for volumes the series does not have, more than one
    /// series may store: answer 413. Nothing of it was stored.
    #[error("too many shelf offsets for volumes the series does not have")]
    TooManyOffsets,
}

/// Something went wrong in a pass (storage); files may be partially updated,
/// which the next pass settles.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct PassError(#[from] pub StoreError);

fn wall_clock() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn facts_of(row: &SeriesFactsRow) -> SeriesFacts {
    SeriesFacts {
        external_ids: row.external_ids.clone(),
        titles: row.titles.clone(),
        synonyms: row.synonyms.clone(),
        tag: row.tag.clone(),
        unit: row.unit.clone(),
        updated_at: if row.facts_updated_at.is_empty() {
            FACTLESS_UPDATED_AT.to_owned()
        } else {
            row.facts_updated_at.clone()
        },
    }
}

fn index_of(row: &SeriesFactsRow) -> SeriesIndexData {
    SeriesIndexData {
        spine_offset: row.spine_offset.clone(),
        volume_offsets: row.volume_offsets.clone(),
    }
}

/// What one pass could not do because the disk or the store refused it. A busy path is
/// not among these: it frees itself, and is asked for again after `retry_delay`.
#[derive(Default)]
struct Refusals {
    paths: HashSet<PathBuf>,
    /// One of `paths` was not refused before, or not for this reason.
    new: bool,
    /// The store was not steady, so folders that look empty were left alone, or the
    /// metadata database failed: nothing to do with a path.
    unsteady: bool,
    /// The series whose `series.json` does not stand as compiled after this pass.
    unpublished: HashSet<String>,
    /// Folders at the root that could not be listed, as series keys.
    unreadable: HashSet<String>,
    /// A full pass found no series, or could not list the root to its end.
    blind: bool,
    /// The library root could be listed.
    saw_the_root: bool,
    /// [`Unpublished::seq`] when the pass began.
    began: u64,
}

/// What Bunko was doing when a path was refused.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Operation {
    List,
    Write,
    Remove,
}

/// The series whose metadata is known to lag behind their files, across passes: their
/// last publication failed, or a pass that should have covered them could not run.
#[derive(Default)]
struct Unpublished {
    /// By series key, with the `seq` it was noted at.
    keys: HashMap<String, u64>,
    /// A full pass could not run: every series, but those confirmed since.
    all: bool,
    confirmed: HashSet<String>,
    seq: u64,
}

/// The refusals that last, across passes.
#[derive(Default)]
struct Refused {
    /// Paths refused when last tried, with every operation and kind of error met since
    /// (each is a warning once). A complete full pass keeps only the paths it met again.
    known: HashMap<PathBuf, HashSet<(Operation, std::io::ErrorKind)>>,
    /// Full passes in a row that met a refusal.
    streak: u32,
}

/// Owns `<Series>/series.json` and the root `catalog.json`.
pub struct MetadataService {
    library_path: PathBuf,
    store: Arc<dyn MetadataStore>,
    hooks: Arc<dyn MetadataHooks>,
    locks: Arc<dyn PathWriteLocks>,
    policy: DebouncePolicy,
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    pass_lock: Mutex<()>,
    full_pass_lock: Mutex<()>,
    max_unknown_offsets: usize,
    refused: Mutex<Refused>,
    unpublished: Mutex<Unpublished>,
    stopped: AtomicBool,
}

impl MetadataService {
    pub fn new(
        library_path: impl Into<PathBuf>,
        store: Arc<dyn MetadataStore>,
        hooks: Arc<dyn MetadataHooks>,
        locks: Arc<dyn PathWriteLocks>,
        policy: DebouncePolicy,
    ) -> Self {
        Self {
            library_path: library_path.into(),
            store,
            hooks,
            locks,
            policy,
            clock: Box::new(wall_clock),
            pass_lock: Mutex::new(()),
            full_pass_lock: Mutex::new(()),
            max_unknown_offsets: MAX_UNKNOWN_OFFSETS,
            refused: Mutex::new(Refused::default()),
            unpublished: Mutex::new(Unpublished::default()),
            stopped: AtomicBool::new(false),
        }
    }

    /// Replace the wall clock (`time.time()`) used to clamp future stamps.
    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Box::new(clock);
        self
    }

    /// Replace [`MAX_UNKNOWN_OFFSETS`] (tests: a small library is then over it).
    pub fn with_max_unknown_offsets(mut self, max: usize) -> Self {
        self.max_unknown_offsets = max;
        self
    }

    pub fn library_path(&self) -> &Path {
        &self.library_path
    }

    pub fn policy(&self) -> &DebouncePolicy {
        &self.policy
    }

    pub fn store(&self) -> &Arc<dyn MetadataStore> {
        &self.store
    }

    fn retry_later(&self) {
        self.hooks
            .schedule_regeneration(Some(self.policy.retry_delay));
    }

    fn begin_pass(&self) -> Refusals {
        Refusals {
            began: self.unpublished.lock().seq,
            ..Refusals::default()
        }
    }

    /// Record what a pass over the series `asked` for (`None`: all) leaves unpublished.
    /// `ran`: it went through; otherwise none of them is confirmed.
    fn settle(&self, pass: &Refusals, asked: Option<&HashSet<String>>, ran: bool) {
        let mut state = self.unpublished.lock();
        state.seq += 1;
        let seq = state.seq;
        // One noted since the pass began (a PUT's, after the pass had been there) stays.
        let old = |at: &u64| *at <= pass.began;
        match asked {
            // What was pending is not confirmed by a library that looks empty.
            None if ran && pass.blind => {}
            None if ran => {
                state.keys.retain(|_, at| !old(at));
                state.all = false;
                state.confirmed.clear();
            }
            None => {
                state.all = true;
                state.confirmed.clear();
            }
            Some(asked) if ran => {
                state
                    .keys
                    .retain(|key, at| !(old(at) && asked.contains(key)));
                if state.all {
                    state.confirmed.extend(asked.iter().cloned());
                }
            }
            Some(asked) => {
                for key in asked {
                    state.confirmed.remove(key);
                    state.keys.insert(key.clone(), seq);
                }
            }
        }
        for key in &pass.unpublished {
            state.confirmed.remove(key);
            state.keys.insert(key.clone(), seq);
        }
    }

    /// Whether the `series.json` of `series_title` is known not to say yet what its
    /// folder holds: its last publication failed (a refused or busy path), or the pass
    /// that should have covered it could not run (an unreadable library, a failing
    /// database). False once it was published, found unchanged, or found to be gone.
    pub fn publication_pending(&self, series_title: &str) -> bool {
        let key = normalize_volume_title_key(series_title);
        let state = self.unpublished.lock();
        state.keys.contains_key(&key) || (state.all && !state.confirmed.contains(&key))
    }

    /// Note that `path` was refused; true when that is news (worth a warning): the path,
    /// or this operation or kind of error on it, since it was last accepted.
    fn refuse(
        &self,
        pass: &mut Refusals,
        path: &Path,
        operation: Operation,
        error: &std::io::Error,
    ) -> bool {
        pass.paths.insert(path.to_path_buf());
        let new = self
            .refused
            .lock()
            .known
            .entry(path.to_path_buf())
            .or_default()
            .insert((operation, error.kind()));
        pass.new |= new;
        new
    }

    /// `path` was written, or needed no writing: refused again, it is news again.
    fn accepted(&self, path: &Path) {
        self.refused.lock().known.remove(path);
    }

    /// Ask for the retry `pass` needs. The wait doubles with every full pass in a row
    /// that met a refusal (a folder of another user stays unwritable for months, and
    /// every retry walks the whole library) and starts over when something new is
    /// refused. `full`: this was a full pass; `complete`: it saw the whole library.
    fn retry_refused(&self, pass: &Refusals, full: bool, complete: bool) {
        let wanted = pass.unsteady || !pass.paths.is_empty();
        let streak = {
            let mut refused = self.refused.lock();
            if full && complete {
                refused.known.retain(|path, _| pass.paths.contains(path));
            }
            if pass.new {
                refused.streak = 1;
            } else if full && wanted {
                refused.streak = refused.streak.saturating_add(1);
            } else if full && complete {
                refused.streak = 0;
            }
            refused.streak.max(1)
        };
        if !wanted {
            return;
        }
        let mut delay = self
            .policy
            .retry_delay
            .saturating_mul(1 << (streak - 1).min(30))
            .min(self.policy.periodic_rescan);
        if pass.paths.is_empty() {
            // Only the store's state is in the way: 5 s would spin while it syncs.
            delay = delay.max(self.policy.max_debounce);
        }
        self.hooks.schedule_retry(delay);
    }

    fn row_for(&self, series_key: &str) -> Result<(SeriesFacts, SeriesIndexData), StoreError> {
        Ok(match self.store.series_facts(series_key)? {
            Some(row) => (facts_of(&row), index_of(&row)),
            None => (SeriesFacts::default(), SeriesIndexData::default()),
        })
    }

    /// Every series folder, or the error when the library root isn't readable
    /// (a transient mount failure must not read as "the library emptied").
    fn scan_folders(&self) -> std::io::Result<Vec<SeriesFolder>> {
        fs::read_dir(&self.library_path)?;
        Ok(iter_series_folders(&self.library_path))
    }

    /// [`Self::scan_folders`] for a pass: an unreadable root is a refusal.
    fn scan_for_pass(&self, pass: &mut Refusals) -> Option<Vec<SeriesFolder>> {
        match self.scan_folders() {
            Ok(folders) => {
                self.accepted(&self.library_path);
                pass.saw_the_root = true;
                Some(folders)
            }
            Err(error) => {
                if self.refuse(pass, &self.library_path, Operation::List, &error) {
                    tracing::warn!(library = %self.library_path.display(), %error, "[METADATA] library root unreadable, skipping pass");
                } else {
                    tracing::debug!(library = %self.library_path.display(), %error, "[METADATA] library root still unreadable, skipping pass");
                }
                None
            }
        }
    }

    fn publish_series(
        &self,
        folder: &SeriesFolder,
        facts: &SeriesFacts,
        index: &SeriesIndexData,
        volumes: &[VolumeEntry],
    ) -> Result<bool, WriteError> {
        // Never resurrect a folder deleted since the scan.
        if !fsutil::is_dir(&folder.path) {
            return Ok(false);
        }
        let data = dump_series_file(&folder.title, facts, index, volumes)
            .map_err(|error| WriteError::Io(std::io::Error::other(error)))?;
        // The spelling the folder lists (`Series.json`): never a second one beside it.
        let path = fsutil::spelled(&folder.path, SERIES_FILE_NAME);
        // Nothing is written in a frozen case-variant group (the series folder a member
        // of one, or two spellings of `series.json` in it).
        if fsutil::frozen_path(&self.library_path, &path).is_some() {
            return Ok(false);
        }
        write_if_changed(&path, &data, self.locks.as_ref())
    }

    fn publish_catalog(&self, entries: &[(String, SeriesFacts)]) -> Result<bool, WriteError> {
        let data = dump_catalog_file(entries)
            .map_err(|error| WriteError::Io(std::io::Error::other(error)))?;
        let path = fsutil::spelled(&self.library_path, CATALOG_FILE_NAME);
        if fsutil::frozen_path(&self.library_path, &path).is_some() {
            return Ok(false);
        }
        write_if_changed(&path, &data, self.locks.as_ref())
    }

    /// A scanned folder that is no folder now, and that nothing confirms was removed: the
    /// library does not list, or still lists it.
    fn lost_from_sight(&self, folder: &SeriesFolder) -> bool {
        !fsutil::is_dir(&folder.path)
            && fsutil::list_dir(&self.library_path).map_or(true, |entries| {
                entries.iter().any(|(n, _)| *n == folder.title)
            })
    }

    /// Publish one series file, logging and rescheduling on failure.
    fn publish_series_logged(
        &self,
        pass: &mut Refusals,
        folder: &SeriesFolder,
        facts: &SeriesFacts,
        index: &SeriesIndexData,
        volumes: &[VolumeEntry],
    ) -> usize {
        let path = folder.path.join(SERIES_FILE_NAME);
        let published = self.publish_series(folder, facts, index, volumes);
        if published.is_err() || self.lost_from_sight(folder) {
            pass.unpublished
                .insert(normalize_volume_title_key(&folder.title));
        }
        match published {
            Ok(written) => {
                self.accepted(&path);
                usize::from(written)
            }
            Err(WriteError::Busy(_)) => {
                tracing::info!(series = %folder.title, "[METADATA] skipped busy series folder");
                self.retry_later();
                0
            }
            Err(WriteError::Io(error)) => {
                if self.refuse(pass, &path, Operation::Write, &error) {
                    tracing::warn!(series = %folder.title, %error, "[METADATA] skipped unwritable series folder (tried again less and less often; not logged again while it lasts)");
                } else {
                    tracing::debug!(series = %folder.title, %error, "[METADATA] series folder still unwritable");
                }
                0
            }
        }
    }

    fn publish_catalog_logged(
        &self,
        pass: &mut Refusals,
        entries: &[(String, SeriesFacts)],
    ) -> usize {
        let path = self.library_path.join(CATALOG_FILE_NAME);
        match self.publish_catalog(entries) {
            Ok(written) => {
                self.accepted(&path);
                usize::from(written)
            }
            Err(WriteError::Busy(_)) => {
                tracing::info!("[METADATA] skipped busy catalog.json");
                self.retry_later();
                0
            }
            Err(WriteError::Io(error)) => {
                if self.refuse(pass, &path, Operation::Write, &error) {
                    tracing::warn!(%error, "[METADATA] skipped unwritable catalog.json (tried again less and less often; not logged again while it lasts)");
                } else {
                    tracing::debug!(%error, "[METADATA] catalog.json still unwritable");
                }
                0
            }
        }
    }

    /// `_materialize_catalog_row`: this folder's render-ready catalog row
    /// (`catalog_folders`, keyed by folder name).
    fn materialize_catalog_row(
        &self,
        folder: &SeriesFolder,
        volumes: &[VolumeEntry],
    ) -> Result<(), StoreError> {
        let Ok(entries) = fsutil::list_dir(&folder.path) else {
            return Ok(());
        };
        let mut latest = 0.0f64;
        let mut files: Vec<String> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for (name, path) in entries {
            // What a killed process left of a `series.json` it was writing (this runs
            // under the pass lock, so none of them is ours).
            fsutil::sweep_stale_temp(&self.library_path, SERIES_FILE_NAME, &path);
            let lower = crate::pyunicode::lower(&name);
            let Some(meta) = fsutil::stat(&path) else {
                continue;
            };
            if !meta.is_file() {
                if meta.is_dir() {
                    dirs.push(name);
                }
                continue;
            }
            if lower.ends_with(".cbz") {
                latest = latest.max(fsutil::py_mtime(&meta));
            }
            files.push(name);
        }
        files.sort();
        let listed = crate::sidecar::Listed { files, dirs };
        let files = &listed.files;
        // The first volume's cover as the thumbnail worker writes it: in the spelling
        // the folder lists (`v.webp` for `V.cbz`, rule v1, never a shadowed archive's).
        let cover_path = volumes
            .iter()
            .find_map(|volume| {
                let archive = files.iter().find(|n| {
                    bunko_core::sidecar_names::cbz_stem(n) == Some(volume.volume_title.as_str())
                })?;
                let cover = crate::sidecar::listed_sibling_in(
                    &folder.path.join(archive),
                    ".webp",
                    &listed,
                )?;
                let name = cover.file_name()?.to_str()?.to_string();
                files.contains(&name).then_some(name)
            })
            .map(|candidate| format!("{}/{candidate}", folder.title));
        let character_total = volumes.iter().fold(0i64, |sum, v| {
            sum.saturating_add(match &v.character_count {
                crate::pyjson::JsonNum::Int(value) => *value,
                _ => i64::MAX,
            })
        });
        self.store.upsert_catalog_series(&CatalogSeriesRow {
            series_key: normalize_volume_title_key(&folder.title),
            folder_name: folder.title.clone(),
            cover_path,
            volume_count: volumes.len() as i64,
            latest_volume_modified: latest,
            total_pages: volumes
                .iter()
                .map(|v| v.page_count)
                .fold(0i64, i64::saturating_add),
            total_chars: character_total,
            missing_pages: volumes
                .iter()
                .map(VolumeEntry::missing_pages)
                .fold(0i64, i64::saturating_add),
            damaged_volumes: volumes.iter().filter(|v| v.missing_pages() > 0).count() as i64,
        })
    }

    /// May an orphan `series.json` go now (X16)? Always on a local library; on a
    /// remote one only while it is `Online`: the feed STEADY, not Suspect, no other
    /// Bunko holding the lease, no pause. Mid full sync, or while removals wait to be
    /// confirmed, a folder may only look empty.
    fn may_retire(&self) -> bool {
        bunko_store::store_for(&self.library_path)
            .is_none_or(|store| !store.caps().remote || store.health() == Health::Online)
    }

    /// Would a re-upload compile this `series.json` again? Yes when its facts are
    /// stored, or when it carries nothing a facts row would hold (what Bunko compiles
    /// for a series nobody gave facts to). A hand-placed file with facts of its own,
    /// one that does not parse, or one that says anything Bunko does not write, is not
    /// ours to drop.
    fn regenerable(&self, series_key: &str, path: &Path) -> Result<bool, StoreError> {
        if self.store.series_facts(series_key)?.is_some() {
            return Ok(true);
        }
        let Ok(bytes) = fs::read(path) else {
            return Ok(false);
        };
        Ok(
            parse_series_update(&bytes, (self.clock)()).is_some_and(|file| {
                file.complete
                    && !file.facts.has_facts()
                    && file.spine_offset.is_none()
                    && file.volume_offsets.is_empty()
            }),
        )
    }

    /// Retire the `series.json` of top-level folders that lost their last archive
    /// (only those whose series key is in `only`, when given): a reader would keep
    /// showing a series that is gone. Only a [regenerable](Self::regenerable) file
    /// goes: a re-upload compiles it again, from the facts row, which is never
    /// deleted. Locally an unlink; in
    /// the cloud the provider trash, or a permanent delete of a version Bunko wrote
    /// itself. Returns the number retired.
    fn retire_orphan_series_files(
        &self,
        pass: &mut Refusals,
        only: Option<&HashSet<String>>,
    ) -> Result<usize, StoreError> {
        let mut orphans: Vec<(String, PathBuf)> = Vec::new();
        for folder in empty_folders_where(&self.library_path, |key| {
            only.is_none_or(|only| only.contains(key))
        }) {
            // Its last archive went before a pass swept here (see
            // `materialize_catalog_row`): no other walk of a series comes by.
            for temp in &folder.temps {
                fsutil::sweep_stale_temp(&self.library_path, SERIES_FILE_NAME, temp);
            }
            if folder.unreadable {
                // Not an empty folder: its `series.json` may lag behind what it holds.
                let key = normalize_volume_title_key(&folder.title);
                pass.unreadable.insert(key.clone());
                pass.unpublished.insert(key);
            }
            if let Some(path) = folder.series_file {
                orphans.push((folder.title, path));
            }
        }
        if orphans.is_empty() {
            return Ok(0);
        }
        if !self.may_retire() {
            // Nothing else looks again before the periodic rescan: the watcher ignores
            // .json and no hook fires when the store comes back. A slow retry, not the
            // 5 s one, which would spin while a Suspect or Offline store lasts. Checked
            // before `regenerable`, which may have to read the file from a store that
            // is not in step.
            tracing::debug!("[METADATA] library not steady, empty folders keep series.json");
            pass.unsteady = true;
            pass.unpublished.extend(
                orphans
                    .iter()
                    .map(|(title, _)| normalize_volume_title_key(title)),
            );
            return Ok(0);
        }
        let mut retired = 0;
        for (title, path) in orphans {
            let key = normalize_volume_title_key(&title);
            if fsutil::frozen_path(&self.library_path, &path).is_some()
                || !self.regenerable(&key, &path)?
            {
                continue;
            }
            let Some(_guard) = self.locks.try_lock(&path) else {
                tracing::info!(series = %title, "[METADATA] skipped busy series folder");
                pass.unpublished.insert(key);
                self.retry_later();
                continue;
            };
            match fs::remove_file(&path) {
                Ok(()) => {
                    tracing::info!(series = %title, "[METADATA] retired series.json of empty folder");
                    retired += 1;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    pass.unpublished.insert(key);
                    if self.refuse(pass, &path, Operation::Remove, &error) {
                        tracing::warn!(series = %title, %error, "[METADATA] could not retire series.json of empty folder (tried again less and less often; not logged again while it lasts)");
                    } else {
                        tracing::debug!(series = %title, %error, "[METADATA] still could not retire series.json of empty folder");
                    }
                }
            }
        }
        Ok(retired)
    }

    fn published(&self, changed: usize) {
        if changed > 0 {
            self.hooks.on_published();
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Stop: every public entry point becomes a no-op; returns once no pass
    /// is running. (Pending timers are the server's to cancel.)
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        drop(self.full_pass_lock.lock());
        drop(self.pass_lock.lock());
    }

    /// `regenerate_all`: recompile every series and the catalog, prune rows
    /// of vanished volumes/series. Returns the number of files written.
    pub fn recompile_all(&self) -> Result<usize, PassError> {
        if self.is_stopped() {
            return Ok(0);
        }
        let mut pass = self.begin_pass();
        let result = self.full_pass(&mut pass);
        let complete = matches!(result, Ok((_, true)));
        // The metadata database failed: nothing else asks again before the rescan.
        pass.unsteady |= result.is_err();
        self.settle(&pass, None, complete);
        self.retry_refused(&pass, true, complete);
        let (changed, _) = result?;
        self.published(changed);
        Ok(changed)
    }

    /// The full pass: the number of files written, and whether it saw the whole library.
    fn full_pass(&self, pass: &mut Refusals) -> Result<(usize, bool), StoreError> {
        let mut changed = 0;
        {
            let _full = self.full_pass_lock.lock();
            if self.is_stopped() {
                return Ok((0, false));
            }
            let Some(folders) = self.scan_for_pass(pass) else {
                return Ok((0, false));
            };
            // A root with no series, or not listed to its end, looks the same as a disk
            // that is not mounted: nothing is known to be gone.
            pass.blind = folders.is_empty()
                || !fs::read_dir(&self.library_path)
                    .is_ok_and(|mut entries| entries.all(|entry| entry.is_ok()));
            let mut keep: HashSet<String> = HashSet::new();
            let mut catalog_entries: Vec<(String, SeriesFacts)> = Vec::new();
            let mut aborted = false;
            for folder in &folders {
                if self.is_stopped() {
                    aborted = true;
                    break;
                }
                // PER SERIES, released fairly so a waiting PUT gets in.
                let guard = self.pass_lock.lock();
                if self.is_stopped() {
                    aborted = true;
                    break;
                }
                let result = (|| -> Result<(), StoreError> {
                    let series_key = normalize_volume_title_key(&folder.title);
                    let (facts, index) = self.row_for(&series_key)?;
                    catalog_entries.push((folder.title.clone(), facts.clone()));
                    let volumes = compile_series_volumes(folder, Some(self.store.as_ref()), true)?;
                    for volume in &volumes {
                        keep.insert(volume_key_for(&folder.title, &volume.volume_title));
                    }
                    self.materialize_catalog_row(folder, &volumes)?;
                    changed += self.publish_series_logged(pass, folder, &facts, &index, &volumes);
                    Ok(())
                })();
                MutexGuard::unlock_fair(guard);
                result?;
            }
            if aborted || self.is_stopped() {
                return Ok((changed, false));
            }
            {
                let _guard = self.pass_lock.lock();
                for (_, path) in fsutil::list_dir(&self.library_path).unwrap_or_default() {
                    fsutil::sweep_stale_temp(&self.library_path, CATALOG_FILE_NAME, &path);
                }
                self.store.prune_series_entry_cache(&keep)?;
                // Kept by FOLDER (0.5.3): case-variant folders share a series key but
                // each has its own catalog row.
                let folder_names: HashSet<String> =
                    folders.iter().map(|folder| folder.title.clone()).collect();
                self.store.prune_catalog_series(&folder_names)?;
                changed += self.retire_orphan_series_files(pass, None)?;
                // Only what was looked at can be missing.
                if !pass.blind && self.may_retire() {
                    self.store
                        .track_community_absence((self.clock)(), &pass.unreadable)?;
                }
                changed += self.publish_catalog_logged(pass, &catalog_entries);
            }
        }
        Ok((changed, true))
    }

    /// `regenerate_series`: recompile ONE series (matched by
    /// `normalize_volume_title_key`) plus the catalog. True when a file changed.
    pub fn recompile_series(&self, series_title: &str) -> Result<bool, PassError> {
        if self.is_stopped() {
            return Ok(false);
        }
        let mut pass = self.begin_pass();
        let result = {
            let _guard = self.pass_lock.lock();
            self.recompile_series_locked(&mut pass, series_title, true)
        };
        pass.unsteady |= result.is_err();
        let asked = HashSet::from([normalize_volume_title_key(series_title)]);
        self.settle(&pass, Some(&asked), result.is_ok() && pass.saw_the_root);
        self.retry_refused(&pass, false, false);
        let changed = result?;
        self.published(changed);
        Ok(changed > 0)
    }

    /// Recompile SEVERAL series (matched by `normalize_volume_title_key`) with one scan
    /// of the library and one catalog publish: what the server's metadata worker runs for
    /// every series that changed since its last batch. A burst of N changed series costs
    /// one library walk instead of N. The pass lock is taken per folder and released
    /// fairly, as in [`recompile_all`](Self::recompile_all), so a waiting PUT gets in.
    /// Returns the number of files written.
    pub fn recompile_series_batch(&self, series_titles: &[String]) -> Result<usize, PassError> {
        if self.is_stopped() || series_titles.is_empty() {
            return Ok(0);
        }
        let keys: HashSet<String> = series_titles
            .iter()
            .map(|title| normalize_volume_title_key(title))
            .collect();
        let mut pass = self.begin_pass();
        let result = self.series_batch(&mut pass, &keys);
        pass.unsteady |= result.is_err();
        self.settle(&pass, Some(&keys), result.is_ok() && pass.saw_the_root);
        self.retry_refused(&pass, false, false);
        let changed = result?;
        self.published(changed);
        Ok(changed)
    }

    fn series_batch(
        &self,
        pass: &mut Refusals,
        keys: &HashSet<String>,
    ) -> Result<usize, StoreError> {
        let mut changed = 0;
        {
            let Some(folders) = self.scan_for_pass(pass) else {
                return Ok(0);
            };
            let mut catalog_entries = Vec::with_capacity(folders.len());
            for folder in &folders {
                if self.is_stopped() {
                    return Ok(changed);
                }
                let guard = self.pass_lock.lock();
                let result = (|| -> Result<(), StoreError> {
                    let series_key = normalize_volume_title_key(&folder.title);
                    let (facts, index) = self.row_for(&series_key)?;
                    catalog_entries.push((folder.title.clone(), facts.clone()));
                    if keys.contains(&series_key) {
                        let volumes =
                            compile_series_volumes(folder, Some(self.store.as_ref()), true)?;
                        self.materialize_catalog_row(folder, &volumes)?;
                        changed +=
                            self.publish_series_logged(pass, folder, &facts, &index, &volumes);
                    }
                    Ok(())
                })();
                MutexGuard::unlock_fair(guard);
                result?;
            }
            if !self.is_stopped() {
                let _guard = self.pass_lock.lock();
                // The DELETE/MOVE hooks drive this path for a series that lost a volume.
                changed += self.retire_orphan_series_files(pass, Some(keys))?;
                changed += self.publish_catalog_logged(pass, &catalog_entries);
            }
        }
        Ok(changed)
    }

    fn recompile_series_locked(
        &self,
        pass: &mut Refusals,
        series_title: &str,
        fill_hashes: bool,
    ) -> Result<usize, StoreError> {
        let Some(folders) = self.scan_for_pass(pass) else {
            return Ok(0);
        };
        self.recompile_series_with_folders(pass, series_title, fill_hashes, &folders)
    }

    fn recompile_series_with_folders(
        &self,
        pass: &mut Refusals,
        series_title: &str,
        fill_hashes: bool,
        folders: &[SeriesFolder],
    ) -> Result<usize, StoreError> {
        let key = normalize_volume_title_key(series_title);
        let mut changed = 0;
        let mut catalog_entries = Vec::with_capacity(folders.len());
        for folder in folders {
            let series_key = normalize_volume_title_key(&folder.title);
            let (facts, index) = self.row_for(&series_key)?;
            catalog_entries.push((folder.title.clone(), facts.clone()));
            if series_key != key {
                continue;
            }
            let volumes = compile_series_volumes(folder, Some(self.store.as_ref()), fill_hashes)?;
            self.materialize_catalog_row(folder, &volumes)?;
            changed += self.publish_series_logged(pass, folder, &facts, &index, &volumes);
        }
        changed += self.retire_orphan_series_files(pass, Some(&HashSet::from([key])))?;
        changed += self.publish_catalog_logged(pass, &catalog_entries);
        Ok(changed)
    }

    /// `apply_series_update` (contract §6): a client PUT of
    /// `<Series>/series.json` is an update REQUEST. `Ok(true)` = accepted (204,
    /// even when nothing changed); `Ok(false)` = refused (400: unparseable, or
    /// no folder of that title exists right now); `Err(Busy)` = 503.
    pub fn apply_series_update(
        &self,
        series_title: &str,
        payload: &[u8],
        actor: Option<&str>,
    ) -> Result<bool, UpdateError> {
        self.update_series(series_title, payload, actor, Source::ClientPut)
            .map(|outcome| outcome == SeriesUpdate::Applied)
    }

    /// A `series.json` found in a cloud library (a submission, D18): merged as a
    /// client PUT is, except that a folder holding no volume keeps the facts row
    /// (nothing is compiled there until a volume arrives, which then uses them).
    /// `Err(Busy)`: the pass lock stayed taken; ask again.
    pub fn ingest_series_submission(
        &self,
        series_title: &str,
        payload: &[u8],
        actor: Option<&str>,
    ) -> Result<SeriesUpdate, UpdateError> {
        self.update_series(series_title, payload, actor, Source::Cloud)
    }

    /// The volume ids the folders of a series hold now. `None` when one of them could
    /// not be read whole: an id missing here is then not known to be nobody's.
    fn held_volume_ids(
        &self,
        series_key: &str,
        folders: &[SeriesFolder],
    ) -> Result<Option<HashSet<String>>, StoreError> {
        let mut held = HashSet::new();
        for folder in folders {
            if normalize_volume_title_key(&folder.title) != series_key {
                continue;
            }
            if fsutil::list_dir_reachable(&folder.path).is_err() {
                return Ok(None);
            }
            let volumes = compile_series_volumes(folder, Some(self.store.as_ref()), false)?;
            if volumes.len() != archive_names(&folder.path).len() {
                return Ok(None);
            }
            held.extend(volumes.into_iter().map(|volume| volume.volume_uuid));
        }
        Ok(Some(held))
    }

    /// Does a client PUT (`update`) add shelf offsets for ids that are no volume of the
    /// series beyond what one series may store ([`MAX_UNKNOWN_OFFSETS`])? Anyone who may
    /// edit metadata could otherwise grow the row for ever. Only what the PUT adds
    /// counts: not an offset stored before, nor one of a volume the series has, whatever
    /// its id looks like. `Busy` when the folder could not be read whole, so nobody can
    /// say.
    fn check_added_offsets(
        &self,
        stored: Option<&StoredSeries>,
        update: &ParsedUpdate,
        merged: &SeriesIndexData,
        series_key: &str,
        folders: &[SeriesFolder],
    ) -> Result<(), UpdateError> {
        let is_long = |uuid: &str| uuid.chars().nth(MAX_UNKNOWN_UUID_CHARS).is_some();
        let before: HashSet<&str> = stored
            .into_iter()
            .flat_map(|stored| stored.index.volume_offsets.iter())
            .map(|(uuid, _)| uuid)
            .collect();
        let added: Vec<&str> = update
            .volume_offsets
            .iter()
            .map(|(uuid, _)| uuid)
            .filter(|uuid| !before.contains(uuid))
            .collect();
        // The usual PUT needs no look at the folder.
        if added.is_empty()
            || (merged.volume_offsets.len() <= self.max_unknown_offsets
                && !added.iter().any(|uuid| is_long(uuid)))
        {
            return Ok(());
        }
        let held = self
            .held_volume_ids(series_key, folders)
            .map_err(UpdateError::Store)?;
        let is_held = |uuid: &str| held.as_ref().is_some_and(|held| held.contains(uuid));
        let mut unknown = added.iter().filter(|uuid| !is_held(uuid)).peekable();
        if unknown.peek().is_none() {
            return Ok(());
        }
        let stored_unknown = merged
            .volume_offsets
            .iter()
            .filter(|(uuid, _)| !is_held(uuid))
            .count();
        if stored_unknown <= self.max_unknown_offsets && !unknown.any(|uuid| is_long(uuid)) {
            return Ok(());
        }
        if held.is_none() {
            return Err(UpdateError::Busy(self.policy.retry_delay));
        }
        tracing::warn!(series = %series_key, "[METADATA] refused an update: too many shelf offsets for volumes the series does not have");
        Err(UpdateError::TooManyOffsets)
    }

    fn update_series(
        &self,
        series_title: &str,
        payload: &[u8],
        actor: Option<&str>,
        source: Source,
    ) -> Result<SeriesUpdate, UpdateError> {
        if self.is_stopped() {
            return Ok(SeriesUpdate::Stopped);
        }
        let series_key = normalize_volume_title_key(series_title);
        if series_key.is_empty() {
            return Ok(SeriesUpdate::Invalid);
        }
        let Some(update) = parse_series_update(payload, (self.clock)()) else {
            return Ok(SeriesUpdate::Invalid);
        };
        let Some(guard) = self.pass_lock.try_lock_for(self.policy.update_lock_timeout) else {
            return Err(UpdateError::Busy(self.policy.update_lock_timeout));
        };
        let mut changed = 0;
        let ids_changed;
        {
            let _guard = guard;
            let Ok(folders) = self.scan_folders() else {
                return Ok(SeriesUpdate::NoFolder);
            };
            let found = folders
                .iter()
                .find(|folder| normalize_volume_title_key(&folder.title) == series_key)
                .map(|folder| folder.title.clone());
            let compile = found.is_some();
            let Some(resolved_title) =
                found.or_else(|| (source == Source::Cloud).then(|| series_title.to_owned()))
            else {
                return Ok(SeriesUpdate::NoFolder);
            };
            let stored = self
                .store
                .series_facts(&series_key)
                .map_err(UpdateError::Store)?
                .map(|row| StoredSeries {
                    facts: facts_of(&row),
                    index: index_of(&row),
                });
            let result = merge_series_update(stored.as_ref(), &update);
            if source == Source::ClientPut {
                self.check_added_offsets(
                    stored.as_ref(),
                    &update,
                    &result.index,
                    &series_key,
                    &folders,
                )?;
            }
            let ids_after = &result.facts.external_ids;
            ids_changed = !ids_after.is_empty()
                && stored
                    .as_ref()
                    .is_none_or(|stored| !ids_after.py_eq(&stored.facts.external_ids));
            if stored.is_none() || result.changed() {
                self.store
                    .put_series_facts(&SeriesFactsRow {
                        series_key: series_key.clone(),
                        series_title: resolved_title,
                        external_ids: result.facts.external_ids.clone(),
                        titles: result.facts.titles.clone(),
                        synonyms: result.facts.synonyms.clone(),
                        tag: result.facts.tag.clone(),
                        unit: result.facts.unit.clone(),
                        facts_updated_at: result.facts.updated_at.clone(),
                        spine_offset: result.index.spine_offset.clone(),
                        volume_offsets: result.index.volume_offsets.clone(),
                        updated_by: actor.map(str::to_owned),
                    })
                    .map_err(UpdateError::Store)?;
            }
            if compile {
                let mut pass = self.begin_pass();
                let compiled =
                    self.recompile_series_with_folders(&mut pass, series_title, false, &folders);
                let asked = HashSet::from([series_key.clone()]);
                self.settle(&pass, Some(&asked), compiled.is_ok());
                self.retry_refused(&pass, false, false);
                match compiled {
                    Ok(count) => changed = count,
                    Err(error) => {
                        // The facts are durable; the PUT is still accepted.
                        tracing::warn!(%error, "[METADATA] republish failed after an accepted update");
                        self.retry_later();
                    }
                }
            }
        }
        if ids_changed {
            self.hooks.on_external_ids_changed(&series_key);
        }
        self.published(changed);
        Ok(SeriesUpdate::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debounce_is_capped() {
        let policy = DebouncePolicy::default();
        let mut debouncer = Debouncer::default();
        let start = Instant::now();
        assert_eq!(
            debouncer.schedule(&policy, start, None),
            Duration::from_secs(10)
        );
        assert_eq!(
            debouncer.schedule(&policy, start + Duration::from_secs(55), None),
            Duration::from_secs(5)
        );
        assert_eq!(
            debouncer.schedule(&policy, start + Duration::from_secs(70), None),
            Duration::ZERO
        );
        debouncer.fired();
        assert_eq!(
            debouncer.schedule(
                &policy,
                start + Duration::from_secs(80),
                Some(Duration::from_secs(5))
            ),
            Duration::from_secs(5)
        );
    }
}
