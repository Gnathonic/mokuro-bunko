//! The feed engine (plan M2 task 3, spec §5.3, §5.4, D19, D20): FakeBackend, paused
//! tokio time.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bunko_remote::backend::{BErr, Backend, OpCtx, UploadSource, UploadTarget};
use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::feed::{
    CloudHooks, EngineState, Feed, FeedConfig, FeedHandle, FeedState, SubmissionResult,
};
use bunko_remote::index::{Index, RelPath};
use bunko_store::WatchEvent;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::Instant;

const ROOT: &str = "/cloud/test/library";
const LONG: Duration = Duration::from_secs(4 * 3600);
const GRACE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
enum H {
    Moved(PathBuf, PathBuf, bool),
    Removed(PathBuf, bool),
    Sidecar(PathBuf),
}

struct Rec {
    tx: mpsc::UnboundedSender<(Instant, H)>,
    no_facts: Mutex<HashSet<PathBuf>>,
    /// How many deletes came together, each time.
    together: Mutex<Vec<usize>>,
}

impl CloudHooks for Rec {
    fn moved(&self, from: &Path, to: &Path, is_dir: bool) {
        let _ = self.tx.send((
            Instant::now(),
            H::Moved(from.to_path_buf(), to.to_path_buf(), is_dir),
        ));
    }
    fn removed(&self, path: &Path, is_dir: bool) {
        let _ = self
            .tx
            .send((Instant::now(), H::Removed(path.to_path_buf(), is_dir)));
    }
    fn all_removed(&self, gone: &[(PathBuf, bool)]) {
        self.together.lock().push(gone.len());
        for (path, is_dir) in gone {
            self.removed(path, *is_dir);
        }
    }
    fn sidecar_overwritten(&self, path: &Path) {
        let _ = self
            .tx
            .send((Instant::now(), H::Sidecar(path.to_path_buf())));
    }
    fn series_submission(&self, _series_dir: &Path, _bytes: &[u8]) -> SubmissionResult {
        SubmissionResult::Applied
    }
    fn ocr_discarded(&self, _path: &Path) {}
    fn has_series_facts(&self, series_dir: &Path) -> bool {
        !self.no_facts.lock().contains(series_dir)
    }
}

/// Names whose upserts are "ours" (a stand-in for the ledger).
#[derive(Default)]
struct Echoes {
    names: Mutex<HashSet<String>>,
    /// Pids a sweep leaves alone (files Bunko wrote a while ago only).
    kept: Mutex<HashSet<String>>,
}

impl FeedState for Echoes {
    fn is_own_echo(&self, _pid: &str, _parent: Option<&str>, name: &str, _cver: &str) -> bool {
        self.names.lock().contains(name)
    }
    fn keep_on_sweep(&self, pid: &str) -> bool {
        self.kept.lock().contains(pid)
    }
}

fn abs(rel: &str) -> PathBuf {
    let mut p = PathBuf::from(ROOT);
    for s in rel.split('/').filter(|s| !s.is_empty()) {
        p.push(s);
    }
    p
}

fn rel(s: &str) -> RelPath {
    RelPath::parse(s).unwrap()
}

fn added(r: &str, is_dir: bool) -> WatchEvent {
    WatchEvent::Added {
        path: abs(r),
        is_dir,
    }
}

fn removed(r: &str, is_dir: bool) -> WatchEvent {
    WatchEvent::Removed {
        path: abs(r),
        is_dir,
    }
}

fn config() -> FeedConfig {
    FeedConfig {
        poll_active: Duration::from_secs(30),
        poll_idle: Duration::from_secs(60),
        quiet: GRACE,
        // The D19 tests below use small libraries; the shipped minimum (200) is
        // covered by `deleting_a_series_from_a_small_library_does_not_trip_d19`.
        suspect_min_removals: 10,
        ..FeedConfig::new(ROOT, "mokuro-reader")
    }
}

struct Rig {
    dir: tempfile::TempDir,
    fake: Arc<FakeBackend>,
    index: Arc<Mutex<Index>>,
    events: mpsc::UnboundedReceiver<WatchEvent>,
    hooks: mpsc::UnboundedReceiver<(Instant, H)>,
    rec: Arc<Rec>,
    echoes: Arc<Echoes>,
    json: Arc<Mutex<Vec<(String, String, String)>>>,
    feed: FeedHandle,
}

fn rig(fake: FakeBackend) -> Rig {
    rig_with(Arc::new(fake), config(), None)
}

fn rig_with(fake: Arc<FakeBackend>, cfg: FeedConfig, dir: Option<tempfile::TempDir>) -> Rig {
    let dir = dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
    let index = Arc::new(Mutex::new(
        Index::open(&dir.path().join("index.sqlite")).unwrap(),
    ));
    let (etx, events) = mpsc::unbounded_channel();
    let (htx, hooks) = mpsc::unbounded_channel();
    let rec = Arc::new(Rec {
        tx: htx,
        no_facts: Mutex::new(HashSet::new()),
        together: Mutex::default(),
    });
    let echoes = Arc::new(Echoes::default());
    let json = Arc::new(Mutex::new(Vec::new()));
    let j = json.clone();
    let feed = Feed::new(fake.clone(), index.clone(), cfg)
        .with_hooks(rec.clone())
        .with_state(echoes.clone())
        .on_foreign_json(Arc::new(move |r: &RelPath, pid: &str, cver: &str| {
            j.lock()
                .push((r.to_string(), pid.to_string(), cver.to_string()));
        }));
    feed.add_sink(Arc::new(move |e| {
        let _ = etx.send(e);
    }));
    let feed = feed.spawn(&tokio::runtime::Handle::current());
    Rig {
        dir,
        fake,
        index,
        events,
        hooks,
        rec,
        echoes,
        json,
        feed,
    }
}

impl Rig {
    async fn steady(&self) {
        self.feed
            .wait_steady(LONG)
            .await
            .unwrap_or_else(|s| panic!("never steady: {s:?}"));
    }

    async fn next(&mut self) -> WatchEvent {
        match tokio::time::timeout(LONG, self.events.recv()).await {
            Ok(Some(e)) => e,
            Ok(None) => panic!("the feed is gone"),
            Err(_) => panic!("no event; state {:?}", self.feed.state()),
        }
    }

    /// Events up to and including the first that `pred` accepts.
    async fn until(&mut self, mut pred: impl FnMut(&WatchEvent) -> bool) -> Vec<WatchEvent> {
        let mut out = Vec::new();
        loop {
            let e = self.next().await;
            let stop = pred(&e);
            out.push(e);
            if stop {
                return out;
            }
        }
    }

    fn drain(&mut self) -> Vec<WatchEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    async fn hook(&mut self) -> (Instant, H) {
        tokio::time::timeout(LONG, self.hooks.recv())
            .await
            .expect("a hook")
            .expect("the feed is alive")
    }

    fn hooks_now(&mut self) -> Vec<H> {
        let mut out = Vec::new();
        while let Ok((_, h)) = self.hooks.try_recv() {
            out.push(h);
        }
        out
    }

    fn has(&self, r: &str) -> bool {
        self.index.lock().lookup(&rel(r)).is_some()
    }

    /// Start, finish the first sync and swallow its events.
    async fn ready(&mut self) {
        self.steady().await;
        self.until(|e| *e == WatchEvent::Rescan).await;
        self.drain();
    }
}

fn put(f: &FakeBackend, path: &str) {
    f.reader_put(&format!("mokuro-reader/{path}"), path.as_bytes());
}

fn seed(f: &FakeBackend, paths: &[&str]) {
    f.reader_mkdir("mokuro-reader");
    for p in paths {
        put(f, p);
    }
}

/// `series` folders of `vols` volumes each: `S{i}/v{j}.cbz`.
fn seed_series(f: &FakeBackend, series: usize, vols: usize) {
    f.reader_mkdir("mokuro-reader");
    for i in 0..series {
        for j in 0..vols {
            put(f, &format!("S{i}/v{j}.cbz"));
        }
    }
}

// ---- first sync and arrivals ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn first_sync_emits_added_for_every_entry_then_rescan() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz", "A/v1.mokuro", "B/v2.cbz"]);
    let mut r = rig(f);
    r.steady().await;
    let evs = r.until(|e| *e == WatchEvent::Rescan).await;
    assert_eq!(evs.last(), Some(&WatchEvent::Rescan));
    let got: BTreeSet<String> = evs[..evs.len() - 1]
        .iter()
        .map(|e| match e {
            WatchEvent::Added { path, is_dir } => format!("{}:{is_dir}", path.display()),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    let want: BTreeSet<String> = [
        ("A", true),
        ("A/v1.cbz", false),
        ("A/v1.mokuro", false),
        ("B", true),
        ("B/v2.cbz", false),
    ]
    .iter()
    .map(|(p, d)| format!("{}:{d}", abs(p).display()))
    .collect();
    assert_eq!(got, want);
    assert_eq!(evs.len(), 6, "each entry once: {evs:?}");
    assert!(r.hooks_now().is_empty());
}

#[tokio::test(start_paused = true)]
async fn reader_upload_is_added() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    put(&r.fake, "A/v2.cbz");
    assert_eq!(r.next().await, added("A/v2.cbz", false));

    // A new series folder with a volume: each shows once (the folder's listing adds
    // nothing new).
    put(&r.fake, "C/v1.cbz");
    let evs = r.until(|e| *e == added("C/v1.cbz", false)).await;
    assert_eq!(evs, vec![added("C", true), added("C/v1.cbz", false)]);
    r.feed.poll_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(r.drain().is_empty());
    assert!(r.hooks_now().is_empty());
}

