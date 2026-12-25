//! The shared, cached index of the library tree (`library_index.py`): which
//! series/volumes exist, their covers and OCR layers, what still needs OCR or
//! a thumbnail. Feeds the catalog, home/health counts and the OCR queue.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bunko_core::sidecar_names::{self, Folder, LayerClass};
use parking_lot::Mutex;

use crate::fsutil;

/// A scan faster than this is simply redone after an invalidation.
pub const SLOW_SCAN: Duration = Duration::from_millis(100);
/// A slow scan's snapshot is served after an invalidation until it is this
/// many scan-durations old (a burst of changes costs one walk, not one each).
pub const RESCAN_FACTOR: f64 = 4.0;
/// Default snapshot time-to-live.
pub const DEFAULT_TTL: Duration = Duration::from_secs(30);

/// One logical volume (a `.cbz` stem).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeSnapshot {
    pub name: String,
    /// The archive `<name>.cbz` exists, its extension in any case (0.5.3 asked for
    /// exactly `.cbz`, so a `Vol 1.CBZ` was a volume with no archive: never pending OCR
    /// or a cover).
    pub has_cbz: bool,
    pub has_mokuro: bool,
    pub has_mokuro_gz: bool,
    /// `"<series>/<name>.webp"` when that file exists.
    pub cover: Option<String>,
    /// Layer ids OBSERVED beside the archive (sorted), not what is configured.
    pub sidecars: Vec<String>,
}

/// One series folder (any depth; name = relative `/` path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesSnapshot {
    pub name: String,
    pub cover: Option<String>,
    pub volumes: Vec<VolumeSnapshot>,
}

/// An immutable scan result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibrarySnapshot {
    pub series: Vec<SeriesSnapshot>,
    /// `(series, volume)` of every archive without a primary sidecar, in walk
    /// order (membership only; not the OCR queue's order).
    pub pending_ocr: Vec<(String, String)>,
    pub pending_thumbnails: usize,
    /// O(1) index from `series.name` -> index in `series`.
    by_name: HashMap<String, usize>,
}

impl LibrarySnapshot {
    pub fn series_by_name(&self, name: &str) -> Option<&SeriesSnapshot> {
        if let Some(&idx) = self.by_name.get(name) {
            return self.series.get(idx);
        }
        if self.by_name.is_empty() {
            return self.series.iter().find(|series| series.name == name);
        }
        None
    }

    pub fn series_index(&self, name: &str) -> Option<usize> {
        if let Some(&idx) = self.by_name.get(name) {
            return Some(idx);
        }
        if self.by_name.is_empty() {
            return self.series.iter().position(|series| series.name == name);
        }
        None
    }

    /// Rough heap footprint, for cache accounting.
    pub fn approx_bytes(&self) -> usize {
        let volume = |v: &VolumeSnapshot| {
            64 + v.name.len()
                + v.cover.as_ref().map_or(0, String::len)
                + v.sidecars.iter().map(|s| 24 + s.len()).sum::<usize>()
        };
        self.series
            .iter()
            .map(|s| {
                64 + s.name.len()
                    + s.cover.as_ref().map_or(0, String::len)
                    + s.volumes.iter().map(volume).sum::<usize>()
            })
            .sum::<usize>()
            + self
                .pending_ocr
                .iter()
                .map(|(a, b)| 48 + a.len() + b.len())
                .sum::<usize>()
    }
}

