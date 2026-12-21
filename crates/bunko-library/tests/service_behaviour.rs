//! MetadataService behaviour beyond the golden bytes: hooks, busy PUTs,
//! busy/unwritable paths, stop(), the library index cache.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bunko_library::index::LibraryIndexCache;
use bunko_library::pyjson::{JsonNum, JsonObject};
use bunko_library::service::{
    DebouncePolicy, MetadataHooks, MetadataService, NoPathLocks, PathWriteLocks, SeriesUpdate,
    UpdateError,
};
use bunko_library::store::{
    CachedEntryRow, CachedEntryWrite, CatalogSeriesRow, MetadataStore, SeriesFactsRow, StoreResult,
};
use common::{SqliteStore, fixture_library, load_json};
use parking_lot::Mutex;

fn schema() -> Vec<String> {
    let db = load_json("expected/db.json");
    common::obj(&db)
        .get("schema")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

#[derive(Default)]
struct RecordingHooks {
    published: AtomicUsize,
    ids_changed: Mutex<Vec<String>>,
    scheduled: Mutex<Vec<Option<Duration>>>,
}

impl MetadataHooks for RecordingHooks {
    fn schedule_regeneration(&self, delay: Option<Duration>) {
        self.scheduled.lock().push(delay);
    }
    fn on_published(&self) {
        self.published.fetch_add(1, Ordering::SeqCst);
    }
    fn on_external_ids_changed(&self, series_key: &str) {
        self.ids_changed.lock().push(series_key.to_owned());
    }
}

/// A store that can be made slow, to hold the pass lock, or to fail, and that notes the
/// scans it is told of.
struct SlowStore {
    inner: SqliteStore,
    slow: AtomicBool,
    broken: AtomicBool,
    scans: Mutex<Vec<(f64, std::collections::HashSet<String>)>>,
}

impl SlowStore {
    fn over(inner: SqliteStore) -> SlowStore {
        SlowStore {
            inner,
            slow: AtomicBool::new(false),
            broken: AtomicBool::new(false),
            scans: Mutex::default(),
        }
    }
}

impl MetadataStore for SlowStore {
    fn series_facts(&self, key: &str) -> StoreResult<Option<SeriesFactsRow>> {
        if self.slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(300));
        }
        if self.broken.load(Ordering::SeqCst) {
            return Err("disk I/O error".into());
        }
        self.inner.series_facts(key)
    }
    fn put_series_facts(&self, row: &SeriesFactsRow) -> StoreResult<()> {
        self.inner.put_series_facts(row)
    }
    fn cached_volume_entry(&self, key: &str) -> StoreResult<Option<CachedEntryRow>> {
        self.inner.cached_volume_entry(key)
    }
    fn put_cached_volume_entry(&self, write: &CachedEntryWrite<'_>) -> StoreResult<()> {
        self.inner.put_cached_volume_entry(write)
    }
    fn prune_series_entry_cache(
        &self,
        keep: &std::collections::HashSet<String>,
    ) -> StoreResult<usize> {
        self.inner.prune_series_entry_cache(keep)
    }
    fn upsert_catalog_series(&self, row: &CatalogSeriesRow) -> StoreResult<()> {
        self.inner.upsert_catalog_series(row)
    }
    fn prune_catalog_series(&self, keep: &std::collections::HashSet<String>) -> StoreResult<usize> {
        self.inner.prune_catalog_series(keep)
    }
    fn track_community_absence(
        &self,
        now: f64,
        unsure: &std::collections::HashSet<String>,
    ) -> StoreResult<usize> {
        self.scans.lock().push((now, unsure.clone()));
        Ok(0)
    }
}

struct BusyLocks(PathBuf);

impl PathWriteLocks for BusyLocks {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        (path != self.0).then(|| Box::new(()) as Box<dyn Send>)
    }
}

const PUT: &[u8] =
    br#"{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","external_ids":{"anilist":98416}}"#;

#[test]
fn hooks_fire_outside_and_after_the_work() {
    let (_temp, root) = fixture_library();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    assert!(service.recompile_all().unwrap() > 0);
    assert_eq!(hooks.published.load(Ordering::SeqCst), 1);
    // Nothing changed: no hook.
    assert_eq!(service.recompile_all().unwrap(), 0);
    assert_eq!(hooks.published.load(Ordering::SeqCst), 1);
    // Introducing ids nudges the community fetcher once; the same ids again do not.
    assert!(
        service
            .apply_series_update("Dr Stone", PUT, Some("alice"))
            .unwrap()
    );
    assert!(
        service
            .apply_series_update("Dr Stone", PUT, Some("alice"))
            .unwrap()
    );
    assert_eq!(*hooks.ids_changed.lock(), vec!["dr stone".to_owned()]);
    assert!(hooks.scheduled.lock().is_empty());
    // A title with no folder is refused; garbage is refused.
    assert!(!service.apply_series_update("Nope", PUT, None).unwrap());
    assert!(
        !service
            .apply_series_update("Dr Stone", b"nope", None)
            .unwrap()
    );
    service.stop();
    assert!(service.is_stopped());
    assert_eq!(service.recompile_all().unwrap(), 0);
    assert!(!service.apply_series_update("Dr Stone", PUT, None).unwrap());
}