#[tokio::test(start_paused = true)]
async fn folder_moved_in_from_outside_is_listed() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    f.reader_put("elsewhere/S/v1.cbz", b"x");
    f.reader_put("elsewhere/S/v2.cbz", b"y");
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_rename("elsewhere/S", "mokuro-reader/S");
    let mut evs = vec![r.next().await];
    tokio::time::sleep(Duration::from_secs(1)).await;
    evs.extend(r.drain());
    evs.sort_by_key(|e| format!("{e:?}"));
    let mut want = vec![
        added("S", true),
        added("S/v1.cbz", false),
        added("S/v2.cbz", false),
    ];
    want.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(evs, want);
    assert!(r.has("S/v2.cbz"));
}

// ---- moves and deletes (D20) ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn reader_folder_rename_runs_moved_hook_immediately() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz", "B/v2.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    let t0 = Instant::now();
    r.fake.reader_rename("mokuro-reader/A", "mokuro-reader/A2");
    let evs = r.until(|e| matches!(e, WatchEvent::Added { .. })).await;
    assert_eq!(evs, vec![removed("A", true), added("A2", true)]);
    let (at, h) = r.hook().await;
    assert_eq!(h, H::Moved(abs("A"), abs("A2"), true));
    assert!(at - t0 <= Duration::from_secs(60), "within one poll");
    // Long past the grace: nothing else.
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(r.hooks_now().is_empty());
    assert!(r.has("A2/v1.cbz") && !r.has("A"));
}

#[tokio::test(start_paused = true)]
async fn reader_delete_runs_removed_hook_only_after_grace() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz", "A/v2.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_delete("mokuro-reader/A/v1.cbz");
    assert_eq!(r.next().await, removed("A/v1.cbz", false));
    let seen = Instant::now();
    assert!(!r.has("A/v1.cbz"));
    assert!(r.hooks_now().is_empty(), "no hook before the grace");
    assert!(r.feed.recently_removed(&abs("A/v1.cbz")).is_some());
    assert!(r.feed.recently_removed(&abs("A/v2.cbz")).is_none());

    let (at, h) = r.hook().await;
    assert_eq!(h, H::Removed(abs("A/v1.cbz"), false));
    let waited = at - seen;
    assert!(
        waited >= GRACE && waited <= GRACE + Duration::from_secs(5),
        "hook after {waited:?}"
    );
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert!(r.hooks_now().is_empty(), "once");
    assert!(r.feed.recently_removed(&abs("A/v1.cbz")).is_none());
}

#[tokio::test(start_paused = true)]
async fn delete_and_recreate_of_one_pid_within_grace_is_a_move() {
    // MEGA (a push feed): the delete and the create of one handle land in two batches.
    let f = FakeBackend::mega_like();
    seed(&f, &["A/v1.cbz", "B/x.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    let pid = r.fake.reader_detach("mokuro-reader/A/v1.cbz");
    assert_eq!(r.next().await, removed("A/v1.cbz", false));
    assert!(r.feed.recently_removed(&abs("A/v1.cbz")).is_some());
    tokio::time::sleep(Duration::from_secs(30)).await;
    r.fake.reader_attach(&pid, "mokuro-reader/B/v1.cbz");
    assert_eq!(r.next().await, added("B/v1.cbz", false));
    let (_, h) = r.hook().await;
    assert_eq!(h, H::Moved(abs("A/v1.cbz"), abs("B/v1.cbz"), false));
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(r.hooks_now().is_empty(), "no removed hook for a move");
}

#[tokio::test(start_paused = true)]
async fn cloud_delete_runs_hooks_after_grace() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 6, 4);
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_delete("mokuro-reader/S1");
    let evs = r.until(|e| *e == removed("S1", true)).await;
    let seen = Instant::now();
    let mut want: Vec<WatchEvent> = (0..4)
        .map(|j| removed(&format!("S1/v{j}.cbz"), false))
        .collect();
    want.push(removed("S1", true));
    assert_eq!(evs, want, "children first");
    assert_eq!(r.feed.state(), EngineState::Steady);
    assert!(!r.has("S1") && r.has("S2/v0.cbz"));
    assert!(
        r.feed.recently_removed(&abs("S1/v3.cbz")).is_some(),
        "under a removed folder"
    );
    assert!(r.hooks_now().is_empty());

    let (at, h) = r.hook().await;
    assert_eq!(h, H::Removed(abs("S1"), true), "one hook for the folder");
    assert!(at - seen >= GRACE);
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(r.hooks_now().is_empty(), "no per-volume hooks");
}

#[tokio::test(start_paused = true)]
async fn webdav_plain_folder_move_is_one_moved_hook() {
    // Path ids: the move arrives as removals of the old pids and upserts of new ones.
    let f = FakeBackend::webdav_plain();
    seed(&f, &["A/v1.cbz", "A/v1.mokuro", "B/x.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_rename("mokuro-reader/A", "mokuro-reader/C");
    let mut evs = vec![r.next().await];
    tokio::time::sleep(Duration::from_secs(1)).await;
    evs.extend(r.drain());
    for e in [
        added("C", true),
        added("C/v1.cbz", false),
        added("C/v1.mokuro", false),
        removed("A", true),
        removed("A/v1.cbz", false),
        removed("A/v1.mokuro", false),
    ] {
        assert!(evs.contains(&e), "{e:?} missing from {evs:?}");
    }
    assert_eq!(r.hook().await.1, H::Moved(abs("A"), abs("C"), true));
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(
        r.hooks_now().is_empty(),
        "no removed hooks: {:?}",
        r.hooks_now()
    );
    assert!(r.has("C/v1.mokuro") && !r.has("A"));

    // A file rename too.
    r.fake
        .reader_rename("mokuro-reader/B/x.cbz", "mokuro-reader/B/y.cbz");
    assert_eq!(
        r.hook().await.1,
        H::Moved(abs("B/x.cbz"), abs("B/y.cbz"), false)
    );
}

#[tokio::test(start_paused = true)]
async fn sidecar_overwrite_and_foreign_json_are_reported() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz", "A/v1.mokuro", "A/v1.edit.mokuro"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake
        .reader_put("mokuro-reader/A/v1.mokuro", b"reader edit");
    assert_eq!(r.next().await, added("A/v1.mokuro", false));
    assert_eq!(r.hook().await.1, H::Sidecar(abs("A/v1.mokuro")));
    r.fake
        .reader_put("mokuro-reader/A/v1.edit.mokuro", b"layer edit");
    assert_eq!(r.next().await, added("A/v1.edit.mokuro", false));
    assert_eq!(r.hook().await.1, H::Sidecar(abs("A/v1.edit.mokuro")));
    assert!(r.json.lock().is_empty());

    let n = r.fake.reader_put("mokuro-reader/A/series.json", b"{}");
    assert_eq!(r.next().await, added("A/series.json", false));
    assert_eq!(
        r.json.lock().clone(),
        vec![("A/series.json".to_string(), n.pid.clone(), n.cver.clone())]
    );
    assert!(r.hooks_now().is_empty(), "a json file is no sidecar");

    // Our own series.json moved with its folder into a series without facts.
    r.json.lock().clear();
    r.rec.no_facts.lock().insert(abs("A2"));
    r.fake.reader_rename("mokuro-reader/A", "mokuro-reader/A2");
    assert_eq!(r.hook().await.1, H::Moved(abs("A"), abs("A2"), true));
    assert_eq!(
        r.json.lock().clone(),
        vec![("A2/series.json".to_string(), n.pid, n.cver)]
    );
}

// ---- echoes, resync, restart ----------------------------------------------------

#[tokio::test(start_paused = true)]
async fn own_echo_emits_no_event() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.echoes
        .names
        .lock()
        .extend(["v1.cbz".to_string(), "v9.cbz".to_string()]);

    // Bunko replaces v1.cbz: an exact ledger echo of a known node.
    let bytes = b"bunko output";
    let src = r.dir.path().join("src");
    std::fs::write(&src, bytes).unwrap();
    let pid = r.fake.node_at("mokuro-reader/A/v1.cbz").unwrap().pid;
    let mut op = OpCtx::default();
    let up = r
        .fake
        .upload(
            UploadTarget::Replace {
                pid: &pid,
                if_cver: None,
            },
            UploadSource::File {
                path: &src,
                size: bytes.len() as u64,
                sha256: Sha256::digest(bytes).into(),
            },
            &mut op,
        )
        .await
        .unwrap();
    // A ledger echo of a node the index never saw still shows.
    let a = r.fake.node_at("mokuro-reader/A").unwrap().pid;
    r.fake
        .upload(
            UploadTarget::New {
                parent: &a,
                name: "v9.cbz",
            },
            UploadSource::File {
                path: &src,
                size: bytes.len() as u64,
                sha256: Sha256::digest(bytes).into(),
            },
            &mut op,
        )
        .await
        .unwrap();
    put(&r.fake, "A/control.cbz");
    let evs = r.until(|e| *e == added("A/control.cbz", false)).await;
    assert_eq!(
        evs,
        vec![added("A/v9.cbz", false), added("A/control.cbz", false)]
    );
    let e = r.index.lock().lookup(&rel("A/v1.cbz")).unwrap();
    assert_eq!(
        e.cver.as_deref(),
        Some(up.cver.as_str()),
        "metadata still updated"
    );
    assert!(r.hooks_now().is_empty());
}

