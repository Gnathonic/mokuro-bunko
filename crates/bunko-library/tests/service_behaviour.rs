//! MetadataService behaviour beyond the golden bytes: hooks, busy PUTs,
//! busy/unwritable paths, stop(), the library index cache.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bunko_library::index::LibraryIndexCache;
use bunko_library::pyjson::JsonObject;
use bunko_library::service::{
    DebouncePolicy, MetadataHooks, MetadataService, NoPathLocks, PathWriteLocks, SeriesUpdate,
    UpdateError,
};
use bunko_library::store::{
    CachedEntryRow, CachedEntryWrite, CatalogSeriesRow, MetadataStore, SeriesFactsRow, StoreResult,
};
use common::{SqliteStore, load_json};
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

/// A store that can be made slow, to hold the pass lock, and during whose next look at the
/// compiled entry of an archive that archive can be deleted.
struct SlowStore {
    inner: SqliteStore,
    slow: AtomicBool,
    deletes: Mutex<Option<PathBuf>>,
}

impl SlowStore {
    fn new() -> Self {
        Self {
            inner: SqliteStore::new(&schema()),
            slow: AtomicBool::new(false),
            deletes: Mutex::default(),
        }
    }
}

impl MetadataStore for SlowStore {
    fn series_facts(&self, key: &str) -> StoreResult<Option<SeriesFactsRow>> {
        if self.slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(300));
        }
        self.inner.series_facts(key)
    }
    fn put_series_facts(&self, row: &SeriesFactsRow) -> StoreResult<()> {
        self.inner.put_series_facts(row)
    }
    fn cached_volume_entry(&self, key: &str) -> StoreResult<Option<CachedEntryRow>> {
        if let Some(file) = self.deletes.lock().take_if(|f| f.ends_with(key)) {
            std::fs::remove_file(file).unwrap();
        }
        self.inner.cached_volume_entry(key)
    }
    fn put_cached_volume_entry(
        &self,
        write: &CachedEntryWrite<'_>,
        stands: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        self.inner.put_cached_volume_entry(write, stands)
    }
    fn upsert_catalog_series(&self, row: &CatalogSeriesRow) -> StoreResult<()> {
        self.inner.upsert_catalog_series(row)
    }
    fn prune_catalog_series(&self, keep: &std::collections::HashSet<String>) -> StoreResult<usize> {
        self.inner.prune_catalog_series(keep)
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

/// A sidecar the compile could not use (no permission, a failed read) is read again at
/// the next pass, though its size and time are the same: its text appears once it can be
/// read, and an entry stored without it does not outlive the repair. The volume keeps the
/// id its sidecar last gave.
#[test]
fn a_sidecar_that_could_not_be_used_is_read_again() {
    const KEY: &str = "Dr Stone/Dr Stone 01.cbz";
    let (_temp, root) = fixture_library();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = MetadataService::new(
        &root,
        store.clone(),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let sha = |store: &SqliteStore| {
        let row = store.cached_volume_entry(KEY).unwrap().unwrap();
        let entry = bunko_library::pyjson::load_json_object(Some(&row.entry_json));
        entry
            .get("mokuro_sha256")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let remembered = |store: &SqliteStore| -> String {
        let conn = store.conn.lock();
        let sql = "SELECT volume_uuid FROM volume_identities WHERE volume_key = ?";
        conn.query_row(sql, [KEY], |r| r.get(0)).unwrap()
    };
    service.recompile_all().unwrap();
    let read = sha(&store);
    assert!(read.is_some());
    let uuid = remembered(&store);
    let series = std::fs::read_to_string(root.join("Dr Stone/series.json")).unwrap();

    // The entry of a sidecar that could not be read: its size and time, no hash, no version.
    {
        let conn = store.conn.lock();
        let sql = "UPDATE series_entry_cache SET entry_json = json_set(entry_json, \
                   '$.mokuro_sha256', NULL, '$.mokuro_version', '', '$.page_count', 0) \
                   WHERE volume_key = ?";
        assert_eq!(conn.execute(sql, [KEY]).unwrap(), 1);
    }
    assert_eq!(sha(&store), None);
    service.recompile_all().unwrap();
    assert_eq!(sha(&store), read);
    assert_eq!(remembered(&store), uuid);
    assert_eq!(
        std::fs::read_to_string(root.join("Dr Stone/series.json")).unwrap(),
        series
    );

    // The same with the file itself, whose permission is taken away and given back.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let sidecar = root.join("Dr Stone/Dr Stone 01.mokuro");
        let mode = |bits| {
            std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(bits)).unwrap();
        };
        mode(0o000);
        if std::fs::File::open(&sidecar).is_ok() {
            eprintln!("skipped: this user (root) reads every file");
            return;
        }
        let sql = "DELETE FROM series_entry_cache WHERE volume_key = ?";
        store.conn.lock().execute(sql, [KEY]).unwrap();
        service.recompile_all().unwrap();
        assert_eq!(sha(&store), None);
        assert_eq!(remembered(&store), uuid);
        mode(0o644);
        service.recompile_all().unwrap();
        assert_eq!(sha(&store), read);
    }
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
    let store = Arc::new(SlowStore::new());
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

/// Two subscribers that live as long as the process. While there are fewer, a warning first
/// met by a test that has none is switched off for the tests that count it as well.
static WARNINGS_ARE_ON: LazyLock<[tracing::Dispatch; 2]> =
    LazyLock::new(|| std::array::from_fn(|_| tracing::Dispatch::new(warnings_to(std::io::sink))));

/// The fixture, with [`WARNINGS_ARE_ON`] before a service logs anything.
fn fixture_library() -> (tempfile::TempDir, PathBuf) {
    LazyLock::force(&WARNINGS_ARE_ON);
    common::fixture_library()
}

/// The lock is taken between the look at the folder and the save: there, the series folder
/// `0` is deleted, once.
struct DeletedMeanwhile(PathBuf, AtomicBool);

impl PathWriteLocks for DeletedMeanwhile {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        if path.parent() == Some(&self.0) && !self.1.swap(true, Ordering::SeqCst) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
        Some(Box::new(()))
    }
}

/// A series deleted while its `series.json` is written stays deleted, and nothing is wrong.
#[test]
fn a_series_deleted_while_its_file_is_written_stays_deleted() {
    let (_temp, root) = fixture_library();
    let series = root.join("Dr Stone");
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        Arc::new(RecordingHooks::default()),
        Arc::new(DeletedMeanwhile(series.clone(), AtomicBool::new(false))),
        DebouncePolicy::default(),
    );
    let warnings = Warnings::default();
    warnings.during(|| assert!(service.recompile_all().unwrap() > 0));
    assert!(!series.exists(), "the series folder is there again");
    assert_eq!(warnings.take(), Vec::<String>::new());
}