#[test]
fn a_cloud_submission_keeps_the_facts_of_a_folder_without_volumes() {
    let (_temp, root) = fixture_library();
    // Only sidecars: no archive, so it is no series folder yet.
    std::fs::create_dir_all(root.join("Sidecars Only")).unwrap();
    std::fs::write(root.join("Sidecars Only/v1.mokuro"), b"{}").unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = MetadataService::new(
        &root,
        store.clone(),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    // A client PUT there is still refused (contract §6)…
    assert!(
        !service
            .apply_series_update("Sidecars Only", PUT, None)
            .unwrap()
    );
    // …but the reader's file found in the cloud keeps its facts, and nothing is written.
    assert_eq!(
        service
            .ingest_series_submission("Sidecars Only", PUT, Some("cloud"))
            .unwrap(),
        SeriesUpdate::Applied
    );
    let row = store.series_facts("sidecars only").unwrap().unwrap();
    assert!(!row.external_ids.is_empty(), "{:?}", row.external_ids);
    assert!(!root.join("Sidecars Only/series.json").exists());
    assert_eq!(
        service
            .ingest_series_submission("Sidecars Only", b"nope", None)
            .unwrap(),
        SeriesUpdate::Invalid
    );
    service.stop();
    assert_eq!(
        service
            .ingest_series_submission("Sidecars Only", PUT, None)
            .unwrap(),
        SeriesUpdate::Stopped
    );
}

#[test]
fn a_put_waiting_too_long_for_the_pass_lock_is_busy() {
    let (_temp, root) = fixture_library();
    let store = Arc::new(SlowStore::over(SqliteStore::new(&schema())));
    let policy = DebouncePolicy {
        update_lock_timeout: Duration::from_millis(20),
        ..DebouncePolicy::default()
    };
    let service = Arc::new(MetadataService::new(
        &root,
        store.clone(),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        policy,
    ));
    service.recompile_all().unwrap();
    store.slow.store(true, Ordering::SeqCst);
    let background = {
        let service = Arc::clone(&service);
        std::thread::spawn(move || service.recompile_series("Dr Stone").unwrap())
    };
    std::thread::sleep(Duration::from_millis(50));
    let result = service.apply_series_update("Dr Stone", PUT, None);
    assert!(matches!(result, Err(UpdateError::Busy(_))), "{result:?}");
    background.join().unwrap();
}

#[test]
fn busy_and_unwritable_paths_are_skipped_and_retried() {
    let (_temp, root) = fixture_library();
    let hooks = Arc::new(RecordingHooks::default());
    // A directory squatting where a series file belongs.
    std::fs::create_dir(root.join("Dr Stone/series.json")).unwrap();
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(BusyLocks(root.join("catalog.json"))),
        DebouncePolicy::default(),
    );
    let changed = service.recompile_all().unwrap();
    assert!(changed > 0);
    assert!(
        !root.join("catalog.json").exists(),
        "a busy path was written"
    );
    assert!(root.join("Dr Stone/series.json").is_dir());
    assert!(root.join("Odd.Name. With.Dots/series.json").is_file());
    let scheduled = hooks.scheduled.lock().clone();
    assert_eq!(
        scheduled,
        vec![Some(Duration::from_secs(5)), Some(Duration::from_secs(5))]
    );
    // No temp files left behind.
    let leftovers: Vec<_> = std::fs::read_dir(root.join("Dr Stone"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".compile-"))
        .collect();
    assert!(leftovers.is_empty());
}

/// Counts the warnings logged on this thread while it is the default subscriber.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Warnings {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Warnings {
    fn during<T>(&self, work: impl FnOnce() -> T) -> T {
        let writer = self.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, work)
    }

    fn take(&self) -> Vec<String> {
        String::from_utf8(std::mem::take(&mut *self.0.lock()))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn assert_ok(service: &MetadataService) {
    assert!(service.recompile_all().is_ok());
}

/// A folder that stays unwritable is tried less and less often and logged once. Before,
/// every pass asked for the next one 5 s later, for good, with a warning each time.
#[test]
fn an_unwritable_folder_is_retried_with_growing_waits_and_logged_once() {
    let (_temp, root) = fixture_library();
    let hooks = Arc::new(RecordingHooks::default());
    let squatter = root.join("Dr Stone/series.json");
    std::fs::create_dir(&squatter).unwrap();
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let warnings = Warnings::default();
    let delays = |passes: usize| {
        warnings.during(|| (0..passes).for_each(|_| assert_ok(&service)));
        std::mem::take(&mut *hooks.scheduled.lock())
            .into_iter()
            .map(|delay| delay.unwrap().as_secs())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        delays(16),
        [
            5, 10, 20, 40, 80, 160, 320, 640, 1280, 2560, 5120, 10240, 20480, 21600, 21600, 21600
        ]
    );
    let logged = warnings.take();
    assert_eq!(logged.len(), 1, "{logged:#?}");
    assert!(logged[0].contains("Dr Stone"), "{logged:#?}");

    // Work on another series neither shortens the wait nor logs anything.
    warnings.during(|| {
        service
            .recompile_series_batch(&["Nested/Inner".into()])
            .unwrap()
    });
    assert!(hooks.scheduled.lock().is_empty());
    // A change of the folder itself tries it, at the same pace.
    warnings.during(|| {
        service
            .recompile_series_batch(&["Dr Stone".into()])
            .unwrap()
    });
    assert_eq!(delays(0), [21600]);
    assert!(warnings.take().is_empty());

    // A second folder is news: logged, and tried again soon.
    let second = root.join("Odd.Name. With.Dots/series.json");
    std::fs::remove_file(&second).unwrap();
    std::fs::create_dir(&second).unwrap();
    assert_eq!(delays(3), [5, 10, 20]);
    let logged = warnings.take();
    assert_eq!(logged.len(), 1, "{logged:#?}");
    assert!(logged[0].contains("Odd.Name"), "{logged:#?}");

    // Writable again: written, and nothing is left to retry.
    std::fs::remove_dir(&squatter).unwrap();
    std::fs::remove_dir(&second).unwrap();
    assert!(delays(2).is_empty());
    assert!(squatter.is_file() && second.is_file());
    // Unwritable once more: that is news again.
    std::fs::remove_file(&squatter).unwrap();
    std::fs::create_dir(&squatter).unwrap();
    assert_eq!(delays(2), [5, 10]);
    assert_eq!(warnings.take().len(), 1);
}

/// The library root cannot be listed (a disk that went away): the same growing waits,
/// one warning.
#[test]
fn an_unreadable_root_is_retried_with_growing_waits_and_logged_once() {
    let temp = tempfile::tempdir().unwrap();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        temp.path().join("gone"),
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let warnings = Warnings::default();
    warnings.during(|| (0..4).for_each(|_| assert_ok(&service)));
    let secs = |s| Some(Duration::from_secs(s));
    assert_eq!(
        *hooks.scheduled.lock(),
        [secs(5), secs(10), secs(20), secs(40)]
    );
    let logged = warnings.take();
    assert_eq!(logged.len(), 1, "{logged:#?}");
    assert!(logged[0].contains("os error"), "says why: {logged:#?}");
}

/// Another kind of error, or another operation, on a path that is refused already is
/// news: logged, and tried again soon. Going back to one of those met before is not.
#[test]
fn a_different_failure_of_the_same_path_is_logged_again() {
    use std::io::ErrorKind;
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore::over(&root));
    let _mount = bunko_store::mount(gated.clone());
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    let series = root.join("Dr Stone/series.json");
    let warnings = Warnings::default();
    // One pass that has the file to write (or to remove) while the store fails so.
    let pass = |fails: Option<ErrorKind>| {
        *gated.fails.lock() = fails.map(|kind| (series.clone(), kind));
        warnings.during(|| assert_ok(&service));
        let delay = hooks.scheduled.lock().pop().flatten();
        (warnings.take().len(), delay.map_or(0, |d| d.as_secs()))
    };
    std::fs::write(&series, b"stale").unwrap();
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (1, 5));
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (0, 10));
    assert_eq!(pass(Some(ErrorKind::StorageFull)), (1, 5));
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (0, 10));
    assert_eq!(pass(Some(ErrorKind::StorageFull)), (0, 20));
    // Written, then refused as at first.
    assert_eq!(pass(None), (0, 0));
    std::fs::write(&series, b"stale").unwrap();
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (1, 5));
    // The same error where the file is to go: the series lost its archives.
    service
        .store()
        .put_series_facts(&facts_row("dr stone", "Dr Stone"))
        .unwrap();
    for entry in std::fs::read_dir(root.join("Dr Stone")).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("cbz"))
        {
            std::fs::remove_file(path).unwrap();
        }
    }
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (1, 5));
    assert_eq!(pass(Some(ErrorKind::PermissionDenied)), (0, 10));
}