#[tokio::test(start_paused = true)]
async fn lose_cursor_resyncs_without_spurious_removed() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 3, 3);
    let mut r = rig(f);
    r.ready().await;
    let syncs = r.fake.calls(FakeOp::StartCursor);
    r.fake.lose_cursor();
    put(&r.fake, "S0/new.cbz");
    r.feed.poll_now();
    let evs = r.until(|e| *e == WatchEvent::Rescan).await;
    assert_eq!(evs, vec![added("S0/new.cbz", false), WatchEvent::Rescan]);
    assert_eq!(
        r.fake.calls(FakeOp::StartCursor),
        syncs + 1,
        "one full resync"
    );
    r.steady().await;
    assert!(r.has("S2/v2.cbz"));
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(r.hooks_now().is_empty());
    assert!(r.drain().is_empty());
}

/// A WebDAV server can answer a listing it gave up on part-way as if it were whole.
/// A full sync sweeps nothing on the word of a listing that leaves out what is still
/// there: it fails as transient and lists again.
#[tokio::test(start_paused = true)]
async fn webdav_full_listing_cut_short_sweeps_nothing() {
    let f = FakeBackend::webdav_plain();
    seed(&f, &["A/v1.cbz", "A/v1.mokuro", "B/v2.cbz", "C/v3.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    // One file is gone for real; the listing also leaves out a file and a folder
    // that are not.
    r.fake.reader_delete("mokuro-reader/C/v3.cbz");
    r.fake
        .leave_out_of_listings(&["mokuro-reader/A/v1.mokuro", "mokuro-reader/B"]);
    let lists = r.fake.calls(FakeOp::ListAll);
    r.fake.lose_cursor();
    r.feed.poll_now();
    r.feed
        .wait_for(|s| *s == EngineState::Offline, LONG)
        .await
        .unwrap();
    assert!(r.fake.calls(FakeOp::ListAll) >= lists + 3);
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert_eq!(r.drain(), vec![]);
    assert!(r.hooks_now().is_empty());
    for p in ["A/v1.mokuro", "B", "B/v2.cbz", "C/v3.cbz"] {
        assert!(r.has(p), "{p}");
    }

    // The listing is whole again: only what is gone goes.
    r.fake.leave_out_of_listings(&[]);
    let evs = r.until(|e| *e == WatchEvent::Rescan).await;
    assert_eq!(evs, vec![removed("C/v3.cbz", false), WatchEvent::Rescan]);
    r.steady().await;
    for p in ["A/v1.mokuro", "B", "B/v2.cbz"] {
        assert!(r.has(p), "{p}");
    }
}

/// The sweep asks once per removed subtree, and only where a pid is a path.
#[tokio::test(start_paused = true)]
async fn full_sync_sweep_asks_for_the_top_of_each_removed_subtree() {
    for (f, asked) in [
        (FakeBackend::webdav_plain(), 2),
        (FakeBackend::drive_like(), 0),
    ] {
        seed(&f, &["A/v1.cbz", "A/v1.mokuro", "B/v2.cbz", "B/v2.mokuro"]);
        let mut r = rig(f);
        r.ready().await;
        r.fake.reader_delete("mokuro-reader/B");
        r.fake.reader_delete("mokuro-reader/A/v1.mokuro");
        let stats = r.fake.calls(FakeOp::Stat);
        r.fake.lose_cursor();
        r.feed.poll_now();
        let evs = r.until(|e| *e == WatchEvent::Rescan).await;
        let gone: BTreeSet<PathBuf> = evs
            .iter()
            .filter_map(|e| match e {
                WatchEvent::Removed { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        assert!(
            gone.contains(&abs("B")) && gone.contains(&abs("A/v1.mokuro")),
            "{evs:?}"
        );
        assert_eq!(r.fake.calls(FakeOp::Stat) - stats, asked);
    }
}

#[tokio::test(start_paused = true)]
async fn restart_resumes_from_the_persisted_cursor() {
    let f = Arc::new(FakeBackend::drive_like());
    seed(&f, &["A/v1.cbz"]);
    let r = rig_with(f.clone(), config(), None);
    r.steady().await;
    let lists = f.calls(FakeOp::ListAll);
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    put(&f, "A/v2.cbz");

    let mut r = rig_with(f.clone(), config(), Some(dir));
    r.steady().await;
    assert_eq!(r.next().await, WatchEvent::Rescan, "startup always rescans");
    assert_eq!(
        r.next().await,
        added("A/v2.cbz", false),
        "then the feed resumes"
    );
    assert_eq!(f.calls(FakeOp::ListAll), lists, "no full sync");
}

/// A driver whose ids are paths is told what the index holds, the root left out: all of it
/// after the start and after a full sync, not again on each poll. Removals held back are
/// not told. A driver with ids of its own is told nothing.
#[tokio::test(start_paused = true)]
async fn a_path_id_driver_is_told_what_the_index_holds() {
    let told = |f: &FakeBackend| {
        let mut pids = f.take_held();
        pids.sort();
        pids
    };
    let held = |series: std::ops::Range<usize>| {
        let mut pids = Vec::new();
        for i in series {
            pids.push(format!("mokuro-reader/S{i}"));
            pids.extend((0..4).map(|j| format!("mokuro-reader/S{i}/v{j}.cbz")));
        }
        pids
    };
    let poll = Duration::from_secs(60);

    let f = Arc::new(FakeBackend::webdav_plain());
    seed_series(&f, 6, 4);
    let mut r = rig_with(f.clone(), config(), None);
    r.ready().await;
    tokio::time::sleep(poll).await;
    assert_eq!(told(&f), held(0..6));
    tokio::time::sleep(5 * poll).await;
    assert!(told(&f).is_empty());

    f.lose_cursor();
    r.feed.poll_now();
    r.until(|e| *e == WatchEvent::Rescan).await;
    tokio::time::sleep(poll).await;
    assert_eq!(told(&f), held(0..6));

    for i in 3..6 {
        f.reader_delete(&format!("mokuro-reader/S{i}"));
    }
    r.feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    told(&f);
    let r = rig_with(f.clone(), config(), Some(dir));
    tokio::time::sleep(poll).await;
    assert!(matches!(r.feed.state(), EngineState::Suspect { .. }));
    assert_eq!(told(&f), held(0..3));

    let f = FakeBackend::drive_like();
    seed_series(&f, 2, 2);
    let mut r = rig(f);
    r.ready().await;
    tokio::time::sleep(poll).await;
    assert!(r.fake.take_held().is_empty());
}

#[tokio::test(start_paused = true)]
async fn missing_root_waits_unless_create_if_missing() {
    let r = rig(FakeBackend::drive_like());
    tokio::time::sleep(Duration::from_secs(900)).await;
    assert_eq!(r.feed.state(), EngineState::LocateRoots);
    assert!(r.fake.node_at("mokuro-reader").is_none());
    assert_eq!(r.fake.calls(FakeOp::CreateRoot), 0);

    let cfg = FeedConfig {
        create_if_missing: true,
        ..config()
    };
    let r = rig_with(Arc::new(FakeBackend::drive_like()), cfg, None);
    r.steady().await;
    assert!(r.fake.node_at("mokuro-reader").is_some());
}

// ---- D19 ------------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn a_quarter_vanishing_goes_suspect_until_confirmed() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 4, 10); // 44 nodes
    let mut r = rig(f);
    r.ready().await;
    let gone: Vec<String> = (0..11)
        .map(|j| format!("S{}/v{}.cbz", j % 4, j / 4))
        .collect();
    for g in &gone {
        r.fake.reader_delete(&format!("mokuro-reader/{g}"));
    }
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert_eq!(
        s,
        EngineState::Suspect {
            pending_removals: 11,
            root_changed: false
        }
    );
    assert!(r.drain().is_empty(), "nothing removed");
    assert!(gone.iter().all(|g| r.has(g)));

    // Other changes still apply while suspect.
    put(&r.fake, "S0/new.cbz");
    assert_eq!(r.next().await, added("S0/new.cbz", false));
    assert!(gone.iter().all(|g| r.has(g)));

    r.feed.confirm_suspect();
    r.steady().await;
    let evs = r.drain();
    assert_eq!(evs.len(), 11, "{evs:?}");
    for g in &gone {
        assert!(evs.contains(&removed(g, false)));
        assert!(!r.has(g));
    }
    let mut hooks = Vec::new();
    for _ in 0..11 {
        hooks.push(r.hook().await.1);
    }
    for g in &gone {
        assert!(hooks.contains(&H::Removed(abs(g), false)));
    }
    assert_eq!(*r.rec.together.lock(), [11], "told of all at once");
}

#[tokio::test(start_paused = true)]
async fn deleting_a_series_from_a_small_library_does_not_trip_d19() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 4, 10); // 44 nodes
    let cfg = FeedConfig {
        suspect_min_removals: FeedConfig::new(ROOT, "mokuro-reader").suspect_min_removals,
        ..config()
    };
    let mut r = rig_with(Arc::new(f), cfg, None);
    r.ready().await;
    // A whole series (folder + 10 volumes, a quarter of the library) is deleted.
    for v in 0..10 {
        r.fake.reader_delete(&format!("mokuro-reader/S1/v{v}.cbz"));
    }
    r.fake.reader_delete("mokuro-reader/S1");
    for _ in 0..11 {
        let ev = r.next().await;
        assert!(matches!(ev, WatchEvent::Removed { .. }), "{ev:?}");
    }
    assert!(!matches!(r.feed.state(), EngineState::Suspect { .. }));
    assert!(!r.has("S1/v0.cbz"));
}

#[tokio::test(start_paused = true)]
async fn full_sync_suspect_clears_when_two_listings_agree() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 4, 10);
    let mut r = rig(f);
    r.ready().await;
    r.fake.lose_cursor();
    let gone: Vec<String> = (0..12)
        .map(|j| format!("S{}/v{}.cbz", j % 4, j / 4))
        .collect();
    for g in &gone {
        r.fake.reader_delete(&format!("mokuro-reader/{g}"));
    }
    r.feed.poll_now();
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert_eq!(
        s,
        EngineState::Suspect {
            pending_removals: 12,
            root_changed: false
        }
    );
    assert!(gone.iter().all(|g| r.has(g)), "the sweep held");
    assert!(
        !r.drain()
            .iter()
            .any(|e| matches!(e, WatchEvent::Removed { .. }))
    );

    // The next re-list agrees with the one that tripped: the removals apply.
    let syncs = r.fake.calls(FakeOp::StartCursor);
    let t0 = Instant::now();
    r.steady().await;
    let took = Instant::now() - t0;
    assert!(
        took >= Duration::from_secs(600) && took < Duration::from_secs(1200),
        "{took:?}"
    );
    assert_eq!(r.fake.calls(FakeOp::StartCursor), syncs + 1, "one re-list");
    assert!(gone.iter().all(|g| !r.has(g)));
    let evs = r.drain();
    for g in &gone {
        assert!(evs.contains(&removed(g, false)), "{g}");
    }
}