/// The compiled entries, without the time each was made.
fn compiled(store: &SqliteStore) -> Vec<Vec<(String, String)>> {
    let columns = ["volume_key", "entry_json", "cbz_size", "sidecar_key"];
    common::dump_table(store, "series_entry_cache", "volume_key", &columns)
}

/// A library that lists nothing may be one whose disk is away: the entries stay, for one
/// series that is not listed as for all of them. The catalog shows what is listed.
#[test]
fn a_pass_over_an_empty_library_keeps_what_it_compiled() {
    let (temp, root) = fixture_library();
    let store = Arc::new(SqliteStore::new(&schema()));
    let service = MetadataService::new(
        &root,
        store.clone(),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let folders = || common::dump_table(&store, "catalog_folders", "folder_name", &["folder_name"]);
    service.recompile_all().unwrap();
    let (before, all) = (compiled(&store), folders().len());
    assert!(before.len() > 1 && all > 1);

    std::fs::rename(root.join("Dr Stone"), temp.path().join("away")).unwrap();
    service.recompile_all().unwrap();
    assert_eq!(compiled(&store), before);
    assert_eq!(folders().len(), all - 1);

    std::fs::rename(&root, temp.path().join("all away")).unwrap();
    std::fs::create_dir(&root).unwrap();
    service.recompile_all().unwrap();
    assert_eq!(compiled(&store), before);
    assert_eq!(folders().len(), 0);
}

/// An archive deleted while the pass reads its volume leaves no entry behind: it would say
/// that Bunko knows a volume it does not find.
#[test]
fn no_entry_is_saved_for_an_archive_that_went() {
    const KEY: &str = "Dr Stone/Dr Stone 01.cbz";
    let (_temp, root) = fixture_library();
    let store = Arc::new(SlowStore::new());
    let service = MetadataService::new(
        &root,
        store.clone(),
        Arc::new(RecordingHooks::default()),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    // An entry from before the hash was kept: the pass reads the sidecar for it.
    let sql = "UPDATE series_entry_cache SET entry_json = \
               json_remove(entry_json, '$.mokuro_sha256') WHERE volume_key = ?";
    assert_eq!(store.inner.conn.lock().execute(sql, [KEY]).unwrap(), 1);
    let entry = |store: &SlowStore| {
        let row = store.inner.cached_volume_entry(KEY).unwrap().unwrap();
        row.entry_json.contains("mokuro_sha256")
    };
    assert!(!entry(&store));

    *store.deletes.lock() = Some(root.join(KEY));
    service.recompile_series("Dr Stone").unwrap();
    assert!(!root.join(KEY).exists());
    assert!(!entry(&store), "the entry was saved");
}

fn warnings_to<W>(writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
        .with_ansi(false)
        .with_writer(writer)
        .finish()
}

impl Warnings {
    fn during<T>(&self, work: impl FnOnce() -> T) -> T {
        let writer = self.clone();
        tracing::subscriber::with_default(warnings_to(move || writer.clone()), work)
    }

    fn take(&self) -> Vec<String> {
        String::from_utf8(std::mem::take(&mut *self.0.lock()))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// A full pass as the retry asks for it.
fn assert_ok(service: &MetadataService) {
    assert!(service.retry_all().is_ok());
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

    // Writable again, and written by a pass over that series alone: the retry that is
    // armed for it may be hours away, so a full pass is asked for soon.
    std::fs::remove_dir(&squatter).unwrap();
    std::fs::remove_dir(&second).unwrap();
    warnings.during(|| {
        service
            .recompile_series_batch(&["Dr Stone".into()])
            .unwrap()
    });
    assert_eq!(delays(0), [5]);
    // It writes the other one, and nothing is left to retry.
    assert!(delays(2).is_empty());
    assert!(squatter.is_file() && second.is_file());
    // Unwritable once more: that is news again.
    std::fs::remove_file(&squatter).unwrap();
    std::fs::create_dir(&squatter).unwrap();
    assert_eq!(delays(2), [5, 10]);
    assert_eq!(warnings.take().len(), 1);
}

/// The library root cannot be listed (a disk that went away): the short wait every time,
/// one warning.
#[test]
fn an_unreadable_root_is_retried_at_the_short_wait_and_logged_once() {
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
    assert_eq!(*hooks.scheduled.lock(), [secs(5); 4]);
    let logged = warnings.take();
    assert_eq!(logged.len(), 1, "{logged:#?}");
    assert!(logged[0].contains("os error"), "says why: {logged:#?}");
}

/// Full passes that something else asked for try a refused path again, but only the
/// retry makes the next wait longer: a passing fault is not left for hours because the
/// library was busy.
#[test]
fn only_the_retry_makes_the_wait_longer() {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Dr Stone/series.json")).unwrap();
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let delays = || {
        std::mem::take(&mut *hooks.scheduled.lock())
            .into_iter()
            .map(|delay| delay.unwrap().as_secs())
            .collect::<Vec<_>>()
    };
    // The first, and 13 more.
    (0..14).for_each(|_| assert!(service.recompile_all().is_ok()));
    assert_eq!(delays(), [5; 14]);
    assert_ok(&service);
    assert!(service.recompile_all().is_ok());
    assert_ok(&service);
    assert_eq!(delays(), [10, 10, 20]);
}

/// A refusal that lasts is logged again once the longest wait has gone by since its last
/// warning, a few lines a day at most: the log, which keeps a few days, still says why the
/// folder is not written.
#[test]
fn a_lasting_refusal_is_logged_again_after_the_longest_wait() {
    // On time, and each a moment early.
    for early in [0, 1] {
        two_days_of_a_lasting_refusal(early);
    }
}

/// `early`: how many seconds before its time each retry fires.
fn two_days_of_a_lasting_refusal(early: u64) {
    let (_temp, root) = fixture_library();
    std::fs::create_dir(root.join("Dr Stone/series.json")).unwrap();
    let hooks = Arc::new(RecordingHooks::default());
    let now = Arc::new(AtomicU64::new(1_000_000));
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    )
    .with_clock({
        let now = now.clone();
        move || now.load(Ordering::SeqCst) as f64
    });
    let warnings = Warnings::default();
    // Two days on a clock that moves only here: each retry, and a pass something else
    // asked for at the same moment.
    let start = now.load(Ordering::SeqCst);
    let mut at = Vec::new();
    while now.load(Ordering::SeqCst) - start < 2 * 24 * 3600 {
        warnings.during(|| {
            assert_ok(&service);
            assert!(service.recompile_all().is_ok());
        });
        let lines = warnings.take().len();
        assert!(lines <= 1);
        if lines == 1 {
            at.push(now.load(Ordering::SeqCst) - start);
        }
        let asked = hooks.scheduled.lock().drain(..).map(Option::unwrap).max();
        now.fetch_add(asked.unwrap().as_secs() - early, Ordering::SeqCst);
    }
    // Logged at once, at the 13th retry (the waits grow 5 s, 10 s ... to 6 h, and the
    // 12th comes before 6 h have gone by), then at every one.
    let again = (0..7).map(|n| 40955 - 13 * early + n * (21600 - early));
    let expected: Vec<u64> = std::iter::once(0).chain(again).collect();
    assert_eq!(at, expected, "{early} s early");
}

/// Another kind of error, or another operation, on a path that is refused already is
/// news: logged, and tried again soon. Going back to one of those met before is not.
#[test]
fn a_different_failure_of_the_same_path_is_logged_again() {
    use std::io::ErrorKind;
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore {
        inner: bunko_store::LocalStore::new(&root),
        health: Mutex::new(bunko_store::Health::Online),
        fails: Mutex::default(),
        listing: Mutex::default(),
    });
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

/// A path's lock that another writer holds while `held`.
struct LockedWhile {
    path: PathBuf,
    held: AtomicBool,
}

impl PathWriteLocks for LockedWhile {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        (path != self.path || !self.held.load(Ordering::SeqCst))
            .then(|| Box::new(()) as Box<dyn Send>)
    }
}

/// Finding the path busy says nothing about the error known of it: that is neither
/// forgotten (and logged again) nor does its wait start over.
#[test]
fn a_busy_pass_does_not_forget_a_refusal() {
    use std::io::ErrorKind::PermissionDenied;
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore {
        inner: bunko_store::LocalStore::new(&root),
        health: Mutex::new(bunko_store::Health::Online),
        fails: Mutex::default(),
        listing: Mutex::default(),
    });
    let _mount = bunko_store::mount(gated.clone());
    let hooks = Arc::new(RecordingHooks::default());
    let series = root.join("Dr Stone/series.json");
    let locks = Arc::new(LockedWhile {
        path: series.clone(),
        held: AtomicBool::new(false),
    });
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        locks.clone(),
        DebouncePolicy::default(),
    );
    service.recompile_all().unwrap();
    let warnings = Warnings::default();
    // The file is to be written: is it held by another writer, does the disk refuse it?
    let pass = |held: bool, refused: bool| {
        std::fs::write(&series, b"stale").unwrap();
        locks.held.store(held, Ordering::SeqCst);
        *gated.fails.lock() = refused.then(|| (series.clone(), PermissionDenied));
        warnings.during(|| assert_ok(&service));
        let delay = hooks.scheduled.lock().pop().flatten();
        (warnings.take().len(), delay.map_or(0, |d| d.as_secs()))
    };
    assert_eq!(pass(false, true), (1, 5));
    assert_eq!(pass(true, true), (0, 5), "busy: the short retry");
    assert_eq!(pass(false, true), (0, 10));
    assert_eq!(pass(false, false), (0, 0));
    assert_eq!(pass(false, true), (1, 5));
}