/// Whether a series' own `series.json` is out: not while its publication is refused or
/// its folder cannot be listed, nor after a pass the database failed or the store was
/// not steady for; and only that series.
#[test]
fn a_series_is_pending_until_its_own_file_is_out() {
    use bunko_store::Health;
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore::over(&root));
    let _mount = bunko_store::mount(gated.clone());
    let store = Arc::new(SlowStore::over(SqliteStore::new(&schema())));
    let service = plain_service(&root, store.clone());
    let pending = || ["Dr Stone", "Nested", "Gone"].map(|s| service.publication_pending(s));
    let batch = || service.recompile_series_batch(&["Dr Stone".into(), "Gone".into()]);
    assert_eq!(pending(), [false; 3]);
    *gated.fails.lock() = Some((
        root.join("Dr Stone/series.json"),
        std::io::ErrorKind::PermissionDenied,
    ));
    std::fs::write(root.join("Dr Stone/series.json"), b"stale").unwrap();
    batch().unwrap();
    assert_eq!(pending(), [true, false, false]);
    service.recompile_all().unwrap();
    assert_eq!(pending(), [true, false, false]);
    *gated.fails.lock() = None;
    batch().unwrap();
    assert_eq!(pending(), [false; 3]);

    // The database: nothing the pass was asked for is confirmed.
    store.broken.store(true, Ordering::SeqCst);
    assert!(batch().is_err());
    assert_eq!(pending(), [true, false, true]);
    assert!(service.recompile_all().is_err());
    assert_eq!(pending(), [true; 3]);
    store.broken.store(false, Ordering::SeqCst);
    batch().unwrap();
    assert_eq!(pending(), [false, true, false]);
    service.recompile_all().unwrap();
    assert_eq!(pending(), [false; 3]);

    // A folder that only looks empty while the store is not in step.
    std::fs::create_dir(root.join("Gone")).unwrap();
    std::fs::write(root.join("Gone/series.json"), b"{}").unwrap();
    *gated.health.lock() = Health::Suspect;
    batch().unwrap();
    assert_eq!(pending(), [false, false, true]);
    *gated.health.lock() = Health::Online;
    batch().unwrap();
    assert_eq!(pending(), [false; 3]);
}

/// Only a scan that saw the whole library says which series are gone, and none of those
/// whose folder it could not list.
#[test]
fn an_uncertain_scan_does_not_count_as_absence() {
    use bunko_store::Health;
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore::over(&root));
    let _mount = bunko_store::mount(gated.clone());
    let store = Arc::new(SlowStore::over(SqliteStore::new(&schema())));
    let service = plain_service(&root, store.clone()).with_clock(|| 1234.0);
    let scan = || {
        service.recompile_all().unwrap();
        std::mem::take(&mut *store.scans.lock())
    };
    let nobody = std::collections::HashSet::new();
    assert_eq!(scan(), [(1234.0, nobody.clone())]);
    *gated.health.lock() = Health::Syncing { done: 1, total: 9 };
    assert_eq!(scan(), []);
    *gated.health.lock() = Health::Online;
    *gated.unlistable.lock() = Some(root.join("Dr Stone"));
    let unsure = std::collections::HashSet::from(["dr stone".to_owned()]);
    assert_eq!(scan(), [(1234.0, unsure)]);
    assert!(service.publication_pending("Dr Stone"));
    *gated.unlistable.lock() = Some(root.clone());
    assert_eq!(scan(), []);
    *gated.unlistable.lock() = None;
    let away = root.with_file_name("away");
    std::fs::rename(&root, &away).unwrap();
    std::fs::create_dir(&root).unwrap();
    assert_eq!(scan(), [], "an empty mount point");
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::rename(&away, &root).unwrap();
    assert_eq!(scan(), [(1234.0, nobody)]);
}

/// A busy path frees itself: asked for again after the same 5 s however often it is met.
#[test]
fn a_busy_path_keeps_the_short_retry() {
    let (_temp, root) = fixture_library();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(BusyLocks(root.join("catalog.json"))),
        DebouncePolicy::default(),
    );
    for _ in 0..5 {
        service.recompile_all().unwrap();
    }
    assert_eq!(*hooks.scheduled.lock(), [Some(Duration::from_secs(5)); 5]);
}

/// Write `root/rel` and make it two hours old (or not). The path.
fn put_temp(root: &Path, rel: &str, old: bool) -> PathBuf {
    let path = root.join(rel);
    let file = std::fs::File::create(&path).unwrap();
    if old {
        let at = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        file.set_modified(at).unwrap();
    }
    path
}

/// What a process killed between writing and renaming leaves in the library goes at the
/// next full pass, where Bunko writes it: a `series.json`'s in a series folder, one that
/// lost its last archive since included, `catalog.json`'s at the root. Everything else
/// stays: a young one, a name that is not exactly ours, one of ours in the other place.
#[test]
fn a_full_pass_removes_the_temp_files_of_a_killed_write() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Former")).unwrap();
    std::fs::create_dir(root.join("Dr Stone/inner")).unwrap();
    std::fs::create_dir(root.join("Dr Stone/.series.json.compile-a_folder.tmp")).unwrap();
    let old = |rel: &str| put_temp(&root, rel, true);
    let gone = [
        old("Dr Stone/.series.json.compile-abcdefgh.tmp"),
        old("Dr Stone/.Series.JSON.compile-0_9zyxwv.tmp"),
        old("Former/.series.json.compile-abcdefgh.tmp"),
        old(".catalog.json.compile-abcdefgh.tmp"),
    ];
    let kept = [
        put_temp(&root, "Dr Stone/.series.json.compile-younger1.tmp", false),
        put_temp(&root, "Former/.series.json.compile-younger1.tmp", false),
        old("Dr Stone/.series.json.compile-abc.tmp"),
        old("Dr Stone/.notes.json.compile-abcdefgh.tmp"),
        old("Dr Stone/series.json.compile-abcdefgh.tmp"),
        old("Dr Stone/.v1.cbz.upload-abcdefgh.tmp"),
        root.join("Dr Stone/.series.json.compile-a_folder.tmp"),
        // The other file's, where Bunko writes no such file.
        old(".series.json.compile-abcdefgh.tmp"),
        old("Dr Stone/.catalog.json.compile-abcdefgh.tmp"),
        old("Former/.catalog.json.compile-abcdefgh.tmp"),
        old("Dr Stone/inner/.series.json.compile-abcdefgh.tmp"),
    ];
    let service = plain_service(&root, Arc::new(SqliteStore::new(&schema())));
    service.recompile_all().unwrap();
    for path in gone {
        assert!(!path.exists(), "{} was left", path.display());
    }
    for path in kept {
        assert!(path.exists(), "{} was removed", path.display());
    }
}