#[tokio::test(start_paused = true)]
async fn steady_suspect_clears_after_two_agreeing_relists() {
    let f = FakeBackend::drive_like();
    seed_series(&f, 4, 10);
    let mut r = rig(f);
    r.ready().await;
    let gone: Vec<String> = (0..10)
        .map(|j| format!("S{}/v{}.cbz", j % 4, j / 4))
        .collect();
    for g in &gone {
        r.fake.reader_delete(&format!("mokuro-reader/{g}"));
    }
    r.feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    let syncs = r.fake.calls(FakeOp::StartCursor);
    let t0 = Instant::now();
    r.steady().await;
    let took = Instant::now() - t0;
    assert!(took >= Duration::from_secs(1200), "two re-lists: {took:?}");
    assert_eq!(r.fake.calls(FakeOp::StartCursor), syncs + 2);
    assert!(gone.iter().all(|g| !r.has(g)));
    let evs = r.drain();
    assert_eq!(
        evs.iter()
            .filter(|e| matches!(e, WatchEvent::Removed { .. }))
            .count(),
        10
    );
}

/// A sweep leaves files alone that Bunko wrote a while ago only. That such ones are missing
/// from the listings is no agreement that nothing is: their removal stays held back for as
/// long, and is applied then.
#[tokio::test(start_paused = true)]
async fn a_held_back_removal_of_files_a_sweep_keeps_waits_until_it_does_not() {
    let f = FakeBackend::webdav_cas();
    seed_series(&f, 4, 10);
    let mut r = rig(f);
    r.ready().await;
    let gone: Vec<String> = (0..10)
        .map(|j| format!("S{}/v{}.cbz", j % 4, j / 4))
        .collect();
    for g in &gone {
        let path = format!("mokuro-reader/{g}");
        let pid = r.fake.node_at(&path).unwrap().pid;
        r.echoes.kept.lock().insert(pid);
        r.fake.reader_delete(&path);
    }
    let mut rx = r.feed.subscribe();
    r.feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    let lists = r.fake.calls(FakeOp::ListAll);
    let let_go = rx.wait_for(|s| *s == EngineState::Steady);
    let let_go = tokio::time::timeout(Duration::from_secs(3000), let_go).await;
    assert!(let_go.is_err(), "nothing is let go meanwhile");
    assert!(r.fake.calls(FakeOp::ListAll) >= lists + 4);
    assert!(gone.iter().all(|g| r.has(g)));

    r.echoes.kept.lock().clear();
    r.steady().await;
    assert!(!gone.iter().any(|g| r.has(g)));
    let evs = r.drain();
    let removals = |e: &&WatchEvent| matches!(e, WatchEvent::Removed { .. });
    assert_eq!(evs.iter().filter(removals).count(), 10);
}

#[tokio::test(start_paused = true)]
async fn removed_folder_leftovers_do_not_trip_d19() {
    // Drive reports only the trashed folder; its children stay as unplaced rows
    // (for an untrash) until a full sync sweeps them, silently.
    let f = FakeBackend::drive_like();
    seed_series(&f, 8, 5); // 48 nodes
    let mut r = rig(f);
    r.ready().await;
    for s in ["S0", "S1", "S2"] {
        r.fake.reader_delete(&format!("mokuro-reader/{s}"));
        r.until(|e| *e == removed(s, true)).await;
        tokio::time::sleep(Duration::from_secs(700)).await; // past the D19 window
    }
    assert_eq!(r.feed.state(), EngineState::Steady);
    let syncs = r.fake.calls(FakeOp::StartCursor);
    let states = Arc::new(Mutex::new(Vec::new()));
    let mut rx = r.feed.subscribe();
    let st = states.clone();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            st.lock().push(rx.borrow().clone());
        }
    });
    r.fake.lose_cursor();
    r.feed.poll_now();
    let evs = r.until(|e| *e == WatchEvent::Rescan).await;
    assert_eq!(evs, vec![WatchEvent::Rescan]);
    tokio::time::sleep(Duration::from_secs(1500)).await;
    assert_eq!(r.fake.calls(FakeOp::StartCursor), syncs + 1, "no re-lists");
    assert!(
        !states
            .lock()
            .iter()
            .any(|s| matches!(s, EngineState::Suspect { .. })),
        "{:?}",
        states.lock()
    );
    assert_eq!(r.index.lock().node_count(), 5 * 6);
}

#[tokio::test(start_paused = true)]
async fn duplicated_and_reordered_deliveries_are_idempotent() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz", "B/v2.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.duplicate_deliveries(true);
    r.fake.reorder_changes(true);
    put(&r.fake, "C/v3.cbz");
    r.fake.reader_rename("mokuro-reader/A", "mokuro-reader/A2");
    r.fake.reader_delete("mokuro-reader/B/v2.cbz");
    r.feed.poll_now();
    let mut evs = vec![r.next().await];
    tokio::time::sleep(Duration::from_secs(1)).await;
    evs.extend(r.drain());
    evs.sort_by_key(|e| format!("{e:?}"));
    let mut want = vec![
        added("C", true),
        added("C/v3.cbz", false),
        removed("A", true),
        added("A2", true),
        removed("B/v2.cbz", false),
    ];
    want.sort_by_key(|e| format!("{e:?}"));
    assert_eq!(evs, want);
    assert!(r.has("A2/v1.cbz") && r.has("C/v3.cbz") && !r.has("B/v2.cbz"));
    assert_eq!(r.hook().await.1, H::Moved(abs("A"), abs("A2"), true));
    assert_eq!(r.hook().await.1, H::Removed(abs("B/v2.cbz"), false));
    tokio::time::sleep(Duration::from_secs(1200)).await;
    assert!(r.hooks_now().is_empty());
}

#[tokio::test(start_paused = true)]
async fn root_renamed_goes_suspect() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_rename("mokuro-reader", "old-library");
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert_eq!(
        s,
        EngineState::Suspect {
            pending_removals: 0,
            root_changed: true
        }
    );
    assert!(r.has("A/v1.cbz"), "nothing applied");
    assert!(r.drain().is_empty());

    // Confirmed: re-locate by name; there is none, so the library is empty.
    r.feed.confirm_suspect();
    r.feed
        .wait_for(|s| *s == EngineState::LocateRoots, LONG)
        .await
        .unwrap();
    assert!(!r.has("A"));
}

