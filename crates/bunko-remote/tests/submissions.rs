//! Submissions and first adoption (plan M2 task 8; spec §9.3, §9.4; D8, D18):
//! FakeBackend, real temp dirs, real time, a test server whose hooks merge
//! `series.json` facts newest-wins and recompile.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::{CloudHooks, RemoteStore, RemoteStoreConfig, SubmissionResult};
use bunko_store::{Durability, LibraryStore, Mode, MountGuard, Origin, Version, WriteIntent, fs};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(20);

type Store = RemoteStore<FakeBackend>;
type Before<'a> = &'a dyn Fn(&Arc<Store>, &Path, &Path);

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One `series_submission` call: the series, the body, and how many uploads the
/// provider had seen by then.
#[derive(Debug, Clone)]
struct Call {
    series: String,
    body: Value,
    uploads: usize,
}

/// The server's side: a facts table, merged newest-wins (by `updated_at`), and a
/// compiler that writes it back as `series.json`.
struct Server {
    root: PathBuf,
    scratch: PathBuf,
    fake: Arc<FakeBackend>,
    facts: Mutex<BTreeMap<String, Map<String, Value>>>,
    calls: Mutex<Vec<Call>>,
    refuse: Mutex<HashSet<String>>,
    /// How many more times a series is answered `Later` (the server is busy).
    busy: Mutex<BTreeMap<String, usize>>,
    recompile: AtomicBool,
    seq: AtomicUsize,
}