/// A link under such a name is not followed and not removed.
#[cfg(unix)]
#[test]
fn a_link_named_like_a_temp_file_is_left_alone() {
    let (temp, root) = fixture_library();
    let target = put_temp(temp.path(), "outside.txt", true);
    let link = root.join("Dr Stone/.series.json.compile-abcdefgh.tmp");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    // The link itself as old as a leftover.
    let aged = std::process::Command::new("touch")
        .args(["-h", "-t", "202001010000"])
        .arg(&link)
        .status();
    assert!(aged.unwrap().success());
    let service = plain_service(&root, Arc::new(SqliteStore::new(&schema())));
    service.recompile_all().unwrap();
    assert!(target.is_file());
    assert!(std::fs::symlink_metadata(&link).is_ok());
}

/// Nothing a case-variant group holds is swept: neither two spellings of one temp file
/// nor one in a folder that has a second spelling, the listed winner included.
#[cfg(target_os = "linux")]
#[test]
fn a_frozen_group_keeps_its_temp_files() {
    let (_temp, root) = fixture_library();
    for folder in ["Twin", "TWIN"] {
        std::fs::create_dir(root.join(folder)).unwrap();
        std::fs::write(root.join(folder).join("v1.cbz"), b"").unwrap();
    }
    let kept = [
        "Twin/.series.json.compile-abcdefgh.tmp",
        "TWIN/.series.json.compile-abcdefgh.tmp",
        "Dr Stone/.series.json.compile-abcdefgh.tmp",
        "Dr Stone/.Series.json.compile-abcdefgh.tmp",
        ".catalog.json.compile-abcdefgh.tmp",
        ".Catalog.json.compile-abcdefgh.tmp",
    ]
    .map(|rel| put_temp(&root, rel, true));
    let service = plain_service(&root, Arc::new(SqliteStore::new(&schema())));
    service.recompile_all().unwrap();
    for path in kept {
        assert!(path.exists(), "{} was removed", path.display());
    }
}

/// A remote store clears its own staging files: the pass removes none there.
#[test]
fn a_remote_library_keeps_its_temp_files() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Former")).unwrap();
    let kept = [
        "Dr Stone/.series.json.compile-abcdefgh.tmp",
        "Former/.series.json.compile-abcdefgh.tmp",
        ".catalog.json.compile-abcdefgh.tmp",
    ]
    .map(|rel| put_temp(&root, rel, true));
    let gated = Arc::new(GatedStore::over(&root));
    let _mount = bunko_store::mount(gated.clone());
    let service = plain_service(&root, Arc::new(SqliteStore::new(&schema())));
    service.recompile_all().unwrap();
    for path in kept {
        assert!(path.exists(), "{} was removed", path.display());
    }
    assert!(gated.removed.lock().is_empty());
}