fn scan_dir(
    dir: &Path,
    series_name: &str,
    snapshot: &mut LibrarySnapshot,
) -> Vec<(String, PathBuf)> {
    // `os.walk` skips directories it cannot list.
    let Ok(entries) = fsutil::list_dir_typed(dir) else {
        return Vec::new();
    };
    // Folders and archives another listed spelling shadows are never reached: not
    // walked, not volumes. Their sidecars stay in the listing rule 2 reads.
    let losers = fsutil::case_losers(dir, entries.iter().map(|(n, ..)| n.as_str()));
    let mut subdirs = Vec::new();
    let mut filenames: HashSet<String> = HashSet::with_capacity(entries.len());
    for (name, path, is_dir) in entries {
        if is_dir {
            subdirs.push((name, path));
        } else {
            filenames.insert(name);
        }
    }
    subdirs.retain(|(name, ..)| !name.starts_with('.') && !losers.contains(name));
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    if series_name.starts_with('.') {
        return subdirs;
    }

    let mut sorted_names: Vec<&String> = filenames.iter().collect();
    sorted_names.sort();
    let volume_names: BTreeSet<String> = sorted_names
        .iter()
        .filter(|name| !losers.contains(**name))
        .filter_map(|name| sidecar_names::cbz_stem(name).map(str::to_owned))
        .collect();

    // Stems with an archive, its extension in any spelling (`Vol 1.CBZ`), to its name.
    let archive_stems: HashMap<&str, &str> = filenames
        .iter()
        .filter(|name| !losers.contains(*name))
        .filter_map(|name| Some((sidecar_names::cbz_stem(name)?, name.as_str())))
        .collect();
    // What rule 2 reads: the names a request reaches, and every shadowed archive. A
    // shadowed archive is no volume here, but the files its exact stem names stay its
    // own (as the OCR walk and the writers read them), never the volume's that shadows
    // it.
    let listed: Vec<&str> = sorted_names
        .iter()
        .map(|name| name.as_str())
        .filter(|name| !losers.contains(*name) || crate::sidecar::is_cbz_name(name))
        .collect();
    let folder = Folder::new(&listed);
    // Most folders hold no layer: only one that does is asked for every volume's files.
    let any_layer = listed
        .iter()
        .any(|name| sidecar_names::split_layer(name).is_some());
    let mut volumes = Vec::with_capacity(volume_names.len());
    let mut series_cover = None;
    let mut probe = String::new();
    for volume_name in &volume_names {
        let archive = archive_stems.get(volume_name.as_str());
        let has_cbz = archive.is_some();
        let has_exact = |probe: &mut String, suffix: &str| {
            probe.clear();
            probe.push_str(volume_name);
            probe.push_str(suffix);
            filenames.contains(probe.as_str())
        };
        let mut has_mokuro = has_exact(&mut probe, ".mokuro");
        let mut has_mokuro_gz = has_exact(&mut probe, ".mokuro.gz");
        // Rule 2: the primary in another spelling of the stem (`V.MOKURO` on a
        // case-sensitive disk) is the volume's too; the OCR walk agrees.
        if !has_mokuro
            && !has_mokuro_gz
            && let Some(primary) = archive.and_then(|name| folder.primary_of(name))
        {
            match sidecar_names::split_mokuro(primary) {
                Some((_, true)) => has_mokuro_gz = true,
                _ => has_mokuro = true,
            }
        }
        // The cover and the marker in any spelling of the stem (rule 2: `V.WEBP`), as
        // the thumbnail worker finds them: listed under their own names. Compute
        // `folder.volume_files` lazily only when an exact suffix lookup misses.
        let mut lazy_files: Option<Vec<(&str, sidecar_names::VolumeFile)>> = None;
        let cover_name = if has_exact(&mut probe, ".webp") {
            Some(probe.clone())
        } else {
            let files = lazy_files.get_or_insert_with(|| {
                archive
                    .map(|name| folder.volume_files(name))
                    .unwrap_or_default()
            });
            files
                .iter()
                .find(|(_, f)| matches!(f, sidecar_names::VolumeFile::Cover))
                .map(|(n, _)| (*n).to_string())
        };
        let has_webp = cover_name.is_some();
        let has_nocover = if has_exact(&mut probe, ".nocover") {
            true
        } else {
            let files = lazy_files.get_or_insert_with(|| {
                archive
                    .map(|name| folder.volume_files(name))
                    .unwrap_or_default()
            });
            files
                .iter()
                .any(|(_, f)| matches!(f, sidecar_names::VolumeFile::NoCover))
        };
        let cover = cover_name.map(|name| format!("{series_name}/{name}"));
        // The layers rule 2 gives the volume, by their folded ids. A personal correction
        // is one account's own, never the volume's (D27).
        let mut layers: BTreeSet<&str> = BTreeSet::new();
        if any_layer {
            let files = lazy_files.get_or_insert_with(|| {
                archive
                    .map(|name| folder.volume_files(name))
                    .unwrap_or_default()
            });
            layers.extend(files.iter().filter_map(|(_, f)| match f {
                sidecar_names::VolumeFile::Layer { id, .. }
                    if sidecar_names::layer_class(id) != LayerClass::Personal =>
                {
                    Some(id.as_ref())
                }
                _ => None,
            }));
        }
        if series_cover.is_none() {
            series_cover.clone_from(&cover);
        }
        if has_cbz && !has_mokuro && !has_mokuro_gz {
            snapshot
                .pending_ocr
                .push((series_name.to_owned(), volume_name.clone()));
        }
        if has_cbz && !has_webp && !has_nocover {
            snapshot.pending_thumbnails += 1;
        }
        volumes.push(VolumeSnapshot {
            name: volume_name.clone(),
            has_cbz,
            has_mokuro,
            has_mokuro_gz,
            cover,
            sidecars: layers.into_iter().map(str::to_owned).collect(),
        });
    }
    if !volumes.is_empty() {
        let idx = snapshot.series.len();
        snapshot.by_name.insert(series_name.to_owned(), idx);
        snapshot.series.push(SeriesSnapshot {
            name: series_name.to_owned(),
            cover: series_cover,
            volumes,
        });
    }
    subdirs
}