impl Server {
    fn series_of(dir: &Path) -> String {
        dir.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// The compile of one series: its facts as `series.json`, over the version
    /// the index shows (D8).
    fn compile(&self, series: &str) {
        let body = {
            let facts = self.facts.lock();
            serde_json::to_vec(&facts.get(series).cloned().unwrap_or_default()).unwrap()
        };
        let dest = bunko_library::fsutil::spelled(&self.root.join(series), "series.json");
        let base = fs::metadata(&dest).ok().and_then(|m| m.version().cloned());
        let tmp = self.scratch.join(format!(
            "compile-{}",
            self.seq.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&tmp, &body).unwrap();
        let w = WriteIntent::new(
            Mode::Replace { base },
            Origin::Compiler,
            Durability::Deferred,
        );
        fs::publish(&tmp, &dest, &w).unwrap();
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }
}

impl CloudHooks for Server {
    fn moved(&self, _from: &Path, _to: &Path, _is_dir: bool) {}
    fn removed(&self, _path: &Path, _is_dir: bool) {}
    fn sidecar_overwritten(&self, _path: &Path) {}
    fn ocr_discarded(&self, _path: &Path) {}

    fn series_submission(&self, dir: &Path, bytes: &[u8]) -> SubmissionResult {
        let series = Self::series_of(dir);
        let parsed: Option<Map<String, Value>> = serde_json::from_slice(bytes).ok();
        self.calls.lock().push(Call {
            series: series.clone(),
            body: parsed.clone().map(Value::Object).unwrap_or(Value::Null),
            uploads: self.fake.calls(FakeOp::Upload),
        });
        if self.refuse.lock().contains(&series) {
            return SubmissionResult::Refused("refused by the test server".into());
        }
        if let Some(left) = self.busy.lock().get_mut(&series)
            && *left > 0
        {
            *left -= 1;
            return SubmissionResult::Later("a metadata pass holds the library".into());
        }
        let Some(incoming) = parsed else {
            return SubmissionResult::Refused("unparsable".into());
        };
        {
            let mut facts = self.facts.lock();
            let stored = facts.entry(series.clone()).or_default();
            let stamp = |m: &Map<String, Value>| {
                m.get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            let newer = stamp(&incoming) >= stamp(stored);
            for (k, v) in incoming {
                if newer || !stored.contains_key(&k) {
                    stored.insert(k, v);
                }
            }
        }
        if self.recompile.load(Ordering::Acquire) {
            self.compile(&series);
        }
        SubmissionResult::Applied
    }

    fn has_series_facts(&self, dir: &Path) -> bool {
        self.facts.lock().contains_key(&Self::series_of(dir))
    }
}

struct T {
    tmp: TempDir,
    root: PathBuf,
    fake: Arc<FakeBackend>,
    server: Arc<Server>,
    store: Option<Arc<Store>>,
    mount: Option<MountGuard>,
}

impl T {
    fn new(fake: FakeBackend, files: &[(&str, &[u8])]) -> T {
        T::with(fake, files, None)
    }

    /// `before_hooks(store, library root, scratch dir)` runs after the store opened
    /// and before the server installs its hooks.
    fn with(fake: FakeBackend, files: &[(&str, &[u8])], before_hooks: Option<Before<'_>>) -> T {
        T::build(fake, files, before_hooks, &[])
    }

    /// `busy`: series the server answers `Later` that many times first.
    fn build(
        fake: FakeBackend,
        files: &[(&str, &[u8])],
        before_hooks: Option<Before<'_>>,
        busy: &[(&str, usize)],
    ) -> T {
        fake.reader_mkdir(FOLDER);
        for (rel, bytes) in files {
            if rel.ends_with('/') {
                fake.reader_mkdir(&format!("{FOLDER}/{}", rel.trim_end_matches('/')));
            } else {
                fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
            }
        }
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("cloud/s/library");
        let fake = Arc::new(fake);
        let server = Arc::new(Server {
            root: root.clone(),
            scratch: tmp.path().to_path_buf(),
            fake: fake.clone(),
            facts: Mutex::default(),
            calls: Mutex::default(),
            refuse: Mutex::default(),
            busy: Mutex::new(busy.iter().map(|(k, n)| (k.to_string(), *n)).collect()),
            recompile: AtomicBool::new(true),
            seq: AtomicUsize::new(0),
        });
        let mut t = T {
            tmp,
            root,
            fake,
            server,
            store: None,
            mount: None,
        };
        t.start(before_hooks);
        t
    }

    fn start(&mut self, before_hooks: Option<Before<'_>>) {
        let mut cfg = RemoteStoreConfig::new(&self.root, self.tmp.path().join("cloud/s"), FOLDER);
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.retry_base = Duration::from_millis(20);
        cfg.prune_every = Duration::from_millis(50);
        let store = RemoteStore::open_shared(cfg, self.fake.clone()).unwrap();
        self.mount = Some(bunko_store::mount(store.clone() as Arc<dyn LibraryStore>));
        if let Some(f) = before_hooks {
            f(&store, &self.root, self.tmp.path());
        }
        store.set_hooks(self.server.clone());
        self.store = Some(store);
    }

    fn stop(&mut self) {
        self.mount = None;
        self.store = None;
    }

    fn s(&self) -> &Arc<Store> {
        self.store.as_ref().unwrap()
    }

    fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for s in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(s);
        }
        p
    }

    fn adopted(&self) {
        assert!(self.s().wait_steady(WAIT));
        wait_until("first adoption", || self.s().adopted());
        self.idle();
    }

    fn idle(&self) {
        assert!(self.s().wait_outbox_idle(WAIT), "{:?}", self.s().outbox());
    }

    fn sync_feed(&self) {
        // The poll that starts now has been applied when the one asked for after
        // it starts: a poll starts only when the one before it has ended.
        for _ in 0..2 {
            let n = self.fake.calls(FakeOp::Changes);
            self.s().feed().poll_now();
            wait_until("a feed poll", || self.fake.calls(FakeOp::Changes) > n);
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    fn remote_json(&self, rel: &str) -> Value {
        let n = self.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap();
        serde_json::from_slice(&self.fake.content(&n.pid).unwrap()).unwrap()
    }
}

fn series(updated: &str, extra: Value) -> Vec<u8> {
    let mut m = json!({"version": 2, "updated_at": updated});
    for (k, v) in extra.as_object().unwrap() {
        m[k] = v.clone();
    }
    serde_json::to_vec(&m).unwrap()
}

#[test]
fn reader_series_write_between_preflight_and_commit_is_merged() {
    let first = series(
        "2026-01-01T00:00:00.000Z",
        json!({"titles": {"native": "A"}}),
    );
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[("S/v.cbz", b"zip"), ("S/series.json", &first)],
    );
    // Adoption hands the reader's file to the server, whose recompile lands after it.
    t.adopted();
    assert_eq!(t.server.calls().len(), 1);
    assert_eq!(t.remote_json("S/series.json")["titles"]["native"], "A");
    // The server learns a fact of its own and compiles.
    t.server.facts.lock().get_mut("S").unwrap().extend([
        ("tag".to_string(), json!("x")),
        ("updated_at".to_string(), json!("2026-02-01T00:00:00.000Z")),
    ]);
    let reader = series("2026-03-01T00:00:00.000Z", json!({"unit": "volumes"}));
    // The reader writes series.json while that compile is in PREFLIGHT.
    let armed = Arc::new(AtomicBool::new(true));
    {
        let (fake, armed, reader) = (t.fake.clone(), armed.clone(), reader.clone());
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::FindNamed && armed.swap(false, Ordering::AcqRel) {
                fake.reader_put(&format!("{FOLDER}/S/series.json"), &reader);
            }
        })));
    }
    t.server.compile("S");
    t.idle();
    assert!(
        !armed.load(Ordering::Acquire),
        "the compile reached PREFLIGHT"
    );
    // The reader's version was submitted, merged newest-wins, and recompiled on
    // top of it: nothing of either side is lost.
    let calls = t.server.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(
        calls[1].body,
        serde_json::from_slice::<Value>(&reader).unwrap()
    );
    let remote = t.remote_json("S/series.json");
    assert_eq!(remote["titles"]["native"], "A");
    assert_eq!(remote["tag"], "x");
    assert_eq!(remote["unit"], "volumes");
    assert_eq!(remote["updated_at"], "2026-03-01T00:00:00.000Z");
    let rows = t.s().submissions();
    assert!(rows.iter().all(|r| r.2 == "applied"), "{rows:?}");
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    // The merged file is Bunko's own now; a restart changes nothing.
    t.stop();
    t.start(None);
    t.adopted();
    assert_eq!(t.server.calls().len(), 2);
}