/// A `series.json` update that lists `volumes` (id, offset; `None` = listed only).
fn update_of(volumes: &[(String, Option<i32>)]) -> Vec<u8> {
    let volumes: Vec<String> = volumes
        .iter()
        .map(|(id, offset)| match offset {
            Some(offset) => format!(r#"{{"volume_uuid":"{id}","offset":{offset}}}"#),
            None => format!(r#"{{"volume_uuid":"{id}"}}"#),
        })
        .collect();
    format!(
        r#"{{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","volumes":[{}]}}"#,
        volumes.join(",")
    )
    .into_bytes()
}

fn offsets(ids: impl Iterator<Item = String>) -> Vec<(String, Option<i32>)> {
    ids.map(|id| (id, Some(3))).collect()
}

/// A service over `root` with default timing and nothing listening.
fn plain_service(root: &Path, store: Arc<dyn MetadataStore>) -> MetadataService {
    MetadataService::new(
        root,
        store,
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    )
}

/// The ids and offsets `Dr Stone/series.json` carries now.
fn published_offsets(root: &Path, series: &str) -> Vec<(String, Option<i64>)> {
    let bytes = std::fs::read(root.join(series).join("series.json")).unwrap();
    let file = bunko_library::pyjson::parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
    let volumes = common::obj(&file).get("volumes").unwrap();
    volumes
        .as_array()
        .unwrap()
        .iter()
        .map(|volume| {
            let volume = common::obj(volume);
            let offset = volume.get("offset").and_then(|v| v.as_num()).map(|n| {
                let JsonNum::Int(n) = n else { panic!("{n:?}") };
                *n
            });
            let id = volume.get("volume_uuid").and_then(|v| v.as_str()).unwrap();
            (id.to_owned(), offset)
        })
        .collect()
}

/// Shelf offsets for volumes nobody has do not add up without end: a PUT that would
/// store too many is refused, visibly, and changes nothing. What is stored stays.
#[test]
fn a_put_that_adds_too_many_made_up_offsets_is_refused() {
    use bunko_library::update::MAX_UNKNOWN_OFFSETS;
    let (_temp, root) = fixture_library();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = plain_service(&root, store.clone());
    service.recompile_all().unwrap();
    let real = published_offsets(&root, "Dr Stone")[0].0.clone();
    let put = |volumes: Vec<(String, Option<i32>)>| {
        let answer = service.apply_series_update("Dr Stone", &update_of(&volumes), None);
        let row = store.series_facts("dr stone").unwrap().unwrap();
        (answer, row.volume_offsets.len())
    };
    let made_up = |from: usize, n: usize| offsets((from..from + n).map(|i| format!("made-up-{i}")));

    let (answer, stored) = put(offsets([real.clone(), "absent".into()].into_iter()));
    assert!(answer.unwrap());
    assert_eq!(stored, 2);
    // Up to the limit: "absent" is one of them, the volume's own is not.
    let (answer, stored) = put(made_up(0, MAX_UNKNOWN_OFFSETS - 1));
    assert!(answer.unwrap());
    assert_eq!(stored, MAX_UNKNOWN_OFFSETS + 1);
    for refused in [
        made_up(9000, 1),
        made_up(9000, 3 * MAX_UNKNOWN_OFFSETS),
        // The volume's own in the same request: refused whole, never in part.
        [made_up(9000, 1), vec![(real.clone(), Some(-9))]].concat(),
        offsets(["x".repeat(129)].into_iter()),
    ] {
        let (answer, stored) = put(refused);
        assert!(matches!(answer, Err(UpdateError::TooManyOffsets)));
        assert_eq!(stored, MAX_UNKNOWN_OFFSETS + 1);
    }
    assert!(published_offsets(&root, "Dr Stone").contains(&(real.clone(), Some(3))));
    // Changing and clearing stored ones is no addition, and makes room again.
    let mut change = made_up(0, 2);
    change[0].1 = None;
    change.push((real.clone(), Some(-9)));
    let (answer, stored) = put(change);
    assert!(answer.unwrap());
    assert_eq!(stored, MAX_UNKNOWN_OFFSETS);
    assert!(put(made_up(9000, 1)).0.unwrap());
    assert!(published_offsets(&root, "Dr Stone").contains(&(real, Some(-9))));
}

/// The volumes a series has are not under that limit, however many there are and
/// whatever their ids look like, in one PUT or in several.
#[test]
fn an_offset_of_a_volume_the_series_has_is_never_refused_or_dropped() {
    const LIMIT: usize = 20;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let folder = root.join("Long");
    std::fs::create_dir(&folder).unwrap();
    for n in 0..=LIMIT {
        std::fs::write(folder.join(format!("{n:05}.cbz")), b"").unwrap();
    }
    let long_id = "l".repeat(300);
    std::fs::write(
        folder.join("00007.mokuro"),
        format!(
            r#"{{"version":"0.2.1","title":"Long","title_uuid":"t","volume":"00007","volume_uuid":"{long_id}","pages":[]}}"#
        ),
    )
    .unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = plain_service(&root, store.clone()).with_max_unknown_offsets(LIMIT);
    service.recompile_all().unwrap();
    let ids: Vec<String> = published_offsets(&root, "Long")
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids.len(), LIMIT + 1);
    assert!(ids.contains(&long_id));
    let (first, second) = ids.split_at(LIMIT);
    for batch in [first, second] {
        let update = update_of(&offsets(batch.iter().cloned()));
        assert!(service.apply_series_update("Long", &update, None).unwrap());
    }
    // The same limit does hold for ids that are no volume's.
    let made_up = update_of(&offsets((0..=LIMIT).map(|n| format!("made-up-{n}"))));
    assert!(matches!(
        service.apply_series_update("Long", &made_up, None),
        Err(UpdateError::TooManyOffsets)
    ));
    let row = store.series_facts("long").unwrap().unwrap();
    assert_eq!(row.volume_offsets.len(), LIMIT + 1);
    assert!(
        published_offsets(&root, "Long")
            .iter()
            .all(|(_, offset)| *offset == Some(3))
    );
}

/// A row an earlier version let grow over the limit is left as it is: by a pass, by an
/// update that adds nothing made up, and by a refused one.
#[test]
fn a_stored_map_over_the_limit_is_left_as_it_is() {
    use bunko_library::pyjson::JsonValue;
    use bunko_library::update::MAX_UNKNOWN_OFFSETS;
    let (_temp, root) = fixture_library();
    let store = Arc::new(SqliteStore::new(&schema()));
    let mut row = facts_row("dr stone", "Dr Stone");
    let seeded = MAX_UNKNOWN_OFFSETS + 700;
    for n in 0..seeded {
        row.volume_offsets
            .0
            .push((format!("old-{n}"), JsonValue::from(5)));
    }
    store.put_series_facts(&row).unwrap();
    let service = plain_service(&root, store.clone());
    let stored = || {
        store
            .series_facts("dr stone")
            .unwrap()
            .unwrap()
            .volume_offsets
    };
    service.recompile_all().unwrap();
    assert_eq!(stored().len(), seeded);
    let real = published_offsets(&root, "Dr Stone")[0].0.clone();
    // Facts only; then the volume's own offset and one that was stored before.
    for update in [
        update_of(&[]),
        update_of(&offsets([real.clone(), "old-1".to_owned()].into_iter())),
    ] {
        assert!(
            service
                .apply_series_update("Dr Stone", &update, None)
                .unwrap()
        );
    }
    let one_more = update_of(&offsets(["new".to_owned()].into_iter()));
    assert!(matches!(
        service.apply_series_update("Dr Stone", &one_more, None),
        Err(UpdateError::TooManyOffsets)
    ));
    assert_eq!(stored().len(), seeded + 1);
    assert!(stored().contains_key("old-5699"));
    assert!(published_offsets(&root, "Dr Stone").contains(&(real, Some(3))));
}

/// A `series.json` found in the cloud library is the user's own: merged whole, however
/// many volumes it lists and whatever their ids, and stored before it counts as applied.
#[test]
fn a_cloud_submission_keeps_every_offset() {
    use bunko_library::pyjson::JsonValue;
    use bunko_library::update::MAX_UNKNOWN_OFFSETS;
    let (_temp, root) = fixture_library();
    let long_id = "l".repeat(300);
    std::fs::create_dir(root.join("Long Id")).unwrap();
    std::fs::write(root.join("Long Id/v1.cbz"), b"").unwrap();
    std::fs::write(
        root.join("Long Id/v1.mokuro"),
        format!(
            r#"{{"version":"0.2.1","title":"Long Id","title_uuid":"t","volume":"v1","volume_uuid":"{long_id}","pages":[]}}"#
        ),
    )
    .unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = plain_service(&root, store.clone());
    let ingest = |title: &str, body: &[u8]| {
        let answer = service.ingest_series_submission(title, body, Some("cloud"));
        assert_eq!(answer.unwrap(), SeriesUpdate::Applied);
    };
    service.recompile_all().unwrap();
    let real = published_offsets(&root, "Dr Stone")[0].0.clone();

    // First adoption: one adjustment, on the last of 5,001 listed volumes.
    let mut listed: Vec<_> = (0..MAX_UNKNOWN_OFFSETS)
        .map(|n| (format!("v-{n}"), None))
        .collect();
    listed.push((real.clone(), Some(3)));
    ingest("Dr Stone", &update_of(&listed));
    let row = store.series_facts("dr stone").unwrap().unwrap();
    assert!(row.volume_offsets.contains_key(&real));
    assert!(published_offsets(&root, "Dr Stone").contains(&(real, Some(3))));

    ingest(
        "Long Id",
        &update_of(&offsets([long_id.clone()].into_iter())),
    );
    let row = store.series_facts("long id").unwrap().unwrap();
    assert!(row.volume_offsets.contains_key(&long_id));
    assert_eq!(published_offsets(&root, "Long Id"), [(long_id, Some(3))]);

    // Offsets of volumes that are not here (yet), more than a PUT may leave: no request
    // of anyone's, so nothing to refuse.
    let mut absent = offsets((0..=MAX_UNKNOWN_OFFSETS).map(|n| format!("elsewhere-{n}")));
    absent.push(("e".repeat(300), Some(3)));
    ingest("Long Id", &update_of(&absent));
    let row = store.series_facts("long id").unwrap().unwrap();
    assert_eq!(row.volume_offsets.len(), 1 + absent.len());

    // After an upgrade: a row over the limit, and a facts-only submission that arrives
    // before the folder's files are listed.
    let mut row = facts_row("not yet", "Not Yet");
    for n in 0..MAX_UNKNOWN_OFFSETS + 700 {
        row.volume_offsets
            .0
            .push((format!("old-{n}"), JsonValue::from(5)));
    }
    store.put_series_facts(&row).unwrap();
    ingest(
        "Not Yet",
        br#"{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","tag":"new"}"#,
    );
    let row = store.series_facts("not yet").unwrap().unwrap();
    assert_eq!(row.volume_offsets.len(), MAX_UNKNOWN_OFFSETS + 700);
    assert_eq!(row.tag.as_deref(), Some("new"));
}

#[cfg(unix)]
#[test]
fn compiled_files_get_umask_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let (_temp, root) = fixture_library();
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    let mode = std::fs::metadata(root.join("catalog.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    // 0o666 & ~umask: group/other can at least read (never mkstemp's 0o600).
    assert_eq!(mode & 0o044, 0o044, "mode {mode:o}");
}

#[test]
fn library_index_cache_ttl_and_invalidation() {
    let (_temp, root) = fixture_library();
    let cache = LibraryIndexCache::new(&root, Duration::from_secs(30), 1 << 20);
    assert!(cache.cached_snapshot().is_none());
    let (first, scans) = cache.get_snapshot_counted();
    assert_eq!(scans, 1);
    assert!(first.series_by_name("Nested/Inner").is_some());
    assert!(first.series_by_name(".hidden").is_none());
    let (_, scans) = cache.get_snapshot_counted();
    assert_eq!(scans, 1, "served from cache within the TTL");
    cache.invalidate();
    // A fast scan is dropped on invalidation: a read that must see the change walks.
    cache.get_snapshot_fresh();
    assert_eq!(cache.scans(), 2);
    cache.get_snapshot_fresh();
    assert_eq!(cache.scans(), 2, "nothing changed since: no second walk");
    let expired = LibraryIndexCache::new(&root, Duration::ZERO, 1 << 20);
    expired.get_snapshot();
    expired.get_snapshot();
    wait_for_scans(&expired, 2);
}

/// Wait (up to 5 s) for the cache to reach `scans` scans.
fn wait_for_scans(cache: &LibraryIndexCache, scans: u64) {
    for _ in 0..500 {
        if cache.scans() >= scans {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the cache stayed at {} scans", cache.scans());
}

/// A request never walks the library once there is a snapshot: a stale or expired index
/// answers at once with the last one, and one background walk brings it up to date.
#[test]
fn a_stale_index_answers_at_once_and_refreshes_in_the_background() {
    let (_temp, root) = fixture_library();
    let cache = LibraryIndexCache::new(&root, Duration::from_secs(30), 1 << 20);
    let (first, scans) = cache.get_snapshot_counted();
    assert_eq!(scans, 1, "the very first read waits for the first walk");
    let volumes = |s: &bunko_library::index::LibrarySnapshot| {
        s.series_by_name("Nested/Inner").unwrap().volumes.len()
    };
    let before = volumes(&first);

    std::fs::write(root.join("Nested/Inner/Brand New.cbz"), b"").unwrap();
    cache.invalidate();
    let (served, scans) = cache.get_snapshot_counted();
    assert_eq!(
        scans, 1,
        "a changed index answers without walking the library"
    );
    assert!(Arc::ptr_eq(&served, &first));
    wait_for_scans(&cache, 2);
    let (fresh, scans) = cache.get_snapshot_counted();
    assert_eq!(scans, 2);
    assert_eq!(
        volumes(&fresh),
        before + 1,
        "the background walk saw the new volume"
    );

    // Past the TTL with nothing changed: the same.
    let expired = LibraryIndexCache::new(&root, Duration::ZERO, 1 << 20);
    let (old, _) = expired.get_snapshot_counted();
    let (served, scans) = expired.get_snapshot_counted();
    assert_eq!(
        scans, 1,
        "an expired index answers without walking the library"
    );
    assert!(Arc::ptr_eq(&served, &old));
    wait_for_scans(&expired, 2);
}

/// Before the first walk, one series is read from its own folder, and it matches what
/// the walk lists; folders the walk would not list are not served either.
#[test]
fn a_cold_index_lists_one_series_from_its_folder() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    std::fs::write(root.join(".hidden/Vol 1.cbz"), b"").unwrap();
    std::fs::create_dir_all(root.join("Empty")).unwrap();
    let walked = bunko_library::index::scan_library(&root);
    assert!(!walked.series.is_empty());
    for series in &walked.series {
        let cold = LibraryIndexCache::new(&root, Duration::from_secs(30), 1 << 20);
        assert_eq!(
            cold.series(&series.name).as_ref(),
            Some(series),
            "{}",
            series.name
        );
    }
    let cold = LibraryIndexCache::new(&root, Duration::from_secs(30), 1 << 20);
    for name in [".hidden", "Empty", "Missing", "../library", "", "Nested/"] {
        assert_eq!(cold.series(name), None, "{name:?}");
    }
    // The first read started the walk; once it is done, reads come from it.
    wait_for_scans(&cold, 1);
    let first = &walked.series[0];
    assert_eq!(cold.series(&first.name).as_ref(), Some(first));
}

#[test]
fn shared_types_are_thread_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MetadataService>();
    assert_send_sync::<LibraryIndexCache>();
    fn assert_send<T: Send>() {}
    assert_send::<bunko_library::Volume>();
}

/// A present `spine_offset` of `0` is a deliberate reset: the compiled file
/// drops the key, and the same reset again writes nothing.
#[test]
fn a_zero_spine_offset_put_clears_the_published_one() {
    let (_temp, root) = fixture_library();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    let series_file = root.join("Dr Stone/series.json");
    let set = br#"{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","spine_offset":-40}"#;
    assert!(service.apply_series_update("Dr Stone", set, None).unwrap());
    let published = std::fs::read_to_string(&series_file).unwrap();
    assert!(published.contains(r#""spine_offset":-40"#), "{published}");

    let reset = br#"{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","spine_offset":0}"#;
    let before = hooks.published.load(Ordering::SeqCst);
    assert!(
        service
            .apply_series_update("Dr Stone", reset, None)
            .unwrap()
    );
    let cleared = std::fs::read_to_string(&series_file).unwrap();
    assert!(!cleared.contains("spine_offset"), "{cleared}");
    assert_eq!(hooks.published.load(Ordering::SeqCst), before + 1);

    let modified = std::fs::metadata(&series_file).unwrap().modified().unwrap();
    assert!(
        service
            .apply_series_update("Dr Stone", reset, None)
            .unwrap()
    );
    assert_eq!(
        hooks.published.load(Ordering::SeqCst),
        before + 1,
        "a second identical reset writes nothing"
    );
    assert_eq!(
        std::fs::metadata(&series_file).unwrap().modified().unwrap(),
        modified
    );
    // An absent key keeps whatever is stored.
    assert!(service.apply_series_update("Dr Stone", set, None).unwrap());
    assert!(service.apply_series_update("Dr Stone", PUT, None).unwrap());
    let kept = std::fs::read_to_string(&series_file).unwrap();
    assert!(kept.contains(r#""spine_offset":-40"#), "{kept}");
}

// ---- orphan series.json ---------------------------------------------------------

const FACTS: &[u8] = br#"{"version":2,"updated_at":"2026-08-18T19:36:24.324Z","external_ids":{"anilist":98416},"spine_offset":-40}"#;

fn facts_row(key: &str, title: &str) -> SeriesFactsRow {
    SeriesFactsRow {
        series_key: key.to_owned(),
        series_title: title.to_owned(),
        external_ids: JsonObject::new(),
        titles: JsonObject::new(),
        synonyms: Vec::new(),
        tag: Some("kept".to_owned()),
        unit: None,
        facts_updated_at: "2026-08-18T19:36:24.324Z".to_owned(),
        spine_offset: None,
        volume_offsets: JsonObject::new(),
        updated_by: None,
    }
}

/// A folder that lost its last archive keeps no `series.json` (a reader would keep
/// showing the series), but keeps the folder and the facts row.
#[test]
fn a_folder_without_archives_loses_its_series_file() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Gone")).unwrap();
    std::fs::write(root.join("Gone/series.json"), b"{}").unwrap();
    std::fs::write(root.join("Gone/Gone 1.mokuro"), b"{}").unwrap();
    // Hand-placed: facts of its own and no row, or not a series file at all.
    std::fs::create_dir(root.join("Hand Made")).unwrap();
    std::fs::write(
        root.join("Hand Made/series.json"),
        br#"{"version":2,"updated_at":"2026-01-01T00:00:00Z","tag":"mine"}"#,
    )
    .unwrap();
    std::fs::create_dir(root.join("Not Json")).unwrap();
    std::fs::write(root.join("Not Json/series.json"), b"{}").unwrap();
    // What Bunko compiles for a series nobody gave facts to: regenerable without a row.
    std::fs::create_dir(root.join("Factless")).unwrap();
    std::fs::write(
        root.join("Factless/series.json"),
        br#"{"version":2,"series_title":"Factless","external_ids":{},"titles":{},"synonyms":[],"updated_at":"1970-01-01T00:00:00.000Z","volumes":[{"volume_uuid":"u1","volume_title":"Factless 1","page_count":1,"character_count":0,"mokuro_version":""}]}"#,
    )
    .unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    store.put_series_facts(&facts_row("gone", "Gone")).unwrap();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        store.clone(),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    assert!(service.recompile_all().unwrap() >= 1);
    assert!(!root.join("Gone/series.json").exists());
    assert!(
        root.join("Gone/Gone 1.mokuro").is_file(),
        "the folder stays"
    );
    assert!(
        store.series_facts("gone").unwrap().is_some(),
        "the facts stay"
    );
    assert!(!root.join("Factless/series.json").exists());
    assert!(
        root.join("Hand Made/series.json").is_file(),
        "facts of its own and no row: not ours to drop"
    );
    assert!(root.join("Not Json/series.json").is_file());
    assert!(root.join("Dr Stone/series.json").is_file());
    assert!(hooks.scheduled.lock().is_empty());
    assert_eq!(
        service.recompile_all().unwrap(),
        0,
        "a second pass is a no-op"
    );
}

/// Files without a facts row that say something Bunko would not compile again.
fn files_with_their_own_say() -> Vec<(&'static str, Vec<u8>)> {
    let stamped = |rest: &str| {
        format!(r#"{{"version":2,"updated_at":"2026-01-01T00:00:00Z"{rest}}}"#).into_bytes()
    };
    let mut last_of_many: Vec<_> = (0..5000).map(|n| (format!("v-{n}"), None)).collect();
    last_of_many.push(("mine".to_owned(), Some(3)));
    vec![
        (
            "Long Id",
            update_of(&offsets(["x".repeat(129)].into_iter())),
        ),
        ("Last Of Many", update_of(&last_of_many)),
        ("Unknown Key", stamped(r#","notes":"mine""#)),
        ("Unknown Site", stamped(r#","external_ids":{"other":5}"#)),
        (
            "Unknown Volume Key",
            stamped(r#","volumes":[{"volume_uuid":"u","read":true}]"#),
        ),
        (
            "Odd Offset",
            stamped(r#","volumes":[{"volume_uuid":"u","offset":"3"}]"#),
        ),
        (
            "No Id",
            stamped(r#","volumes":[{"volume_uuid":"","offset":3}]"#),
        ),
        (
            "Twice",
            stamped(r#","volumes":[{"volume_uuid":"u"},{"volume_uuid":"u","offset":3}]"#),
        ),
        ("Odd Volumes", stamped(r#","volumes":{"u":3}"#)),
    ]
}

fn put_files_with_their_own_say(root: &Path) {
    for (series, bytes) in files_with_their_own_say() {
        std::fs::create_dir(root.join(series)).unwrap();
        std::fs::write(root.join(series).join("series.json"), bytes).unwrap();
    }
}

fn assert_their_own_say_is_kept(root: &Path) {
    for (series, bytes) in files_with_their_own_say() {
        let left = std::fs::read(root.join(series).join("series.json"));
        assert!(left.is_ok_and(|left| left == bytes), "{series}");
    }
}

/// Only a file that was read whole may go: one that says anything the parser leaves
/// aside keeps its bytes.
#[test]
fn a_series_file_that_says_more_than_bunko_reads_is_kept() {
    let (_temp, root) = fixture_library();
    put_files_with_their_own_say(&root);
    let service = plain_service(&root, Arc::new(SqliteStore::new(&schema())));
    service.recompile_all().unwrap();
    assert_their_own_say_is_kept(&root);
}

/// The path the DELETE/MOVE hooks drive: one series lost its last volume.
#[test]
fn a_series_batch_retires_the_series_that_emptied_and_a_reupload_brings_it_back() {
    let (_temp, root) = fixture_library();
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    let series = "Odd.Name. With.Dots";
    assert!(service.apply_series_update(series, FACTS, None).unwrap());
    let folder = root.join(series);
    let other = root.join("Dr Stone/series.json");
    let other_before = std::fs::read(&other).unwrap();
    let other_modified = std::fs::metadata(&other).unwrap().modified().unwrap();
    let saved = std::fs::read(folder.join("v.1.cbz")).unwrap();
    std::fs::remove_file(folder.join("v.1.cbz")).unwrap();
    std::fs::remove_file(folder.join("v.2.cbz")).unwrap();

    assert!(
        service
            .recompile_series_batch(&[series.to_owned()])
            .unwrap()
            >= 1
    );
    assert!(!folder.join("series.json").exists());
    assert_eq!(std::fs::read(&other).unwrap(), other_before);
    assert_eq!(
        std::fs::metadata(&other).unwrap().modified().unwrap(),
        other_modified
    );
    let catalog = std::fs::read_to_string(root.join("catalog.json")).unwrap();
    assert!(!catalog.contains(series), "{catalog}");

    std::fs::write(folder.join("v.1.cbz"), saved).unwrap();
    assert!(service.recompile_series(series).unwrap());
    let back = std::fs::read_to_string(folder.join("series.json")).unwrap();
    assert!(back.contains(r#""anilist":98416"#), "{back}");
    assert!(back.contains(r#""spine_offset":-40"#), "{back}");
}

#[test]
fn a_busy_orphan_series_file_is_kept_and_retried() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Gone")).unwrap();
    std::fs::write(root.join("Gone/series.json"), b"{}").unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    store.put_series_facts(&facts_row("gone", "Gone")).unwrap();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        store,
        hooks.clone(),
        Arc::new(BusyLocks(root.join("Gone/series.json"))),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    assert!(root.join("Gone/series.json").is_file());
    assert_eq!(*hooks.scheduled.lock(), vec![Some(Duration::from_secs(5))]);
}

/// The library root as a "remote" store whose health the test sets; files are local.
struct GatedStore {
    inner: bunko_store::LocalStore,
    health: Mutex<bunko_store::Health>,
    removed: Mutex<Vec<PathBuf>>,
    /// Writing over or removing this path fails so.
    fails: Mutex<Option<(PathBuf, std::io::ErrorKind)>>,
    unlistable: Mutex<Option<PathBuf>>,
}

impl GatedStore {
    fn over(root: &Path) -> GatedStore {
        GatedStore {
            inner: bunko_store::LocalStore::new(root),
            health: Mutex::new(bunko_store::Health::Online),
            removed: Mutex::default(),
            fails: Mutex::default(),
            unlistable: Mutex::default(),
        }
    }

    fn check(&self, path: &Path) -> std::io::Result<()> {
        match &*self.fails.lock() {
            Some((refused, kind)) if refused == path => Err((*kind).into()),
            _ => Ok(()),
        }
    }
}

mod gated {
    use std::io;
    use std::path::{Path, PathBuf};

    use bunko_store::{
        Caps, File, Health, LibraryStore, LocalPath, Meta, OpenOptions, Published, ReadDir,
        Version, WatchGuard, WatchSink, WriteIntent,
    };

    impl LibraryStore for super::GatedStore {
        fn root(&self) -> &Path {
            self.inner.root()
        }
        fn caps(&self) -> Caps {
            Caps {
                remote: true,
                ..self.inner.caps()
            }
        }
        fn health(&self) -> Health {
            self.health.lock().clone()
        }
        fn metadata(&self, p: &Path) -> io::Result<Meta> {
            self.inner.metadata(p)
        }
        fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
            self.inner.symlink_metadata(p)
        }
        fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
            if self.unlistable.lock().as_deref() == Some(p) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.inner.read_dir(p)
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            self.inner.canonicalize(p)
        }
        fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
            self.inner.read_link(p)
        }
        fn open(&self, p: &Path) -> io::Result<File> {
            self.inner.open(p)
        }
        fn local_path(&self, p: &Path, expect: Option<&Version>) -> io::Result<LocalPath> {
            self.inner.local_path(p, expect)
        }
        fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
            self.inner.open_with(p, o)
        }
        fn publish(&self, staged: &Path, dest: &Path, w: &WriteIntent) -> io::Result<Published> {
            self.check(dest)?;
            self.inner.publish(staged, dest, w)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.inner.rename(from, to)
        }
        fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
            self.inner.copy(from, to)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.check(p)?;
            self.removed.lock().push(p.to_path_buf());
            self.inner.remove_file(p)
        }
        fn remove_dir(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_dir(p)
        }
        fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_dir_all(p)
        }
        fn create_dir(&self, p: &Path) -> io::Result<()> {
            self.inner.create_dir(p)
        }
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            self.inner.create_dir_all(p)
        }
        fn watch(&self, sink: WatchSink) -> io::Result<WatchGuard> {
            self.inner.watch(sink)
        }
    }
}

/// X16: on a remote library a folder may only look empty mid full sync, while
/// removals wait to be confirmed (Suspect), or while another Bunko holds the lease.
/// Its `series.json` goes only once the store is `Online` again.
#[test]
fn a_remote_library_retires_only_while_online() {
    use bunko_store::Health;

    let (_temp, root) = fixture_library();
    put_files_with_their_own_say(&root);
    std::fs::create_dir(root.join("Gone")).unwrap();
    std::fs::write(root.join("Gone/series.json"), b"{}").unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    store.put_series_facts(&facts_row("gone", "Gone")).unwrap();
    let gated = Arc::new(GatedStore::over(&root));
    let _mount = bunko_store::mount(gated.clone());
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        store,
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    for health in [
        Health::Syncing { done: 3, total: 0 },
        Health::Suspect,
        Health::LeaseHeld { by: "nas".into() },
        Health::Offline,
    ] {
        *gated.health.lock() = health.clone();
        service.recompile_all().unwrap();
        service
            .recompile_series_batch(&["Gone".to_owned()])
            .unwrap();
        assert!(root.join("Gone/series.json").is_file(), "{health:?}");
        // Nothing else would look again before the 6 h rescan (no hook fires when
        // the store comes back, and the watcher ignores .json): one slow retry per
        // pass, not the 5 s one that would spin while it lasts.
        assert_eq!(
            std::mem::take(&mut *hooks.scheduled.lock()),
            vec![Some(DebouncePolicy::default().max_debounce); 2],
            "{health:?}"
        );
    }
    // A store that stays away is not worth a walk of the library every minute.
    for _ in 0..4 {
        service.recompile_all().unwrap();
    }
    assert_eq!(
        std::mem::take(&mut *hooks.scheduled.lock()),
        [80, 160, 320, 640].map(|s| Some(Duration::from_secs(s)))
    );
    *gated.health.lock() = Health::Online;
    service.recompile_all().unwrap();
    assert!(!root.join("Gone/series.json").exists());
    assert!(
        hooks.scheduled.lock().is_empty(),
        "retired, nothing to retry"
    );
    // The only one: a file that says more than Bunko reads is not asked to go.
    assert_eq!(*gated.removed.lock(), [root.join("Gone/series.json")]);
    assert_their_own_say_is_kept(&root);
}