/// The files a sweep leaves alone are missing all the same, and count for D19.
#[tokio::test(start_paused = true)]
async fn new_files_count_when_a_listing_misses_too_much() {
    let shipped = || FeedConfig {
        suspect_min_removals: FeedConfig::new(ROOT, "mokuro-reader").suspect_min_removals,
        ..config()
    };
    for (name, make) in [
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("webdav_plain", FakeBackend::webdav_plain),
        ("folder_like", FakeBackend::folder_like),
    ] {
        let f = Arc::new(make());
        for i in 0..300 {
            f.reader_put(&format!("mokuro-reader/S{}/v{}.cbz", i / 5, i % 5), b"zip");
        }
        let mut r = rig_with(f.clone(), shipped(), None);
        r.ready().await;
        // 240 of 300 go, half of them written a while ago only.
        for i in 0..240 {
            let path = format!("mokuro-reader/S{}/v{}.cbz", i / 5, i % 5);
            if i % 2 == 0 {
                let pid = f.node_at(&path).unwrap().pid;
                r.echoes.kept.lock().insert(pid);
            }
            f.reader_delete(&path);
        }
        f.lose_cursor();
        r.feed.poll_now();
        let held = r
            .feed
            .wait_for(
                |s| matches!(s, EngineState::Suspect { .. }),
                Duration::from_secs(300),
            )
            .await;
        assert!(held.is_ok(), "{name}: {held:?}");
        for i in 0..300 {
            let p = format!("S{}/v{}.cbz", i / 5, i % 5);
            assert!(r.has(&p), "{name}: {p}");
        }
        let evs = r.drain();
        assert!(
            !evs.iter().any(|e| matches!(e, WatchEvent::Removed { .. })),
            "{name}: {evs:?}"
        );
    }
}

// ---- errors ---------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn webdav_root_rename_holds_every_removal() {
    // Path ids: the rename also removes every descendant pid; none of it may apply.
    let f = FakeBackend::webdav_plain();
    seed(&f, &["A/v1.cbz", "A/v2.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_rename("mokuro-reader", "old-library");
    let s = r
        .feed
        .wait_for(
            |s| {
                matches!(
                    s,
                    EngineState::Suspect {
                        root_changed: true,
                        ..
                    }
                )
            },
            LONG,
        )
        .await
        .unwrap();
    assert!(matches!(s, EngineState::Suspect { .. }));
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(r.drain().is_empty());
    assert!(r.hooks_now().is_empty());
    assert!(r.has("A/v2.cbz"));
}

#[tokio::test(start_paused = true)]
async fn throttle_honours_retry_after() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    let polls = r.fake.calls(FakeOp::Changes);
    let t0 = Instant::now();
    r.fake.throttle_for(Duration::from_secs(90));
    put(&r.fake, "A/v2.cbz");
    assert_eq!(r.next().await, added("A/v2.cbz", false));
    let took = Instant::now() - t0;
    assert!(took >= Duration::from_secs(90), "{took:?}");
    assert!(took <= Duration::from_secs(91), "{took:?}");
    assert_eq!(
        r.fake.calls(FakeOp::Changes) - polls,
        2,
        "one throttled poll, then one after Retry-After"
    );
    assert_eq!(r.feed.state(), EngineState::Steady);
}

#[tokio::test(start_paused = true)]
async fn auth_revoked_needs_reauth_until_resumed() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    r.fake.fail_next(FakeOp::Changes, BErr::AuthRevoked);
    r.feed
        .wait_for(|s| *s == EngineState::NeedsReauth, LONG)
        .await
        .unwrap();
    put(&r.fake, "A/v2.cbz");
    let calls: usize = all_calls(&r.fake);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(
        all_calls(&r.fake),
        calls,
        "no provider calls while unauthorized"
    );
    assert!(r.drain().is_empty());

    r.feed.resume();
    assert_eq!(r.next().await, added("A/v2.cbz", false));
    assert_eq!(r.feed.state(), EngineState::Steady);
}

fn all_calls(f: &FakeBackend) -> usize {
    [
        FakeOp::LocateRoots,
        FakeOp::StartCursor,
        FakeOp::ListAll,
        FakeOp::ListDir,
        FakeOp::Changes,
        FakeOp::WaitChange,
        FakeOp::Stat,
    ]
    .iter()
    .map(|op| f.calls(*op))
    .sum()
}

#[tokio::test(start_paused = true)]
async fn transient_failures_go_offline_then_recover() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig(f);
    r.ready().await;
    for _ in 0..4 {
        r.fake
            .fail_next(FakeOp::Changes, BErr::Transient("503".into()));
    }
    r.feed
        .wait_for(|s| *s == EngineState::Offline, LONG)
        .await
        .unwrap();
    put(&r.fake, "A/v2.cbz");
    assert_eq!(r.next().await, added("A/v2.cbz", false));
    assert_eq!(r.feed.state(), EngineState::Steady);
}

// ---- scale ----------------------------------------------------------------------

#[tokio::test(start_paused = true)]
async fn full_sync_10k_nodes_streams() {
    let f = Arc::new(FakeBackend::drive_like());
    seed_series(&f, 100, 100);
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(Mutex::new(
        Index::open(&dir.path().join("index.sqlite")).unwrap(),
    ));
    let seen_events = Arc::new(AtomicUsize::new(0));
    // What the engine has committed and emitted while the provider is still listing.
    let probes: Arc<Mutex<Vec<(usize, u64, usize)>>> = Arc::default();
    {
        let (index, ev, probes) = (index.clone(), seen_events.clone(), probes.clone());
        f.set_list_hook(Some(Arc::new(move |k| {
            if k % 1000 == 0 {
                let n = index.lock().node_count();
                probes.lock().push((k, n, ev.load(Ordering::Relaxed)));
            }
        })));
    }
    let feed = Feed::new(f.clone(), index.clone(), config());
    let ev = seen_events.clone();
    feed.add_sink(Arc::new(move |e| {
        if matches!(e, WatchEvent::Added { .. }) {
            ev.fetch_add(1, Ordering::Relaxed);
        }
    }));
    let feed = feed.spawn(&tokio::runtime::Handle::current());
    feed.wait_steady(LONG).await.unwrap();
    assert_eq!(index.lock().node_count(), 100 * 100 + 100);
    assert_eq!(seen_events.load(Ordering::Relaxed), 100 * 100 + 100);
    let probes = probes.lock().clone();
    assert_eq!(probes.len(), 10, "{probes:?}");
    for (k, nodes, events) in probes {
        // Committed in chunks as the listing streams in, never gathered first.
        assert!(nodes as usize + 512 >= k, "at {k}: {nodes} nodes indexed");
        assert!(nodes as usize <= k, "at {k}: {nodes} nodes indexed");
        assert!(events + 512 >= k, "at {k}: {events} events");
    }
}

// ---- duplicate merges are not catastrophes (D19) ------------------------------------

/// Two top-level roots: `A` (canonical) holds `S/V1.cbz`, `catalog.json` and
/// `volume-data.json`; `B` holds `T/V2.cbz`, `S/V3.cbz`, an older `catalog.json` and
/// its own `volume-data.json`.
struct Twins {
    a: String,
    b: String,
    t: String,
    s_a: String,
    s_b: String,
    v3: String,
    cat_b: String,
    vd_b: String,
}

fn twins(f: &FakeBackend) -> Twins {
    let top = f.account_root();
    let a = f.reader_mkdir_in(&top, "mokuro-reader").pid;
    let s_a = f.reader_mkdir_in(&a, "S").pid;
    f.reader_put_in(&s_a, "V1.cbz", b"v1");
    let cat_a = f.reader_put_in(&a, "catalog.json", b"{}");
    f.reader_put_in(&a, "volume-data.json", b"{\"a\":1}");
    let b = f.reader_mkdir_in(&top, "mokuro-reader").pid;
    let t = f.reader_mkdir_in(&b, "T").pid;
    f.reader_put_in(&t, "V2.cbz", b"v2");
    let s_b = f.reader_mkdir_in(&b, "S").pid;
    let v3 = f.reader_put_in(&s_b, "V3.cbz", b"v3").pid;
    let cat_b = f.reader_put_in(&b, "catalog.json", b"{}");
    f.set_times(&cat_b.pid, cat_b.created_ms, cat_a.base_mtime_ms - 1000);
    let vd_b = f.reader_put_in(&b, "volume-data.json", b"{\"b\":1}").pid;
    Twins {
        a,
        b,
        t,
        s_a,
        s_b,
        v3,
        cat_b: cat_b.pid,
        vd_b,
    }
}

const SURVIVORS: [&str; 7] = [
    "T",
    "T/V2.cbz",
    "S",
    "S/V1.cbz",
    "S/V3.cbz",
    "catalog.json",
    "volume-data.json",
];

impl Rig {
    /// Let the feed take one more page (or several) and apply it.
    async fn settle(&self) {
        self.feed.poll_now();
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    /// Every state the engine publishes from now on.
    fn record_states(&self) -> Arc<Mutex<Vec<EngineState>>> {
        let states = Arc::new(Mutex::new(Vec::new()));
        let mut rx = self.feed.subscribe();
        let st = states.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                st.lock().push(rx.borrow().clone());
            }
        });
        states
    }
}