// A reader can write just before the name lookup, or win a conditional create
// or replace after it. No feed poll should be needed to get the merged file.
fn race_reader_write(during: FakeOp, replacing: bool) {
    let t = T::new(FakeBackend::onedrive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    if replacing {
        t.server.compile("S");
        t.idle();
    }
    t.server
        .facts
        .lock()
        .entry("S".into())
        .or_default()
        .insert("tag".into(), json!("Bunko"));
    let reader = series("2026-03-01T00:00:00.000Z", json!({"unit": "chapters"}));
    let armed = Arc::new(AtomicBool::new(true));
    {
        let (fake, armed) = (Arc::downgrade(&t.fake), armed.clone());
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == during && armed.swap(false, Ordering::AcqRel) {
                fake.upgrade()
                    .unwrap()
                    .reader_put(&format!("{FOLDER}/S/series.json"), &reader);
            }
        })));
    }
    t.server.compile("S");
    t.idle();
    assert!(!armed.load(Ordering::Acquire));
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert_eq!(t.server.calls().len(), 1);
    let remote = t.remote_json("S/series.json");
    assert_eq!(remote["tag"], "Bunko");
    assert_eq!(remote["unit"], "chapters");
    assert!(t.s().outbox().iter().all(|o| o.state != "CONFLICT"));
}

#[test]
fn first_compile_merges_a_reader_file_found_at_preflight() {
    race_reader_write(FakeOp::FindNamed, false);
}

#[test]
fn first_compile_merges_a_reader_file_created_during_upload() {
    race_reader_write(FakeOp::Upload, false);
}

#[test]
fn second_compile_merges_the_new_version_after_a_conditional_write_fails() {
    race_reader_write(FakeOp::Upload, true);
}