/// A PUT is refused while a full pass runs, at a folder that pass does not come to: the
/// pass, which met no refusal, does not make it news again.
#[test]
fn a_full_pass_does_not_forget_a_newer_refusal() {
    let (_temp, root) = fixture_library();
    let gated = Arc::new(GatedStore {
        inner: bunko_store::LocalStore::new(&root),
        health: Mutex::new(bunko_store::Health::Online),
        fails: Mutex::default(),
        listing: Mutex::default(),
    });
    let _mount = bunko_store::mount(gated.clone());
    let hooks = Arc::new(RecordingHooks::default());
    let service = Arc::new(MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    ));
    service.recompile_all().unwrap();
    let warnings = Warnings::default();
    // The pass has begun and listed the library, and holds no series' lock: the PUT is
    // over before it goes on, however long it takes.
    *gated.listing.lock() = Some(Box::new({
        let (service, gated, warnings) = (service.clone(), gated.clone(), warnings.clone());
        let late = root.join("Late");
        move || {
            std::fs::create_dir(&late).unwrap();
            std::fs::write(late.join("v1.cbz"), b"").unwrap();
            let refused = (
                late.join("series.json"),
                std::io::ErrorKind::PermissionDenied,
            );
            *gated.fails.lock() = Some(refused);
            let put = std::thread::spawn(move || {
                warnings.during(|| service.apply_series_update("Late", PUT, None))
            });
            assert!(put.join().unwrap().unwrap(), "accepted");
        }
    }));
    assert_ok(&service);
    assert!(gated.listing.lock().is_none(), "the PUT ran");
    assert_eq!(warnings.take().len(), 1, "the PUT's");
    warnings.during(|| assert_ok(&service));
    assert_eq!(warnings.take(), Vec::<String>::new());
    let secs = |s| Some(Duration::from_secs(s));
    assert_eq!(*hooks.scheduled.lock(), [secs(5), secs(10)]);
}