/// Scan the whole library tree once (`_scan_library`): a top-down walk,
/// sibling directories by name, hidden directories (and their subtrees)
/// skipped, symlinked directories listed but not descended. A top-level folder spelled
/// like a per-user name (`history/`, `History/`: the cloud-root owner's own tree, or a
/// legacy folder) is never a series, as in the compiled catalog.
pub fn scan_library(library_path: &Path) -> LibrarySnapshot {
    let mut snapshot = LibrarySnapshot::default();
    if !fsutil::is_dir(library_path) {
        return snapshot;
    }
    // (directory, relative name); the root's name is "." (never a series).
    let mut stack: Vec<(PathBuf, String)> = vec![(library_path.to_path_buf(), ".".to_owned())];
    while let Some((dir, name)) = stack.pop() {
        let subdirs = scan_dir(&dir, &name, &mut snapshot);
        for (child, path) in subdirs.into_iter().rev() {
            if name == "." && bunko_core::reader_tree::is_per_user_root_name(&child) {
                continue;
            }
            // Checked here, at descent, not taken from the listing: a folder replaced
            // by a link since, or one the listing could not type, is never followed.
            if bunko_store::fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                continue;
            }
            let child_name = if name == "." {
                child
            } else {
                format!("{name}/{child}")
            };
            stack.push((path, child_name));
        }
    }
    snapshot
}

/// The series `name` (a relative `/` path) as [`scan_library`] would list it, reading
/// only its folder: `None` where the walk would not reach it (a hidden or symlinked
/// folder on the way) or would not list it (no volumes).
fn scan_one_series(library_path: &Path, name: &str) -> Option<SeriesSnapshot> {
    let mut dir = library_path.to_path_buf();
    if bunko_core::reader_tree::is_per_user_root_name(name.split('/').next().unwrap_or("")) {
        return None;
    }
    for part in name.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('.') {
            return None;
        }
        dir.push(part);
        if bunko_store::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return None;
        }
    }
    if !fsutil::is_dir(&dir) {
        return None;
    }
    let mut snapshot = LibrarySnapshot::default();
    scan_dir(&dir, name, &mut snapshot);
    snapshot.series.pop()
}

struct CacheState {
    snapshot: Option<Arc<LibrarySnapshot>>,
    snapshot_time: Instant,
    stale: bool,
    /// Bumped by every [`LibraryIndexCache::invalidate`]: a change that lands while a
    /// scan runs leaves the result stale.
    changes: u64,
    /// The last scan's result, kept even when `snapshot` was dropped: what a reader gets
    /// while another reader's scan is in progress.
    last: Option<Arc<LibrarySnapshot>>,
    scan_duration: Duration,
    scans: u64,
}