fn merge_after_empty_search(name: &str) {
    let t = T::new(FakeBackend::onedrive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    let reader = series("2026-03-01T00:00:00.000Z", json!({"unit": "chapters"}));
    let file = t.fake.reader_put(&format!("{FOLDER}/S/{name}"), &reader);
    if name == "series.json" {
        t.fake.hide_from_search(&file.pid);
    }
    t.server
        .facts
        .lock()
        .entry("S".into())
        .or_default()
        .insert("tag".into(), json!("Bunko"));
    t.server.compile("S");
    t.idle();
    let remote = t.remote_json(&format!("S/{name}"));
    assert_eq!(remote["unit"], "chapters");
    assert_eq!(remote["tag"], "Bunko");
    assert_eq!(t.server.calls().len(), 1);
    assert!(t.s().conflicts().is_empty());
}

#[test]
fn a_lagging_name_search_does_not_block_the_merge() {
    merge_after_empty_search("series.json");
}

#[test]
fn an_existing_file_with_different_capitalization_is_merged_in_place() {
    merge_after_empty_search("Series.json");
}

#[test]
fn old_create_warnings_clear_only_after_a_merge_and_a_later_write() {
    let mut t = T::new(
        FakeBackend::onedrive_like(),
        &[("A/series.json", b"{}"), ("B/series.json", b"{}")],
    );
    t.adopted();
    t.stop();
    // Recreate two old conditional-create failures. Only A has since
    // published its merge. The other error at A must survive the cleanup.
    {
        let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        for (seq, name) in [(100, "A"), (101, "B")] {
            let parent = t.fake.node_at(&format!("{FOLDER}/{name}")).unwrap().pid;
            let path = format!("{name}/series.json");
            db.execute(
                "INSERT INTO outbox (op_id, seq, kind, dest, mode, origin, durability, parent_pid, state, created_at, size)
                 VALUES (?1, ?1, 'put', ?2, 'replace', 'compiler', 'deferred', ?3, 'CONFLICT', 1, 2)",
                rusqlite::params![seq, path, parent],
            ).unwrap();
            db.execute(
                "INSERT INTO conflict(kind,path,detail,first_seen)
                 VALUES('lost-write', ?1, 'name already exists', 2)",
                [&path],
            )
            .unwrap();
            if name == "B" {
                db.execute("UPDATE ledger SET at = 1 WHERE parent_pid = ?1", [&parent])
                    .unwrap();
            }
        }
        db.execute(
            "INSERT INTO conflict(kind,path,detail,first_seen)
             VALUES('lost-write', 'A/series.json', 'unreadable', 2)",
            [],
        )
        .unwrap();
    }
    t.start(None);
    t.adopted();
    let remaining = t.s().conflicts();
    assert_eq!(remaining.len(), 2, "{remaining:?}");
    assert_eq!(remaining[0].1, "B/series.json");
    assert_eq!(remaining[1].2, "unreadable");
    t.server.compile("B");
    t.idle();
    assert_eq!(t.s().conflicts(), remaining[1..]);
}

#[test]
fn first_adoption_applies_all_series_json_before_any_compile_write() {
    let catalog = serde_json::to_vec(&json!({
        "version": 1, "updated_at": "2026-01-09T00:00:00.000Z",
        "series": [
            {"series_title": "A", "titles": {"native": "from the catalog"},
             "updated_at": "2026-01-01T00:00:00.000Z"},
            {"series_title": "c", "tag": "c-tag", "unit": "chapters",
             "updated_at": "2026-01-05T00:00:00.000Z"},
            {"series_title": "Gone", "tag": "nowhere", "updated_at": "2026-01-02T00:00:00.000Z"},
        ]
    }))
    .unwrap();
    let a = series(
        "2026-01-03T00:00:00.000Z",
        json!({"titles": {"native": "A"}}),
    );
    let b = series("2026-01-04T00:00:00.000Z", json!({"tag": "b"}));
    // A compile queued after the first sync but before the server's hooks (and so
    // the adoption) are in: it must wait for the adoption.
    let early = |s: &Arc<Store>, root: &Path, scratch: &Path| {
        assert!(s.wait_steady(WAIT));
        assert!(!s.adopted());
        let w = WriteIntent::new(
            Mode::Replace { base: None },
            Origin::Compiler,
            Durability::Deferred,
        );
        let tmp = scratch.join("early-catalog");
        std::fs::write(&tmp, b"{\"version\":1}").unwrap();
        fs::publish(&tmp, root.join("catalog.json"), &w).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(s.outbox()[0].state, "HELD", "{:?}", s.outbox());
    };
    let mut t = T::with(
        FakeBackend::drive_like(),
        &[
            ("A/series.json", &a),
            ("A/v.cbz", b"zip"),
            ("B/series.json", &b),
            ("C/v.cbz", b"zip"),
            ("catalog.json", &catalog),
        ],
        Some(&early),
    );
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    t.adopted();
    let calls = t.server.calls();
    let order: Vec<&str> = calls.iter().map(|c| c.series.as_str()).collect();
    assert_eq!(order, vec!["A", "B", "C"], "{calls:?}");
    // Every fact went in before Bunko wrote anything.
    assert!(calls.iter().all(|c| c.uploads == 0), "{calls:?}");
    // The facts-only body synthesized from the catalog entry (module docs).
    assert_eq!(
        calls[2].body,
        json!({"version": 2, "updated_at": "2026-01-05T00:00:00.000Z",
               "tag": "c-tag", "unit": "chapters"})
    );
    assert_eq!(
        calls[0].body["titles"]["native"], "A",
        "series.json wins over the catalog"
    );
    let rows = t.s().submissions();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|r| r.2 == "applied"), "{rows:?}");
    // After the adoption the queued compiles went out.
    assert!(t.fake.upload_log().iter().any(|n| n == "catalog.json"));
    assert_eq!(t.remote_json("C/series.json")["tag"], "c-tag");
    // Adoption happens once per store.
    t.stop();
    t.start(None);
    t.adopted();
    assert_eq!(t.server.calls().len(), 3);
}