/// The `series.json` of a series without volumes could not be removed. A pass over that
/// series alone that removes it, or finds it gone when it removes it, asks for a full
/// pass soon: the retry that is armed may be hours away. Refused again, it is news again.
#[test]
fn a_retired_file_is_no_longer_refused() {
    use std::io::ErrorKind::{NotFound, PermissionDenied};
    // Spelled as Bunko writes it, and as a cloud library may hold it.
    for name in ["series.json", "Series.json"] {
        let (_temp, root) = fixture_library();
        std::fs::create_dir(root.join("Emptied")).unwrap();
        let file = root.join("Emptied").join(name);
        let gated = Arc::new(GatedStore {
            inner: bunko_store::LocalStore::new(&root),
            health: Mutex::new(bunko_store::Health::Online),
            fails: Mutex::default(),
            listing: Mutex::default(),
        });
        let _mount = bunko_store::mount(gated.clone());
        let hooks = Arc::new(RecordingHooks::default());
        let service = MetadataService::new(
            &root,
            Arc::new(SqliteStore::new(&schema())),
            hooks.clone(),
            Arc::new(NoPathLocks),
            DebouncePolicy::default(),
        );
        service
            .store()
            .put_series_facts(&facts_row("emptied", "Emptied"))
            .unwrap();
        let warnings = Warnings::default();
        let delays = || {
            std::mem::take(&mut *hooks.scheduled.lock())
                .into_iter()
                .map(|delay| delay.unwrap().as_secs())
                .collect::<Vec<_>>()
        };
        let batch = || service.recompile_series_batch(&["Emptied".into()]).unwrap();
        // Or found gone: removed by someone else since the listing.
        for gone in [false, true, false] {
            std::fs::write(&file, b"{}").unwrap();
            *gated.fails.lock() = Some((file.clone(), PermissionDenied));
            warnings.during(|| (0..4).for_each(|_| assert_ok(&service)));
            assert_eq!(delays(), [5, 10, 20, 40]);
            assert_eq!(warnings.take().len(), 1, "news, {name}");
            warnings.during(batch);
            assert_eq!(delays(), [40], "still refused");
            *gated.fails.lock() = gone.then(|| (file.clone(), NotFound));
            warnings.during(batch);
            assert_eq!(file.exists(), gone);
            assert_eq!(delays(), [5]);
            *gated.fails.lock() = None;
            warnings.during(|| assert_ok(&service));
            assert!(!file.exists());
            assert_eq!(delays(), [0; 0]);
            assert_eq!(warnings.take(), Vec::<String>::new());
        }
    }
}