/// Time-based cached scanner (`LibraryIndexCache`).
///
/// Once there is a snapshot, a read never walks the library: a stale or expired index
/// answers at once with the last snapshot and starts one background walk. (0.5.2 walked
/// inside the read, so a catalog or series view took as long as a whole-library scan
/// whenever the TTL had passed or a file had changed, which under OCR load is often.)
/// Only the very first read waits. [`get_snapshot_fresh`](Self::get_snapshot_fresh)
/// still waits, for a caller that must see a change it just made.
pub struct LibraryIndexCache(Arc<Inner>);

struct Inner {
    library_path: PathBuf,
    ttl: Duration,
    max_bytes: usize,
    state: Mutex<CacheState>,
    /// One scan at a time: a reader that must wait for a walk waits for the one in
    /// progress instead of starting its own.
    scanning: Mutex<()>,
    /// A background walk is queued or running (at most one at a time).
    refreshing: AtomicBool,
    /// Before the first walk lands: the library root's names a request reaches, from one
    /// listing taken by the first [`LibraryIndexCache::lists_series`] that needs it.
    root_names: Mutex<Option<Arc<HashSet<String>>>>,
}

impl LibraryIndexCache {
    /// `max_bytes` is a budget for the retained snapshot: one larger than it
    /// is still served (the index cannot work without it) but logged, so an
    /// operator can see the library outgrew the configured cache.
    pub fn new(library_path: impl Into<PathBuf>, ttl: Duration, max_bytes: usize) -> Self {
        Self(Arc::new(Inner {
            library_path: library_path.into(),
            ttl,
            max_bytes,
            state: Mutex::new(CacheState {
                snapshot: None,
                snapshot_time: Instant::now(),
                stale: false,
                changes: 0,
                last: None,
                scan_duration: Duration::ZERO,
                scans: 0,
            }),
            scanning: Mutex::new(()),
            refreshing: AtomicBool::new(false),
            root_names: Mutex::new(None),
        }))
    }

    pub fn library_path(&self) -> &Path {
        &self.0.library_path
    }

    /// The library changed: a cheap scan is redone (in the background) on the next
    /// read; a slow one keeps serving until it is `RESCAN_FACTOR` scans old.
    pub fn invalidate(&self) {
        let mut state = self.0.state.lock();
        state.stale = true;
        state.changes += 1;
        if state.scan_duration < SLOW_SCAN {
            state.snapshot = None;
        }
    }

    /// A recent snapshot; never waits for a walk once there is one.
    pub fn get_snapshot(&self) -> Arc<LibrarySnapshot> {
        self.get_snapshot_counted().0
    }

    /// `get_snapshot` and the scan count that produced it, read together.
    pub fn get_snapshot_counted(&self) -> (Arc<LibrarySnapshot>, u64) {
        if let Some(hit) = self.0.servable() {
            return hit;
        }
        let last = {
            let state = self.0.state.lock();
            state
                .last
                .as_ref()
                .map(|last| (Arc::clone(last), state.scans))
        };
        match last {
            Some(last) => {
                self.refresh_in_background();
                last
            }
            None => self.0.scan(false),
        }
    }

    /// A snapshot that includes every change [`invalidate`](Self::invalidate)d before
    /// this call, walking the library (or waiting for the walk in progress) if needed.
    pub fn get_snapshot_fresh(&self) -> Arc<LibrarySnapshot> {
        match self.0.fresh() {
            Some((snapshot, _)) => snapshot,
            None => self.0.scan(true).0,
        }
    }

    /// Current scan counter (monotonically incremented whenever a new snapshot lands).
    pub fn scan_generation(&self) -> u64 {
        self.0.state.lock().scans
    }

    /// Borrow a series directly from the cached snapshot without cloning `SeriesSnapshot`,
    /// or fall back to scanning just that one series before the first walk finishes.
    pub fn with_series<R>(&self, name: &str, f: impl FnOnce(&SeriesSnapshot) -> R) -> Option<R> {
        let walked = self.0.state.lock().last.is_some();
        if walked {
            let snap = self.get_snapshot();
            return snap.series_by_name(name).map(f);
        }
        self.refresh_in_background();
        scan_one_series(&self.0.library_path, name).map(|s| f(&s))
    }