#[test]
fn a_refused_submission_is_a_conflict_and_the_compile_proceeds() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    t.server.refuse.lock().insert("S".into());
    t.fake
        .reader_put(&format!("{FOLDER}/S/series.json"), b"not json at all");
    t.sync_feed();
    // The submission is marked refused, then its conflict row is added: wait for both.
    wait_until("the refusal and its conflict", || {
        t.s().submissions().iter().any(|r| r.2 == "refused")
            && t.s()
                .conflicts()
                .iter()
                .any(|c| c.0 == "lost-write" && c.1 == "S/series.json")
    });
    // The compile overwrites the refused version (provider history keeps it).
    t.server.facts.lock().insert(
        "S".into(),
        Map::from_iter([("tag".to_string(), json!("ours"))]),
    );
    t.server.compile("S");
    t.idle();
    assert_eq!(t.remote_json("S/series.json")["tag"], "ours");
}

#[test]
fn a_restart_mid_fetch_resumes_the_submission() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    t.s()
        .set_failpoint(Some(Arc::new(|at: &str| at == "SUBMISSION_FETCHING")));
    let body = series("2026-04-01T00:00:00.000Z", json!({"tag": "late"}));
    t.fake.reader_put(&format!("{FOLDER}/S/series.json"), &body);
    t.sync_feed();
    wait_until("the crash", || t.s().crashed());
    assert_eq!(t.s().submissions()[0].2, "fetching");
    assert!(t.server.calls().is_empty());
    t.stop();
    t.start(None);
    assert!(t.s().wait_steady(WAIT));
    wait_until("the resumed submission", || {
        t.s().submissions().iter().all(|r| r.2 == "applied")
    });
    let calls = t.server.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].body["tag"], "late");
    t.idle();
    assert_eq!(t.remote_json("S/series.json")["tag"], "late");
}

/// A rebuild deletes `index.sqlite` but keeps `state.sqlite` and `submissions/`, and the
/// pending rows resume as soon as the hooks are installed, before the full sync has
/// filled the new index. A reader's own `series.json` still reaches the server whole:
/// only a row a duplicate merge opened for a losing copy is cut to its facts.
#[test]
fn a_submission_resumed_after_an_index_rebuild_keeps_its_offsets() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    t.server.busy.lock().insert("S".into(), usize::MAX);
    let body = series(
        "2026-04-01T00:00:00.000Z",
        json!({"tag": "reader", "spine_offset": 12, "volumes": [{"volume_uuid": "v1", "offset": 3}]}),
    );
    t.fake.reader_put(&format!("{FOLDER}/S/series.json"), &body);
    t.sync_feed();
    wait_until("the queued submission", || {
        t.s().submissions().iter().any(|r| r.2 == "queued") && !t.server.calls().is_empty()
    });
    t.stop();
    let dir = t.tmp.path().join("cloud/s");
    for f in ["index.sqlite", "index.sqlite-wal", "index.sqlite-shm"] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    for d in ["blobs", "spool"] {
        let _ = std::fs::remove_dir_all(dir.join(d));
    }
    t.server.busy.lock().clear();
    t.server.calls.lock().clear();
    // The recompile would publish into a library still syncing: not what is tested.
    t.server.recompile.store(false, Ordering::Release);
    // A slow provider: the resumed row is answered long before the full sync is done.
    t.fake.set_latency(Duration::from_millis(200));
    t.start(None);
    wait_until("the resumed submission", || {
        t.s().submissions().iter().all(|r| r.2 == "applied")
    });
    let calls = t.server.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].body["tag"], "reader");
    assert_eq!(calls[0].body["spine_offset"], 12, "{calls:?}");
    assert_eq!(calls[0].body["volumes"][0]["offset"], 3, "{calls:?}");
    t.fake.set_latency(Duration::ZERO);
}