/// A PUT, or a submission found in a cloud library, can be the first to read the library
/// again after it could not be read: that ends the long wait too.
#[test]
fn an_update_that_reads_the_library_again_ends_the_long_wait() {
    let (temp, root) = fixture_library();
    let away = temp.path().join("away");
    let hooks = Arc::new(RecordingHooks::default());
    let service = MetadataService::new(
        &root,
        Arc::new(SqliteStore::new(&schema())),
        hooks.clone(),
        Arc::new(NoPathLocks),
        DebouncePolicy::default(),
    );
    let secs = |s| Some(Duration::from_secs(s));
    let updates: [&dyn Fn(); 3] = [
        &|| {
            let answer = service.apply_series_update("Dr Stone", PUT, None);
            assert!(answer.unwrap());
        },
        // Refused, but it read the library.
        &|| {
            let answer = service.apply_series_update("Nope", PUT, None);
            assert!(!answer.unwrap());
        },
        &|| {
            let answer = service.ingest_series_submission("Not here yet", PUT, None);
            assert_eq!(answer.unwrap(), SeriesUpdate::Applied);
        },
    ];
    for update in updates {
        std::fs::rename(&root, &away).unwrap();
        (0..3).for_each(|_| assert_ok(&service));
        assert_eq!(std::mem::take(&mut *hooks.scheduled.lock()), [secs(5); 3]);
        std::fs::rename(&away, &root).unwrap();
        update();
        assert_eq!(std::mem::take(&mut *hooks.scheduled.lock()), [secs(5)]);
        // Once: the next one finds nothing to end.
        update();
        assert!(hooks.scheduled.lock().is_empty());
        assert_ok(&service);
    }
}