    /// One series as [`get_snapshot`](Self::get_snapshot) would list it. Before the
    /// first walk has finished, only that series' folder is listed (and the walk starts
    /// in the background), so a series view right after startup does not wait for the
    /// whole library.
    pub fn series(&self, name: &str) -> Option<SeriesSnapshot> {
        let walked = self.0.state.lock().last.is_some();
        if walked {
            return self.get_snapshot().series_by_name(name).cloned();
        }
        self.refresh_in_background();
        scan_one_series(&self.0.library_path, name)
    }

    /// Is `name` spelled as the series folder a request for it reaches? Never walks.
    /// The walk leaves out every spelling another listed one shadows
    /// ([`fsutil::case_losers`], the rule requests are resolved by), so a series the
    /// last walk lists is spelled so. Before the first walk lands, a top-level name is
    /// looked up in one listing of the library root ([`fsutil::listed_groups`], the
    /// same rule), taken once and kept until the walk replaces it: a request right
    /// after a start lists the root once, not once per request. False for anything
    /// else: the caller resolves the spelling from the listings itself.
    pub fn lists_series(&self, name: &str) -> bool {
        let last = self.0.state.lock().last.clone();
        if let Some(snapshot) = last {
            return snapshot.series_by_name(name).is_some();
        }
        !name.contains('/') && self.0.root_names().contains(name)
    }

    /// The last snapshot, however old, without ever scanning.
    pub fn cached_snapshot(&self) -> Option<Arc<LibrarySnapshot>> {
        self.0.state.lock().snapshot.clone()
    }

    /// How many scans have produced a snapshot.
    pub fn scans(&self) -> u64 {
        self.0.state.lock().scans
    }

    /// Start one background walk, unless one is already queued or running.
    fn refresh_in_background(&self) {
        if self.0.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let inner = Arc::clone(&self.0);
        let spawned = std::thread::Builder::new()
            .name("library-index".into())
            .spawn(move || {
                inner.scan(false);
                inner.refreshing.store(false, Ordering::Release);
            });
        if let Err(error) = spawned {
            self.0.refreshing.store(false, Ordering::Release);
            tracing::warn!(%error, "library index: could not start a background walk");
        }
    }
}

impl Inner {
    /// The library root's names a request reaches (folders and files alike: what is
    /// asked for is a spelling): every listed name no other spelling shadows. Taken on
    /// first use and kept until a walk lands; empty when the root cannot be listed.
    fn root_names(&self) -> Arc<HashSet<String>> {
        let mut cached = self.root_names.lock();
        if let Some(names) = cached.as_ref() {
            return Arc::clone(names);
        }
        let names = Arc::new(
            fsutil::listed_groups(&self.library_path, true)
                .map(|(entries, groups)| {
                    entries
                        .into_iter()
                        .map(|(name, _)| name)
                        .filter(|name| !groups.is_hidden(name))
                        .collect()
                })
                .unwrap_or_default(),
        );
        *cached = Some(Arc::clone(&names));
        names
    }

    /// Walk the library (one walk at a time) and keep the result. A walk that finished
    /// while this one waited for the lock serves it instead: one that may be served
    /// (`fresh_only` false) or one with every change seen (`fresh_only` true).
    fn scan(&self, fresh_only: bool) -> (Arc<LibrarySnapshot>, u64) {
        let _scan = self.scanning.lock();
        let done = if fresh_only {
            self.fresh()
        } else {
            self.servable()
        };
        if let Some(hit) = done {
            return hit;
        }
        let changes = self.state.lock().changes;
        let started = Instant::now();
        let snapshot = Arc::new(scan_library(&self.library_path));
        let duration = started.elapsed();
        let bytes = snapshot.approx_bytes();
        if bytes > self.max_bytes {
            tracing::warn!(
                bytes,
                budget = self.max_bytes,
                "library index snapshot exceeds its cache budget"
            );
        }
        let mut state = self.state.lock();
        state.scan_duration = duration;
        state.snapshot_time = Instant::now();
        state.stale = state.changes != changes;
        // Changed while scanning: as `invalidate` would, a cheap scan is redone on the
        // next read (this one still answers the readers that waited for it).
        state.snapshot = (!state.stale || duration >= SLOW_SCAN).then(|| Arc::clone(&snapshot));
        state.last = Some(Arc::clone(&snapshot));
        state.scans += 1;
        // The walk answers from now on.
        *self.root_names.lock() = None;
        (snapshot, state.scans)
    }