#[test]
fn compiles_of_a_series_wait_for_its_unanswered_submission() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.adopted();
    t.server.recompile.store(false, Ordering::Release);
    // The reader's version arrives; its read is slow, the compile is already queued.
    t.fake.set_latency(Duration::from_millis(300));
    let reader = series("2026-05-01T00:00:00.000Z", json!({"tag": "reader"}));
    t.fake
        .reader_put(&format!("{FOLDER}/S/series.json"), &reader);
    t.s().feed().poll_now();
    wait_until("the submission", || !t.s().submissions().is_empty());
    // A base on the version still being fetched is refused (not merged yet, D8)…
    let base = fs::metadata(t.abs("S/series.json"))
        .unwrap()
        .version()
        .cloned()
        .map(|v| Version::new(v.as_str()));
    let tmp = t.tmp.path().join("c");
    std::fs::write(&tmp, b"{\"tag\":\"compiled\"}").unwrap();
    if t.s().submissions()[0].2 == "fetching" {
        let w = WriteIntent::new(
            Mode::Replace { base },
            Origin::Compiler,
            Durability::Deferred,
        );
        let e = fs::publish(&tmp, t.abs("S/series.json"), &w).unwrap_err();
        assert!(bunko_store::is_conflict(&e), "{e}");
    }
    // …and a compile without one waits for the answer.
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Compiler,
        Durability::Deferred,
    );
    fs::publish(&tmp, t.abs("S/series.json"), &w).unwrap();
    // While the submission is unanswered, the compile stays HELD.
    let held = t.s().outbox();
    if t.s().submissions()[0].2 != "applied" {
        assert!(matches!(held[0].state, "HELD" | "STAGED"), "{held:?}");
    }
    t.idle();
    assert_eq!(t.server.calls().len(), 1);
    let order = t.fake.upload_log();
    assert_eq!(order.last().map(String::as_str), Some("series.json"));
    assert_eq!(t.remote_json("S/series.json")["tag"], "compiled");
}

#[test]
fn a_busy_server_is_asked_again_and_nothing_is_lost() {
    let body = series("2026-06-01T00:00:00.000Z", json!({"tag": "reader"}));
    let t = T::build(
        FakeBackend::drive_like(),
        &[("S/v.cbz", b"zip"), ("S/series.json", &body)],
        None,
        &[("S", 3)],
    );
    t.adopted();
    let calls = t.server.calls();
    assert_eq!(calls.len(), 4, "asked until it answered: {calls:?}");
    let rows = t.s().submissions();
    assert!(rows.iter().all(|r| r.2 == "applied"), "{rows:?}");
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert_eq!(t.remote_json("S/series.json")["tag"], "reader");
}

#[test]
fn a_compile_overwrites_a_foreign_catalog_json() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("S/v.cbz", b"zip"),
            ("catalog.json", b"{\"version\":1,\"series\":[]}"),
        ],
    );
    t.adopted();
    // The reader rewrites it after the adoption; the compile replaces that version.
    t.fake.reader_put(
        &format!("{FOLDER}/catalog.json"),
        b"{\"version\":1,\"from\":\"reader\"}",
    );
    t.sync_feed();
    let dest = t.abs("catalog.json");
    let base = fs::metadata(&dest).unwrap().version().cloned();
    assert!(base.is_some());
    let tmp = t.tmp.path().join("catalog");
    std::fs::write(&tmp, b"{\"version\":1,\"from\":\"bunko\"}").unwrap();
    let w = WriteIntent::new(
        Mode::Replace { base },
        Origin::Compiler,
        Durability::Deferred,
    );
    fs::publish(&tmp, &dest, &w).unwrap();
    t.idle();
    assert_eq!(t.remote_json("catalog.json")["from"], "bunko");
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
}

fn kept_files(t: &T) -> usize {
    std::fs::read_dir(t.tmp.path().join("cloud/s/submissions")).map_or(0, |d| d.count())
}