/// The library root as a "remote" store whose health the test sets; files are local.
struct GatedStore {
    inner: bunko_store::LocalStore,
    health: Mutex<bunko_store::Health>,
    /// Writing over or removing this path fails so.
    fails: Mutex<Option<(PathBuf, std::io::ErrorKind)>>,
    /// Runs at the first listing of a folder below the root, before it.
    listing: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl GatedStore {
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
            if p != self.inner.root() {
                let listing = self.listing.lock().take();
                if let Some(listing) = listing {
                    listing();
                }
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
    std::fs::create_dir(root.join("Gone")).unwrap();
    std::fs::write(root.join("Gone/series.json"), b"{}").unwrap();
    let store = Arc::new(SqliteStore::new(&schema()));
    store.put_series_facts(&facts_row("gone", "Gone")).unwrap();
    let gated = Arc::new(GatedStore {
        inner: bunko_store::LocalStore::new(&root),
        health: Mutex::new(Health::Syncing { done: 3, total: 0 }),
        fails: Mutex::default(),
        listing: Mutex::default(),
    });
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
    *gated.health.lock() = Health::Online;
    service.recompile_all().unwrap();
    assert!(!root.join("Gone/series.json").exists());
    assert!(
        hooks.scheduled.lock().is_empty(),
        "retired, nothing to retry"
    );
}