fn never_suspect(states: &Mutex<Vec<EngineState>>) {
    let s = states.lock();
    assert!(
        !s.iter().any(|s| matches!(s, EngineState::Suspect { .. })),
        "{s:?}"
    );
}

fn removed_any(evs: &[WatchEvent], paths: &[&str]) -> Vec<WatchEvent> {
    evs.iter()
        .filter(|e| {
            paths
                .iter()
                .any(|p| **e == removed(p, false) || **e == removed(p, true))
        })
        .cloned()
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_reader_merge_of_duplicate_roots_never_holds() {
    for make in [FakeBackend::drive_like, FakeBackend::mega_like] {
        for paged in [false, true] {
            let f = make();
            let w = twins(&f);
            let mut r = rig(f);
            r.ready().await;
            assert_eq!(r.index.lock().roots(), [w.a.clone(), w.b.clone()]);
            let states = r.record_states();
            // As the reader merges: every child of B moves into A (a folder or a
            // keep-both file beside its same-named twin), B's S is emptied into A's,
            // the older copy of a file is trashed, then B goes (MEGA: deleted).
            r.fake.reader_move(&w.t, &w.a);
            r.fake.reader_move(&w.s_b, &w.a);
            r.fake.reader_move(&w.vd_b, &w.a);
            if paged {
                r.settle().await;
            }
            r.fake.reader_move(&w.v3, &w.s_a);
            r.fake.reader_trash_pid(&w.cat_b);
            if paged {
                r.settle().await;
            }
            r.fake.reader_trash_pid(&w.s_b);
            r.fake.reader_trash_pid(&w.b);
            r.settle().await;
            let label = format!("{} paged={paged}", r.fake.account().await.unwrap().label);
            assert_eq!(r.feed.state(), EngineState::Steady, "{label}");
            never_suspect(&states);
            assert_eq!(
                r.index.lock().roots(),
                std::slice::from_ref(&w.a),
                "{label}"
            );
            for p in SURVIVORS {
                assert!(r.has(p), "{label}: {p}");
            }
            let evs = r.drain();
            assert_eq!(removed_any(&evs, &SURVIVORS), [], "{label}: {evs:?}");
            tokio::time::sleep(Duration::from_secs(1200)).await;
            assert_eq!(r.hooks_now(), [], "{label}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_root_removed_with_a_unique_child_still_holds() {
    for make in [FakeBackend::drive_like, FakeBackend::mega_like] {
        let f = make();
        let w = twins(&f);
        let mut r = rig(f);
        r.ready().await;
        // T only exists in B.
        r.fake.reader_trash_pid(&w.b);
        let s = r
            .feed
            .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
            .await
            .unwrap();
        assert!(
            matches!(
                s,
                EngineState::Suspect {
                    root_changed: true,
                    ..
                }
            ),
            "{s:?}"
        );
        assert!(r.has("T/V2.cbz"), "nothing applied");
        assert!(r.drain().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn the_last_root_removed_still_holds() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let root = f.node_at("mokuro-reader").unwrap().pid;
    let mut r = rig(f);
    r.ready().await;
    r.fake.reader_trash_pid(&root);
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert_eq!(
        s,
        EngineState::Suspect {
            pending_removals: 0,
            root_changed: true
        }
    );
    assert!(r.has("A/v1.cbz"));
}

#[tokio::test(start_paused = true)]
async fn a_merge_while_stopped_drops_the_vacated_root_at_restart() {
    for make in [FakeBackend::drive_like, FakeBackend::mega_like] {
        let f = Arc::new(make());
        let w = twins(&f);
        let r = rig_with(f.clone(), config(), None);
        r.steady().await;
        let Rig { dir, feed, .. } = r;
        feed.shutdown().await;
        assert_eq!(f.run_reader_dedup(), 2);

        let mut r = rig_with(f.clone(), config(), Some(dir));
        let states = r.record_states();
        r.steady().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        never_suspect(&states);
        assert_eq!(r.index.lock().roots(), std::slice::from_ref(&w.a));
        for p in SURVIVORS {
            assert!(r.has(p), "{p}");
        }
        // The moved pids are indexed under A.
        assert_eq!(r.index.lock().node(&w.t).unwrap().parent, Some(w.a.clone()));
        assert_eq!(
            r.index.lock().node(&w.v3).unwrap().parent,
            Some(w.s_a.clone())
        );
        let evs = r.drain();
        assert_eq!(removed_any(&evs, &SURVIVORS), [], "{evs:?}");
        tokio::time::sleep(Duration::from_secs(1200)).await;
        assert_eq!(r.hooks_now(), []);
    }
}

#[tokio::test(start_paused = true)]
async fn a_merge_while_stopped_into_a_new_older_root_is_no_root_change() {
    // Another device's own root, older than ours, appeared while Bunko was down, and
    // a reader merged ours into it: every root Bunko knew is gone, its files all in the
    // new one (S9, C2-R5).
    for make in [FakeBackend::drive_like, FakeBackend::mega_like] {
        let f = Arc::new(make());
        seed(
            &f,
            &["S/v1.cbz", "S/v1.mokuro", "T/v2.cbz", "volume-data.json"],
        );
        let made = f.node_at("mokuro-reader").unwrap().created_ms;
        let r = rig_with(f.clone(), config(), None);
        r.steady().await;
        let Rig { dir, feed, .. } = r;
        feed.shutdown().await;
        let theirs = f.reader_mkdir_in(&f.account_root(), "mokuro-reader").pid;
        f.set_times(&theirs, made - 1000, made - 1000);
        f.reader_put_in(&theirs, "volume-data.json", b"{}");
        assert_eq!(f.run_reader_dedup(), 1);
        assert_eq!(
            f.node_at("mokuro-reader").unwrap().pid,
            theirs,
            "ours merged away"
        );
        assert!(f.node_at("mokuro-reader/S/v1.cbz").is_some());

        let mut r = rig_with(f.clone(), config(), Some(dir));
        let states = r.record_states();
        r.steady().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        never_suspect(&states);
        assert_eq!(r.index.lock().roots(), std::slice::from_ref(&theirs));
        for p in [
            "S",
            "S/v1.cbz",
            "S/v1.mokuro",
            "T",
            "T/v2.cbz",
            "volume-data.json",
        ] {
            assert!(r.has(p), "{p}");
        }
        let evs = r.drain();
        assert_eq!(
            removed_any(&evs, &["S/v1.cbz", "S/v1.mokuro", "T/v2.cbz"]),
            [],
            "{evs:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_root_trashed_while_stopped_with_a_unique_child_holds_at_restart() {
    let f = Arc::new(FakeBackend::drive_like());
    let w = twins(&f);
    let r = rig_with(f.clone(), config(), None);
    r.steady().await;
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    // T is neither in A by pid nor by name.
    f.reader_trash_pid(&w.b);
    let r = rig_with(f.clone(), config(), Some(dir));
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert!(
        matches!(
            s,
            EngineState::Suspect {
                root_changed: true,
                ..
            }
        ),
        "{s:?}"
    );
    assert!(r.has("T/V2.cbz"));
}

#[tokio::test(start_paused = true)]
async fn merging_two_full_library_copies_never_trips_d19() {
    let f = FakeBackend::drive_like();
    let top = f.account_root();
    let mut copies = Vec::new();
    for _ in 0..2 {
        let root = f.reader_mkdir_in(&top, "mokuro-reader").pid;
        for i in 0..50 {
            let s = f.reader_mkdir_in(&root, &format!("S{i}")).pid;
            for j in 0..10 {
                f.reader_put_in(&s, &format!("v{j}.cbz"), b"zip");
            }
        }
        copies.push(root);
    }
    let cfg = FeedConfig {
        suspect_min_removals: FeedConfig::new(ROOT, "mokuro-reader").suspect_min_removals,
        ..config()
    };
    let mut r = rig_with(Arc::new(f), cfg, None);
    r.ready().await;
    let states = r.record_states();
    // 500 superseded copies trashed, 50 emptied folders and a root removed.
    assert_eq!(r.fake.run_reader_dedup(), 51);
    for _ in 0..4 {
        r.settle().await;
    }
    assert_eq!(r.feed.state(), EngineState::Steady);
    never_suspect(&states);
    assert_eq!(r.index.lock().roots(), [copies[0].clone()]);
    assert_eq!(r.index.lock().node_count(), 550);
    let evs = r.drain();
    assert!(
        !evs.iter().any(|e| matches!(e, WatchEvent::Removed { .. })),
        "{evs:?}"
    );

    // Control: 300 unique volumes trashed is still a catastrophe.
    for k in 0..300 {
        let n = r
            .fake
            .node_at(&format!("mokuro-reader/S{}/v{}.cbz", k / 10, k % 10))
            .unwrap();
        r.fake.reader_trash_pid(&n.pid);
    }
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert_eq!(
        s,
        EngineState::Suspect {
            pending_removals: 300,
            root_changed: false
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_hard_deleted_root_member_and_its_marker_do_not_hold() {
    use bunko_remote::status::{Lease, LeaseConfig, LeaseState, MARKER_NAME, MemoryLeaseStore};
    // Mokuro Reader 1.10 on Drive deletes for good: B, its copies and the marker in it.
    let f = FakeBackend::drive_like();
    let top = f.account_root();
    let a = f.reader_mkdir_in(&top, "mokuro-reader").pid;
    let s_a = f.reader_mkdir_in(&a, "S").pid;
    f.reader_put_in(&s_a, "V1.cbz", b"v1");
    let b = f.reader_mkdir_in(&top, "mokuro-reader").pid;
    let s_b = f.reader_mkdir_in(&b, "S").pid;
    f.reader_put_in(&s_b, "V1.cbz", b"v1");
    let t = f.reader_mkdir_in(&b, "T").pid;
    f.reader_put_in(&t, "V2.cbz", b"v2");
    f.reader_put_in(&b, MARKER_NAME, b"{}");
    let mut r = rig(f);
    r.ready().await;
    let states = r.record_states();
    r.fake.reader_move(&t, &a);
    r.fake.reader_delete_pid(&b);
    r.settle().await;
    assert_eq!(r.feed.state(), EngineState::Steady);
    never_suspect(&states);
    assert_eq!(r.index.lock().roots(), std::slice::from_ref(&a));
    assert!(r.has("S/V1.cbz") && r.has("T/V2.cbz"));
    assert!(!r.has(MARKER_NAME));
    let evs = r.drain();
    assert_eq!(
        removed_any(&evs, &["S", "S/V1.cbz", "T", "T/V2.cbz"]),
        [],
        "{evs:?}"
    );

    // Bunko's lease writes its marker into roots()[0], as the store starts it.
    let root = r.index.lock().roots()[0].clone();
    let lc = LeaseConfig::new("inst", "boot", "host", "0.8.0");
    let lease_dir = r.dir.path().join("lease");
    let mut lease = Lease::new(
        r.fake.clone(),
        root,
        lc,
        Arc::new(MemoryLeaseStore::new()),
        lease_dir,
    );
    assert_eq!(lease.claim().await.unwrap(), LeaseState::Holder);
    r.settle().await;
    let marker = r.index.lock().lookup(&rel(MARKER_NAME)).unwrap();
    let node = r.index.lock().winner_node(marker.eid).unwrap();
    assert_eq!(node.parent, Some(a));
}

#[tokio::test(start_paused = true)]
async fn a_same_named_folder_does_not_hide_what_only_the_vanished_root_held() {
    let f = Arc::new(FakeBackend::drive_like());
    let w = twins(&f);
    // B's S holds V9 that A's S does not have; T moves over, then B is trashed whole.
    f.reader_put_in(&w.s_b, "V9.cbz", b"v9");
    let r = rig_with(f.clone(), config(), None);
    r.steady().await;
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    f.reader_move(&w.t, &w.a);
    f.reader_move(&w.vd_b, &w.a);
    f.reader_trash_pid(&w.cat_b);
    f.reader_trash_pid(&w.b);
    let r = rig_with(f.clone(), config(), Some(dir));
    let s = r
        .feed
        .wait_for(|s| matches!(s, EngineState::Suspect { .. }), LONG)
        .await
        .unwrap();
    assert!(
        matches!(
            s,
            EngineState::Suspect {
                root_changed: true,
                ..
            }
        ),
        "{s:?}"
    );
    assert!(r.has("S/V9.cbz"));

    // Without V9, B's S holds only what A's has: dropped.
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    let f = Arc::new(FakeBackend::drive_like());
    let w = twins(&f);
    f.reader_put_in(&w.s_a, "V3.cbz", b"v3");
    let r = rig_with(f.clone(), config(), None);
    r.steady().await;
    let Rig { dir: d2, feed, .. } = r;
    feed.shutdown().await;
    drop(dir);
    f.reader_move(&w.t, &w.a);
    f.reader_move(&w.vd_b, &w.a);
    f.reader_trash_pid(&w.cat_b);
    f.reader_trash_pid(&w.b);
    let r = rig_with(f.clone(), config(), Some(d2));
    let states = r.record_states();
    r.steady().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    never_suspect(&states);
    assert_eq!(r.index.lock().roots(), std::slice::from_ref(&w.a));
    assert!(r.has("S/V3.cbz") && r.has("T/V2.cbz"));
}

#[tokio::test(start_paused = true)]
async fn an_index_in_the_old_root_order_takes_the_canonical_one() {
    let f = Arc::new(FakeBackend::drive_like());
    let backup = f.reader_mkdir("Backup");
    let nested = f.reader_mkdir_in(&backup.pid, "mokuro-reader");
    let top = f.reader_mkdir_in(&f.account_root(), "mokuro-reader");
    f.reader_put_in(&top.pid, "a.cbz", b"a");
    let r = rig_with(f.clone(), config(), None);
    r.steady().await;
    assert_eq!(
        r.index.lock().roots(),
        [top.pid.clone(), nested.pid.clone()]
    );
    let Rig { dir, feed, .. } = r;
    feed.shutdown().await;
    // What an index from before the canonical order holds: oldest first.
    {
        let idx = Index::open(&dir.path().join("index.sqlite")).unwrap();
        idx.set_roots(&[nested.clone(), top.clone()]).unwrap();
        assert_eq!(idx.roots()[0], nested.pid);
    }
    let r = rig_with(f.clone(), config(), Some(dir));
    r.steady().await;
    assert_eq!(
        r.index.lock().roots(),
        [top.pid.clone(), nested.pid.clone()]
    );
    let root = r.index.lock().entry(bunko_remote::index::ROOT_EID).unwrap();
    assert_eq!(root.winner_pid, Some(top.pid));
    assert!(r.has("a.cbz"));
}

// ---- the poll cadence (§5.3) ------------------------------------------------------

/// The shipped cadence shape: 30 s active, 5 min idle, active for 5 min after the
/// last signal.
fn cadence_config() -> FeedConfig {
    FeedConfig {
        poll_active: Duration::from_secs(30),
        poll_idle: Duration::from_secs(300),
        ..config()
    }
}

/// How long the feed takes to show `path` once a reader put it in the cloud.
async fn pickup(r: &mut Rig, path: &str) -> Duration {
    let t = Instant::now();
    put(&r.fake, path);
    assert_eq!(r.next().await, added(path, false));
    Instant::now() - t
}

/// Regression: nothing ever turned the feed active, so a volume a reader uploaded
/// straight to the cloud waited for the idle poll (5 min) even while that reader kept
/// writing. A foreign change is reader activity: the next one shows within the active
/// interval, and five minutes after the last one the feed is idle again.
#[tokio::test(start_paused = true)]
async fn a_readers_direct_writes_keep_the_feed_polling_at_the_active_interval() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    // Idle: the first upload waits for the idle poll.
    let first = pickup(&mut r, "A/v2.cbz").await;
    assert!(first > Duration::from_secs(30), "idle at first: {first:?}");
    // That was a reader writing: the next one shows within the active interval.
    let second = pickup(&mut r, "A/v3.cbz").await;
    assert!(
        second <= Duration::from_secs(31),
        "a reader's write keeps the feed active: {second:?}"
    );
    let c = r.feed.cadence();
    assert_eq!(c.every, Duration::from_secs(30));
    assert_eq!(c.because, vec![bunko_store::Activity::Reader]);
    // Five minutes after the last one it is idle again.
    tokio::time::sleep(Duration::from_secs(310)).await;
    let c = r.feed.cadence();
    assert!(!c.active && c.because.is_empty(), "{c:?}");
    assert_eq!(c.every, Duration::from_secs(300));
    let later = pickup(&mut r, "A/v4.cbz").await;
    assert!(
        later > Duration::from_secs(60),
        "back to the idle interval: {later:?}"
    );
}

/// Bunko's own writes (their echoes) are not reader activity.
#[tokio::test(start_paused = true)]
async fn an_echo_of_bunkos_own_write_does_not_turn_the_feed_active() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    r.echoes.names.lock().insert("v1.mokuro".into());
    put(&r.fake, "A/v1.mokuro");
    r.feed.poll_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(r.has("A/v1.mokuro"));
    let c = r.feed.cadence();
    assert!(!c.active, "{c:?}");
    assert_eq!(c.every, Duration::from_secs(300));
}

/// A bridge request turns the feed active and polls at once; it stays active for five
/// minutes after the last request, then goes back to the idle interval.
#[tokio::test(start_paused = true)]
async fn a_bridge_request_polls_at_once_and_holds_the_active_interval_for_five_minutes() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    // Well inside the idle wait.
    tokio::time::sleep(Duration::from_secs(20)).await;
    put(&r.fake, "A/v2.cbz");
    let t = Instant::now();
    r.feed.note_activity(bunko_store::Activity::Bridge);
    assert_eq!(r.next().await, added("A/v2.cbz", false));
    assert!(
        Instant::now() - t < Duration::from_secs(2),
        "the first signal polls at once: {:?}",
        Instant::now() - t
    );
    // Only the bridge from now on (the upload above was reader activity too): let
    // that lapse while requests keep coming.
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(30)).await;
        r.feed.note_activity(bunko_store::Activity::Bridge);
    }
    let c = r.feed.cadence();
    assert_eq!(c.because, vec![bunko_store::Activity::Bridge]);
    assert_eq!(c.every, Duration::from_secs(30));
    // Polls every 30 s while active …
    let before = r.fake.calls(FakeOp::Changes);
    tokio::time::sleep(Duration::from_secs(120)).await;
    let polls = r.fake.calls(FakeOp::Changes) - before;
    assert!(
        (3..=5).contains(&polls),
        "about four polls in 2 min: {polls}"
    );
    // … (the last request was 2 min ago: 3 min to go) and every 5 min after.
    tokio::time::sleep(Duration::from_secs(185)).await;
    let c = r.feed.cadence();
    assert!(!c.active, "{c:?}");
    let before = r.fake.calls(FakeOp::Changes);
    tokio::time::sleep(Duration::from_secs(600)).await;
    let polls = r.fake.calls(FakeOp::Changes) - before;
    assert!(
        (1..=3).contains(&polls),
        "idle: about two polls in 10 min: {polls}"
    );
    // A signal while active does not poll again at once.
    r.feed.note_activity(bunko_store::Activity::Ocr);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = r.fake.calls(FakeOp::Changes);
    r.feed.note_activity(bunko_store::Activity::Ocr);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(r.fake.calls(FakeOp::Changes), before);
}

/// Whoever misses a file has the feed look at once. Many who ask do not keep it looking all
/// the time, and what came before the last of them asked is still found, here within seconds.
#[tokio::test(start_paused = true)]
async fn a_missed_file_is_looked_for_at_once_but_not_all_the_time() {
    for mk in [
        FakeBackend::webdav_plain,
        FakeBackend::folder_like,
        FakeBackend::mega_like,
    ] {
        let f = mk();
        seed(&f, &["A/v1.cbz"]);
        // No poll comes by itself.
        let hour = Duration::from_secs(3600);
        let cfg = FeedConfig {
            poll_active: hour,
            poll_idle: hour,
            ..config()
        };
        let mut r = rig_with(Arc::new(f), cfg, None);
        r.ready().await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        let calls = r.fake.calls(FakeOp::Changes);
        for _ in 0..200 {
            r.feed.look_again();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let looks = r.fake.calls(FakeOp::Changes) - calls;
        assert!((4..=5).contains(&looks), "{looks} in 20 s");

        // The one that is due by now, and one more for what comes right after it.
        for new in ["A/v2.cbz", "A/v3.cbz"] {
            put(&r.fake, new);
            let t = Instant::now();
            r.feed.look_again();
            assert_eq!(r.next().await, added(new, false));
            let took = Instant::now() - t;
            assert!(took < Duration::from_secs(6), "{new}: {took:?}");
        }
        // Nobody asks any more.
        tokio::time::sleep(Duration::from_secs(10)).await;
        let calls = r.fake.calls(FakeOp::Changes);
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(r.fake.calls(FakeOp::Changes), calls);
    }
}

/// A look that takes long (a WebDAV server lists every folder): however many ask, the feed
/// rests as long as it looked, whatever it looked for. The last one who asks is still
/// answered, and the first after a quiet time at once.
#[tokio::test(start_paused = true)]
async fn after_a_long_look_the_feed_rests_as_long() {
    let took = Duration::from_secs(8);
    let second = Duration::from_secs(1);
    let hour = Duration::from_secs(3600);
    for mk in [FakeBackend::webdav_plain, FakeBackend::folder_like] {
        let f = mk();
        seed(&f, &["A/v1.cbz"]);
        let cfg = FeedConfig {
            poll_active: hour,
            poll_idle: hour,
            ..config()
        };
        let mut r = rig_with(Arc::new(f), cfg, None);
        r.ready().await;
        r.fake.set_latency(took);
        tokio::time::sleep(second * 60).await;
        let looks = || r.fake.calls(FakeOp::Changes);

        let before = looks();
        for _ in 0..600 {
            r.feed.look_again();
            tokio::time::sleep(second).await;
        }
        let n = looks() - before;
        assert!((36..=39).contains(&n), "{n} looks of 8 s in 600 s");
        put(&r.fake, "A/v2.cbz");
        let t = Instant::now();
        r.feed.look_again();
        assert_eq!(r.next().await, added("A/v2.cbz", false));
        assert!(t.elapsed() <= took * 3 + second, "{:?}", t.elapsed());

        // After a quiet time.
        tokio::time::sleep(second * 60).await;
        put(&r.fake, "A/v3.cbz");
        let t = Instant::now();
        r.feed.look_again();
        assert_eq!(r.next().await, added("A/v3.cbz", false));
        assert!(t.elapsed() <= took + second, "{:?}", t.elapsed());

        // One that nobody asked for here counts too, and so does one that is running.
        tokio::time::sleep(second * 60).await;
        let looks = || r.fake.calls(FakeOp::Changes);
        let before = looks();
        r.feed.poll_now();
        tokio::time::sleep(second).await;
        r.feed.look_again();
        tokio::time::sleep(second * 14).await;
        assert_eq!(looks() - before, 1);
        tokio::time::sleep(second * 2).await;
        assert_eq!(looks() - before, 2);
    }
}

/// OCR work keeps the feed active for as long as it is noted, and five minutes past
/// the last note.
#[tokio::test(start_paused = true)]
async fn ocr_work_keeps_the_feed_active() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    // The scheduler notes a claim in flight every second for 20 minutes: the feed
    // polls every 30 s all that time (idle, it would have polled four times).
    let before = r.fake.calls(FakeOp::Changes);
    for _ in 0..1200 {
        r.feed.note_activity(bunko_store::Activity::Ocr);
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let polls = r.fake.calls(FakeOp::Changes) - before;
    assert!(
        (39..=42).contains(&polls),
        "polls in 20 min of OCR: {polls}"
    );
    let c = r.feed.cadence();
    assert_eq!(c.because, vec![bunko_store::Activity::Ocr]);
    tokio::time::sleep(Duration::from_secs(7)).await;
    let got = pickup(&mut r, "A/v2.cbz").await;
    assert!(got <= Duration::from_secs(31), "{got:?}");
    // The upload made it reader activity too; both lapse five minutes on.
    tokio::time::sleep(Duration::from_secs(301)).await;
    assert!(!r.feed.cadence().active);
}

/// A push feed (MEGA) hears of changes anyway: activity changes nothing.
#[tokio::test(start_paused = true)]
async fn a_push_feed_ignores_activity() {
    let f = FakeBackend::mega_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    let waits = r.fake.calls(FakeOp::WaitChange);
    r.feed.note_activity(bunko_store::Activity::Bridge);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(r.fake.calls(FakeOp::WaitChange), waits, "no extra poll");
    let c = r.feed.cadence();
    assert!(c.push && !c.active && c.because.is_empty(), "{c:?}");
    // Changes still arrive at once.
    let got = pickup(&mut r, "A/v2.cbz").await;
    assert!(got < Duration::from_secs(2), "{got:?}");
}

/// Regression: another install's lease heartbeat (it rewrites `.mokuro-bunko.json`
/// every `ttl / 3`, 5 min by default) and its queue files (a pre-release's root file,
/// and each series' `.mokuro-series-queue.json` of the queue file v2) are foreign
/// changes, but no reader's: counted, a standby install polled at the active interval
/// for good.
#[tokio::test(start_paused = true)]
async fn another_installs_control_files_are_not_reader_activity() {
    let f = FakeBackend::drive_like();
    seed(&f, &["A/v1.cbz"]);
    let mut r = rig_with(Arc::new(f), cadence_config(), None);
    r.ready().await;
    let before = r.fake.calls(FakeOp::Changes);
    for round in 0..3u8 {
        r.fake
            .reader_put("mokuro-reader/.mokuro-bunko.json", &[b'{', round, b'}']);
        r.fake
            .reader_put("mokuro-reader/.mokuro-queue.json", &[b'[', round, b']']);
        r.fake.reader_put(
            "mokuro-reader/A/.mokuro-series-queue.json",
            &[b'{', round, b'}'],
        );
        r.feed.poll_now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let c = r.feed.cadence();
        assert!(!c.active && c.because.is_empty(), "round {round}: {c:?}");
    }
    r.fake.reader_delete("mokuro-reader/.mokuro-queue.json");
    r.fake
        .reader_delete("mokuro-reader/A/.mokuro-series-queue.json");
    r.feed.poll_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        r.fake.calls(FakeOp::Changes) - before >= 4,
        "the feed polled"
    );
    assert!(!r.feed.cadence().active, "{:?}", r.feed.cadence());
    // A reader's own file in the root still counts.
    r.drain();
    put(&r.fake, "notes.json");
    r.feed.poll_now();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        r.feed.cadence().because,
        vec![bunko_store::Activity::Reader]
    );
}