/// The bytes of a reader's version are kept until the server has merged them, or the
/// admin has read that it refused them: Bunko writes its own file over that version.
#[test]
fn the_kept_bytes_of_an_answered_submission_go() {
    let a = series("2026-01-01T00:00:00.000Z", json!({"unit": "volumes"}));
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[("A/series.json", &a), ("B/series.json", &a)],
    );
    t.adopted();
    for n in 2..5 {
        let v = series(&format!("2026-0{n}-01T00:00:00.000Z"), json!({"n": n}));
        t.fake.reader_put(&format!("{FOLDER}/A/series.json"), &v);
        t.sync_feed();
        wait_until("the merge", || t.server.calls().len() == n + 1);
    }
    t.idle();
    t.server.refuse.lock().insert("B".into());
    let v = series("2026-06-01T00:00:00.000Z", json!({"n": 6}));
    t.fake.reader_put(&format!("{FOLDER}/B/series.json"), &v);
    t.sync_feed();
    let refused = || t.s().submissions().iter().any(|r| r.2 == "refused");
    wait_until("the refusal", refused);
    let dir = t.tmp.path().join("cloud/s/submissions");
    let kept = |t: &T| -> Vec<Vec<u8>> {
        let d = t.tmp.path().join("cloud/s/submissions");
        let files = std::fs::read_dir(d).unwrap().flatten();
        files.map(|f| std::fs::read(f.path()).unwrap()).collect()
    };
    wait_until("the merged bytes to go", || kept_files(&t) == 1);
    assert_eq!(kept(&t), std::slice::from_ref(&v), "the refused version");
    let told = t.s().conflicts();
    assert!(told[0].2.contains("kept on this server"), "{told:?}");
    let sql = |t: &T, sql: &str| {
        let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        db.busy_timeout(Duration::from_secs(20)).unwrap();
        db.execute_batch(sql).unwrap();
    };
    let rows = |t: &T, sql: &str| {
        let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        db.busy_timeout(Duration::from_secs(20)).unwrap();
        db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap()
    };
    let looks = |t: &T| {
        let n = t.s().housekeeping().1;
        wait_until("looks at the rows", || t.s().housekeeping().1 > n + 2);
    };
    let all = rows(&t, "SELECT COUNT(*) FROM submission");
    assert!(all >= 6, "{all}");
    // What an older build left of a merged one goes too. Bytes nothing is known of stay.
    let applied = rows(&t, "SELECT MIN(id) FROM submission WHERE state = 'applied'");
    t.stop();
    std::fs::write(dir.join(format!("{applied}.json")), &v).unwrap();
    std::fs::write(dir.join("9999.json"), b"whose?").unwrap();
    t.start(None);
    wait_until("the leftover to go", || kept_files(&t) == 2);
    // However old a row is: it goes when its version has been missing for long.
    sql(&t, "UPDATE submission SET seen_at = 1");
    looks(&t);
    assert_eq!(rows(&t, "SELECT COUNT(*) FROM submission"), all);
    sql(&t, "UPDATE absent SET since = 1");
    wait_until("the old answers to go", || {
        rows(&t, "SELECT COUNT(*) FROM submission") < all
    });
    // Another version, refused too, then the first is overtaken by it.
    let w = series("2026-07-01T00:00:00.000Z", json!({"n": 7}));
    t.fake.reader_put(&format!("{FOLDER}/B/series.json"), &w);
    t.sync_feed();
    wait_until("the second refusal", || kept(&t).contains(&w));
    looks(&t);
    sql(&t, "UPDATE absent SET since = 1");
    looks(&t);
    let refused = "SELECT COUNT(*) FROM submission WHERE state = 'refused'";
    assert_eq!(rows(&t, refused), 2, "the admin has not read of them");
    assert!(kept(&t).contains(&v) && kept(&t).contains(&w));
    t.s().dismiss_conflicts(None).unwrap();
    wait_until("the refused bytes to go", || kept_files(&t) == 1);
    looks(&t);
    sql(&t, "UPDATE absent SET since = 1");
    wait_until("only what the library holds", || rows(&t, refused) == 1);
    looks(&t);
    assert_eq!(
        rows(&t, refused),
        1,
        "what the library holds is still known to be refused"
    );
    assert_eq!(kept(&t), [b"whose?".to_vec()]);
}