    /// The cached snapshot when it may be served as it is.
    fn servable(&self) -> Option<(Arc<LibrarySnapshot>, u64)> {
        let state = self.state.lock();
        let snapshot = state.snapshot.as_ref()?;
        let age = state.snapshot_time.elapsed();
        let fresh = !state.stale && age < self.ttl;
        let slow_and_recent =
            state.stale && age.as_secs_f64() < RESCAN_FACTOR * state.scan_duration.as_secs_f64();
        (fresh || slow_and_recent).then(|| (Arc::clone(snapshot), state.scans))
    }

    /// The cached snapshot when no change has landed since it was taken.
    fn fresh(&self) -> Option<(Arc<LibrarySnapshot>, u64)> {
        let state = self.state.lock();
        let snapshot = state.snapshot.as_ref()?;
        (!state.stale).then(|| (Arc::clone(snapshot), state.scans))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walk classifies every entry as `fsutil::is_dir` does (links followed) and
    /// never descends into a linked folder: a linked series folder, a link inside a
    /// series, a link to a file and a dangling link are listed, never walked.
    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_listed_but_never_walked() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        let a = lib.join("A");
        bunko_store::fs::create_dir_all(a.join("Inner")).unwrap();
        bunko_store::fs::write(a.join("v1.cbz"), b"").unwrap();
        bunko_store::fs::write(a.join("Inner").join("v2.cbz"), b"").unwrap();
        let outside = dir.path().join("outside");
        bunko_store::fs::create_dir_all(&outside).unwrap();
        bunko_store::fs::write(outside.join("x.cbz"), b"").unwrap();
        symlink(&a, lib.join("L")).unwrap();
        symlink(&outside, a.join("Out")).unwrap();
        symlink(a.join("v1.cbz"), a.join("v3.cbz")).unwrap();
        symlink(lib.join("missing"), lib.join("Dangling")).unwrap();

        for d in [&lib, &a] {
            for (name, path, is_dir) in fsutil::list_dir_typed(d).unwrap() {
                assert_eq!(is_dir, fsutil::is_dir(&path), "{name}");
            }
        }
        let snapshot = scan_library(&lib);
        let mut names: Vec<(&str, Vec<&str>)> = snapshot
            .series
            .iter()
            .map(|s| {
                (
                    s.name.as_str(),
                    s.volumes.iter().map(|v| v.name.as_str()).collect(),
                )
            })
            .collect();
        names.sort();
        assert_eq!(names, [("A", vec!["v1", "v3"]), ("A/Inner", vec!["v2"])]);
    }

    /// Sidecar names rule 2: a primary in another spelling of the stem (`V.MOKURO`,
    /// `v.mokuro.gz`) means the volume is not pending OCR. (Two archives whose stems fold
    /// alike are bunko-core's synthetic-listing vectors.)
    #[test]
    fn a_primary_in_any_spelling_is_not_pending() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in [
            "A.cbz",
            "A.MOKURO",
            "B.cbz",
            "b.mokuro.gz",
            "C.cbz",
            "D.cbz",
            "D.mokuro",
        ] {
            bunko_store::fs::write(series.join(name), b"{}").unwrap();
        }
        let snapshot = scan_library(dir.path());
        let pending: Vec<&str> = snapshot
            .pending_ocr
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(pending, ["C"]);
        let volumes = &snapshot.series[0].volumes;
        let flags = |name: &str| {
            let v = volumes.iter().find(|v| v.name == name).unwrap();
            (v.has_mokuro, v.has_mokuro_gz)
        };
        assert_eq!(flags("A"), (true, false));
        assert_eq!(flags("B"), (false, true));
        assert_eq!(flags("C"), (false, false));
        assert_eq!(flags("D"), (true, false));
    }

    /// An archive whose suffix only the fold shows (`A.cb\u{200B}z`) is a volume, as
    /// rule 2 reads it, and its sidecars are its own.
    #[test]
    fn an_archive_suffix_the_fold_shows_is_a_volume() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in ["A.cb\u{200B}z", "A.mokuro", "A.x.mokuro", "B.cb\u{200B}z"] {
            bunko_store::fs::write(series.join(name), b"{}").unwrap();
        }
        let snapshot = scan_library(dir.path());
        let volumes: Vec<(&str, bool, &[String])> = snapshot.series[0]
            .volumes
            .iter()
            .map(|v| (v.name.as_str(), v.has_mokuro, v.sidecars.as_slice()))
            .collect();
        assert_eq!(
            volumes,
            [
                ("A", true, ["x".to_string()].as_slice()),
                ("B", false, [].as_slice())
            ]
        );
        assert_eq!(snapshot.pending_ocr, [("S".to_string(), "B".to_string())]);
    }

    /// A cover or a no-cover marker in another spelling of the stem (`a.WEBP`) is the
    /// volume's on every host: the catalog shows it under its listed name, and the volume
    /// is not waiting for a thumbnail the worker will never make.
    #[test]
    fn a_cover_in_any_spelling_is_the_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in ["A.cbz", "a.WEBP", "B.cbz", "b.NOCOVER", "C.cbz"] {
            bunko_store::fs::write(series.join(name), b"x").unwrap();
        }
        let snapshot = scan_library(dir.path());
        assert_eq!(snapshot.pending_thumbnails, 1);
        let covers: Vec<Option<&str>> = snapshot.series[0]
            .volumes
            .iter()
            .map(|v| v.cover.as_deref())
            .collect();
        assert_eq!(covers, [Some("S/a.WEBP"), None, None]);
        assert_eq!(snapshot.series[0].cover.as_deref(), Some("S/a.WEBP"));
    }

    /// D27: a personal correction is one account's own, never a layer of the volume.
    #[test]
    fn sidecars_exclude_personal_corrections() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in [
            "V.cbz",
            "V.hayai.mokuro",
            "V.curated.mokuro",
            "V.edit.mokuro",
            "V.edit-2.mokuro.gz",
            "V.mine.mokuro",
        ] {
            bunko_store::fs::write(series.join(name), b"{}").unwrap();
        }
        let snapshot = scan_library(dir.path());
        assert_eq!(
            snapshot.series[0].volumes[0].sidecars,
            ["curated", "hayai", "mine"]
        );
    }

    /// A layer is the volume's however its name is spelled (rule 2): the id read folded,
    /// the stem and the suffix in any spelling, as OCR and WebDAV read it.
    #[test]
    fn sidecars_are_the_layers_rule_2_gives_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let series = dir.path().join("S");
        bunko_store::fs::create_dir(&series).unwrap();
        for name in [
            "Stra\u{df}e.cbz",
            "STRASSE.x.mokuro",
            "V.cbz",
            "V.GCV.mokuro",
            "v.hayai.MOKURO.GZ",
            "V.EDIT.mokuro",
            "V 1.5.zip",
            "V 1.5.mokuro",
            "V 1.cbz",
        ] {
            bunko_store::fs::write(series.join(name), b"{}").unwrap();
        }
        let snapshot = scan_library(dir.path());
        let got: Vec<(&str, Vec<&str>)> = snapshot.series[0]
            .volumes
            .iter()
            .map(|v| {
                (
                    v.name.as_str(),
                    v.sidecars.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("Stra\u{df}e", vec!["x"]),
                ("V", vec!["gcv", "hayai"]),
                // `V 1.5.mokuro` is the file of the listed `V 1.5.zip`.
                ("V 1", vec![]),
            ]
        );
    }
}
