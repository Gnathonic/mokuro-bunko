//! The store sink of the OCR queue file v2 (`docs/design/queue-file-v2.md` §5, §6,
//! §12.1): each series' `.mokuro-series-queue.json` written through the outbox, the
//! marker's `series_queue` block, the settle rule, restarts, foreign files, the budget,
//! the early heartbeat, the store clock, and the outbox's dependency and class rules.
//! FakeBackend, real temp dirs, real time.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::series_queue::{SeriesQueueSource, SeriesQueueTiming, SnapshotFuture};
use bunko_remote::status::{LeaseEvent, MARKER_NAME, Marker};
use bunko_remote::{
    ApiClass, BErr, Backend, CaseMergePolicy, MergeChoice, RemoteStore, RemoteStoreConfig,
};
use bunko_sched::series_queue::{LiveJob, LiveState, RowDesc, SeriesLive, Snapshot};
use bunko_store::{Durability, LibraryStore, Mode, MountGuard, Origin, WriteIntent, fs};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const FILE: &str = ".mokuro-series-queue.json";
const WAIT: Duration = Duration::from_secs(30);

type Store = RemoteStore<FakeBackend>;

fn wall() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The scheduler, as the test sets it: the queue (its `now` follows the wall clock)
/// and the series with a metadata recompile pending.
#[derive(Default)]
struct Src {
    snap: Mutex<Snapshot>,
    regen: Mutex<BTreeSet<String>>,
    /// While set, a snapshot is not answered (the sink's look hangs on it) …
    hold: AtomicBool,
    /// … and this says one was asked for since.
    held: AtomicBool,
    /// The queue's clock is this many seconds ahead of the wall clock.
    ahead: AtomicU64,
}

impl SeriesQueueSource for Src {
    fn snapshot(&self) -> SnapshotFuture<'_> {
        Box::pin(async move {
            while self.hold.load(Ordering::Acquire) {
                self.held.store(true, Ordering::Release);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut s = self.snap.lock().clone();
            s.now = wall() + self.ahead.load(Ordering::Acquire) as f64;
            Some(s)
        })
    }

    fn regeneration_pending(&self, folder: &str) -> bool {
        self.regen.lock().contains(folder)
    }
}

impl Src {
    fn set(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.snap.lock());
    }
}

fn rows() -> Vec<RowDesc> {
    vec![RowDesc {
        kind: "ocr".into(),
        id: "main".into(),
        parts: json!([{"role": "recognizer", "name": "Main", "version": "1"}]),
    }]
}

fn queued(e: Option<f64>) -> Vec<LiveJob> {
    vec![LiveJob {
        row: "main".into(),
        state: LiveState::Queued { e },
    }]
}

fn running(t0: f64, e: f64) -> Vec<LiveJob> {
    vec![LiveJob {
        row: "main".into(),
        state: LiveState::Running { t0, e: Some(e) },
    }]
}

/// Set series `folder`'s volumes (none: the series owes nothing).
fn put_series(s: &mut Snapshot, folder: &str, vols: Vec<(&str, Vec<LiveJob>)>) {
    let key = folder.to_lowercase();
    if vols.is_empty() {
        s.series.remove(&key);
        return;
    }
    s.series.insert(
        key,
        SeriesLive {
            folder: folder.into(),
            vols: vols
                .into_iter()
                .map(|(stem, jobs)| (stem.to_string(), jobs))
                .collect::<BTreeMap<_, _>>(),
        },
    );
}

struct T {
    tmp: TempDir,
    root: PathBuf,
    fake: Arc<FakeBackend>,
    store: Option<Arc<Store>>,
    mount: Option<MountGuard>,
    src: Arc<Src>,
    tune: fn(&mut RemoteStoreConfig),
}

fn no_tune(_: &mut RemoteStoreConfig) {}

impl T {
    fn new(fake: FakeBackend, files: &[(&str, &[u8])], tune: fn(&mut RemoteStoreConfig)) -> T {
        fake.reader_mkdir(FOLDER);
        for (rel, bytes) in files {
            fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
        }
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("cloud/s/library");
        let src = Arc::new(Src::default());
        src.set(|s| s.rows = rows());
        let mut t = T {
            tmp,
            root,
            fake: Arc::new(fake),
            store: None,
            mount: None,
            src,
            tune,
        };
        t.start();
        t
    }

    fn cfg(&self) -> RemoteStoreConfig {
        let mut cfg = RemoteStoreConfig::new(&self.root, self.tmp.path().join("cloud/s"), FOLDER);
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.retry_base = Duration::from_millis(20);
        cfg.mount_id = 3;
        cfg.queue_floor = Some(Duration::from_millis(200));
        cfg.series_queue_timing = SeriesQueueTiming {
            hold_debounce: Duration::from_millis(300),
            unhold_debounce: Duration::from_millis(600),
            early_gap: Duration::from_secs(2),
            refit_every: Duration::from_secs(3600),
        };
        (self.tune)(&mut cfg);
        cfg
    }

    fn start(&mut self) {
        let store = RemoteStore::open_shared(self.cfg(), self.fake.clone()).unwrap();
        self.mount = Some(bunko_store::mount(store.clone() as Arc<dyn LibraryStore>));
        self.store = Some(store);
        assert!(self.s().wait_steady(WAIT));
    }

    /// The queue's source goes in (as the server installs it).
    fn connect(&self) {
        self.s().set_series_queue_source(self.src.clone());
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
        for s in rel.split('/') {
            p.push(s);
        }
        p
    }

    fn idle(&self) {
        assert!(self.s().wait_outbox_idle(WAIT), "{:?}", self.s().outbox());
    }

    /// Series `folder`'s file in the store.
    fn file(&self, folder: &str) -> Option<Value> {
        let n = self.fake.node_at(&format!("{FOLDER}/{folder}/{FILE}"))?;
        serde_json::from_slice(&self.fake.content(&n.pid)?).ok()
    }

    /// How many series files were uploaded so far.
    fn uploads(&self) -> usize {
        self.fake
            .upload_log()
            .iter()
            .filter(|n| n.as_str() == FILE)
            .count()
    }

    fn marker(&self) -> Marker {
        let root = self.fake.node_at(FOLDER).unwrap().pid;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let nodes = rt
            .block_on(self.fake.find_named(&root, MARKER_NAME))
            .unwrap()
            .0;
        let n = nodes.into_iter().find(|n| !n.trashed).expect("a marker");
        Marker::parse(&self.fake.content(&n.pid).unwrap()).unwrap()
    }

    fn holder(&self) {
        wait_until("the lease", || {
            self.s().lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
        });
    }
}

fn lease_quick(c: &mut RemoteStoreConfig) {
    c.lease = true;
}

/// No file staged (each staging takes a new revision) and none uploaded for `d`.
fn quiet(t: &T, d: Duration) {
    t.idle();
    let rev = t.s().series_queue().unwrap().rev();
    let n = t.uploads();
    std::thread::sleep(d);
    t.idle();
    assert_eq!(
        t.s().series_queue().unwrap().rev(),
        rev,
        "a file was staged again"
    );
    assert_eq!(
        t.uploads(),
        n,
        "a file was written again: {:?}",
        t.s().outbox()
    );
}

#[test]
fn every_owing_series_gets_its_file_and_time_alone_writes_nothing() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Alpha/Alpha 1.cbz", b"zip"),
            ("Alpha/Alpha 2.cbz", b"zip"),
            ("Beta/Beta 1.cbz", b"zip"),
            ("Quiet/Quiet 1.cbz", b"zip"),
        ],
        no_tune,
    );
    let now = wall();
    t.src.set(|s| {
        put_series(
            s,
            "Alpha",
            vec![
                ("Alpha 1", running(now - 60.0, now + 600.0)),
                ("Alpha 2", queued(Some(now + 1200.0))),
            ],
        );
        put_series(s, "Beta", vec![("Beta 1", queued(None))]);
    });
    assert_eq!(t.uploads(), 0, "nothing before the queue's source is in");
    t.connect();
    wait_until("both files", || {
        t.file("Alpha").is_some() && t.file("Beta").is_some()
    });
    t.idle();
    let a = t.file("Alpha").unwrap();
    assert_eq!(a["v"], 2);
    assert_eq!(a["instance_id"], t.s().instance_id());
    assert_eq!(a["series"], "Alpha");
    assert_eq!(
        a["rows"],
        json!([{"kind": "ocr", "id": "main", "parts": rows()[0].parts}])
    );
    let round = |x: f64| ((x / 60.0).round() as i64) * 60;
    assert_eq!(
        a["vols"]["Alpha 1"],
        json!([[0, "r", (now - 60.0).floor() as i64, round(now + 600.0)]])
    );
    let w = &a["vols"]["Alpha 2"][0];
    assert_eq!(w[1], "q");
    assert_eq!(
        w[2].as_i64().unwrap() % 60,
        0,
        "a work position rounded to 60: {w}"
    );
    assert_eq!(a["done"], json!({}));
    assert!(a["rev"].as_u64().unwrap() > 0);
    let b = t.file("Beta").unwrap();
    assert_eq!(b["vols"], json!({"Beta 1": [[0, "q", null]]}));
    assert!(
        t.file("Quiet").is_none(),
        "a series that owes nothing has no file"
    );
    assert_eq!(t.uploads(), 2);
    // Time passing, with the plan as it was, is never a reason to write (finding 1).
    quiet(&t, Duration::from_millis(1500));
    // A job added is.
    t.src.set(|s| {
        put_series(
            s,
            "Beta",
            vec![("Beta 1", queued(None)), ("Beta 2", queued(None))],
        );
    });
    wait_until("Beta's new job", || {
        t.file("Beta")
            .is_some_and(|b| b["vols"].get("Beta 2").is_some())
    });
    assert_eq!(t.uploads(), 3, "only Beta's file was written again");
}

#[test]
fn a_finished_job_stays_running_until_its_series_settles() {
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip"), ("Alpha/Alpha 2.cbz", b"zip")],
        |c| c.retry_base = Duration::from_secs(3),
    );
    let now = wall();
    t.src.set(|s| {
        put_series(
            s,
            "Alpha",
            vec![
                ("Alpha 1", running(now - 60.0, now + 600.0)),
                ("Alpha 2", queued(None)),
            ],
        )
    });
    t.connect();
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    t.idle();
    let first = t.file("Alpha").unwrap();
    // The sidecar's write is on its way (its first try failed: it waits seconds for the
    // next), and the series' metadata has a recompile pending.
    t.fake.fail_next(
        FakeOp::Upload,
        BErr::Transient("a dropped connection".into()),
    );
    let local = t.tmp.path().join("Alpha 1.mokuro");
    std::fs::write(&local, b"{}").unwrap();
    fs::publish(
        &local,
        t.abs("Alpha/Alpha 1.mokuro"),
        &WriteIntent::new(
            Mode::CreateNew,
            Origin::Ocr { claim: "c1".into() },
            Durability::Deferred,
        ),
    )
    .unwrap();
    wait_until("the sidecar's first try", || {
        t.s().outbox().iter().any(|o| o.last_error.is_some())
    });
    t.src.regen.lock().insert("Alpha".into());
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 2", queued(None))]));
    // Not settled: the finished job still shows running, so nothing is written.
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(t.file("Alpha").unwrap()["vols"], first["vols"]);
    assert!(
        t.s().outbox().iter().any(|o| o.dest.ends_with(".mokuro")),
        "the sidecar is still on its way: {:?}",
        t.s().outbox()
    );
    // The sidecar lands; the recompile is still pending.
    wait_until("the sidecar", || {
        t.fake
            .node_at(&format!("{FOLDER}/Alpha/Alpha 1.mokuro"))
            .is_some()
    });
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(t.file("Alpha").unwrap()["vols"], first["vols"]);
    // Settled: the job leaves, with a done entry.
    t.src.regen.lock().clear();
    wait_until("Alpha 1 done", || {
        t.file("Alpha")
            .is_some_and(|a| a["vols"].get("Alpha 1").is_none())
    });
    let a = t.file("Alpha").unwrap();
    assert!(a["done"]["Alpha 1"].as_i64().unwrap() >= now as i64 - 1);
    assert_eq!(a["vols"], json!({"Alpha 2": [[0, "q", null]]}));
    // Its last job leaving: the file keeps only the done tail.
    t.src.set(|s| put_series(s, "Alpha", vec![]));
    wait_until("Alpha owes nothing", || {
        t.file("Alpha")
            .is_some_and(|a| a["vols"] == json!({}) && a["done"].get("Alpha 2").is_some())
    });
    let n = t.uploads();
    // A restart writes nothing, and the revision keeps growing.
    t.idle();
    let rev = t.file("Alpha").unwrap()["rev"].as_u64().unwrap();
    t.stop();
    t.start();
    t.connect();
    quiet(&t, Duration::from_millis(1500));
    assert_eq!(t.uploads(), n);
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 3", queued(None))]));
    wait_until("Alpha 3", || {
        t.file("Alpha")
            .is_some_and(|a| a["vols"].get("Alpha 3").is_some())
    });
    let a = t.file("Alpha").unwrap();
    assert!(a["rev"].as_u64().unwrap() > rev, "{a}");
    assert!(
        a["done"].get("Alpha 1").is_some() && a["done"].get("Alpha 2").is_some(),
        "the done tail survived the restart: {a}"
    );
}

/// Regression: a commit reached the sink's saved state only at the sink's next look,
/// so a store stopped before that look (a slow one, a busy machine) forgot the file
/// had landed and wrote it again at its next start.
#[test]
fn a_file_that_landed_just_before_a_stop_is_not_written_again() {
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip"), ("Alpha/Alpha 2.cbz", b"zip")],
        // The retry lands about 2 s after the failure: long after the test has seen the
        // failure and held the sink's look, long before that look gives up (5 s).
        |c| c.retry_base = Duration::from_secs(2),
    );
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    t.connect();
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    t.idle();
    // The next write's first try fails: it waits about two seconds for the next …
    t.fake.fail_next(
        FakeOp::Upload,
        BErr::Transient("a dropped connection".into()),
    );
    t.src.set(|s| {
        put_series(
            s,
            "Alpha",
            vec![("Alpha 1", queued(None)), ("Alpha 2", queued(None))],
        )
    });
    wait_until("the first try", || {
        t.s().outbox().iter().any(|o| o.last_error.is_some())
    });
    // … and the sink's next look hangs on the queue until the store stops.
    t.src.hold.store(true, Ordering::Release);
    wait_until("the sink's look on hold", || {
        t.src.held.load(Ordering::Acquire)
    });
    let has_2 = |t: &T| {
        t.file("Alpha")
            .is_some_and(|a| a["vols"].get("Alpha 2").is_some())
    };
    assert!(!has_2(&t), "the write landed before the look hung");
    wait_until("Alpha 2 in the file", || has_2(&t));
    t.idle();
    let n = t.uploads();
    t.stop();
    t.src.hold.store(false, Ordering::Release);
    t.start();
    t.connect();
    quiet(&t, Duration::from_millis(1000));
    assert_eq!(t.uploads(), n, "the restart wrote the file again");
}

#[test]
fn a_volume_finished_before_any_file_showed_it_is_named_done_once_settled() {
    // Regression (rig S4/S6): a volume OCR'd within one write window never reached a
    // series file, so no reader ever learnt it finished.
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Beta/Beta 1.cbz", b"zip")],
        |c| c.retry_base = Duration::from_secs(3),
    );
    t.connect();
    quiet(&t, Duration::from_millis(600));
    assert!(t.file("Beta").is_none());
    // Its sidecar is on its way (the first try failed), and the scheduler already
    // counts the volume finished: the series is not settled.
    t.fake.fail_next(
        FakeOp::Upload,
        BErr::Transient("a dropped connection".into()),
    );
    let local = t.tmp.path().join("Beta 1.mokuro");
    std::fs::write(&local, b"{}").unwrap();
    fs::publish(
        &local,
        t.abs("Beta/Beta 1.mokuro"),
        &WriteIntent::new(
            Mode::CreateNew,
            Origin::Ocr { claim: "c1".into() },
            Durability::Deferred,
        ),
    )
    .unwrap();
    wait_until("the sidecar's first try", || {
        t.s().outbox().iter().any(|o| o.last_error.is_some())
    });
    let at = wall() - 1.0;
    t.src.set(|s| {
        s.finished.insert(
            "beta".into(),
            ("Beta".into(), BTreeMap::from([("Beta 1".to_string(), at)])),
        );
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(t.file("Beta").is_none(), "nothing before the sidecar lands");
    wait_until("the sidecar", || {
        t.fake
            .node_at(&format!("{FOLDER}/Beta/Beta 1.mokuro"))
            .is_some()
    });
    wait_until("Beta's file", || t.file("Beta").is_some());
    let b = t.file("Beta").unwrap();
    assert_eq!(b["vols"], json!({}), "{b}");
    assert_eq!(b["rows"], json!([]), "{b}");
    assert!(b["done"]["Beta 1"].as_i64().unwrap() >= at as i64, "{b}");
    // Written once.
    let n = t.uploads();
    assert_eq!(n, 1);
    quiet(&t, Duration::from_millis(1500));
}

#[test]
fn a_folder_left_with_no_archive_loses_its_file_done_tail_and_all() {
    // Regression (rig S4): a reader renames a series volume by volume, so the old
    // folder kept only the series file, its `done` tail holding it there for a day: a
    // series folder that never emptied.
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip"), ("Alpha/Alpha 2.cbz", b"zip")],
        no_tune,
    );
    let at = wall() - 1.0;
    t.src.set(|s| {
        s.finished.insert(
            "alpha".into(),
            (
                "Alpha".into(),
                BTreeMap::from([("Alpha 1".to_string(), at), ("Alpha 2".to_string(), at)]),
            ),
        );
    });
    t.connect();
    wait_until("Alpha's done tail", || {
        t.file("Alpha").is_some_and(|a| {
            a["done"].get("Alpha 1").is_some() && a["done"].get("Alpha 2").is_some()
        })
    });
    t.idle();
    // The reader renames the series: each archive moves to the new folder.
    t.fake.reader_rename(
        &format!("{FOLDER}/Alpha/Alpha 1.cbz"),
        &format!("{FOLDER}/Alpha renamed/Alpha 1.cbz"),
    );
    t.s().feed().poll_now();
    t.idle();
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        t.file("Alpha").is_some(),
        "an archive is left: the file stays"
    );
    t.fake.reader_rename(
        &format!("{FOLDER}/Alpha/Alpha 2.cbz"),
        &format!("{FOLDER}/Alpha renamed/Alpha 2.cbz"),
    );
    t.s().feed().poll_now();
    wait_until("Alpha's file gone", || t.file("Alpha").is_none());
    // And it stays gone: the volumes it named done are not named there again, and the
    // new folder, owing nothing, gets no file.
    let n = t.uploads();
    std::thread::sleep(Duration::from_millis(1500));
    t.s().feed().poll_now();
    t.idle();
    assert!(t.file("Alpha").is_none());
    assert!(t.file("Alpha renamed").is_none());
    assert_eq!(t.uploads(), n);
}

#[test]
fn foreign_files_are_rewritten_and_leftovers_deleted() {
    let foreign = br#"{"v":2,"instance_id":"another-bunko","rev":1,"vols":{}}"#;
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            (".mokuro-queue.json", br#"{"version":1}"#),
            ("Alpha/Alpha 1.cbz", b"zip"),
            ("Alpha/.mokuro-series-queue.json", foreign),
            ("Beta/Beta 1.cbz", b"zip"),
            ("Beta/.MOKURO-Series-Queue.json", foreign),
            ("Gamma/Gamma 1.cbz", b"zip"),
            ("Gamma/.mokuro-series-queue.json", foreign),
        ],
        lease_quick,
    );
    t.holder();
    t.src.set(|s| {
        put_series(s, "Alpha", vec![("Alpha 1", queued(None))]);
        put_series(s, "Beta", vec![("Beta 1", queued(None))]);
    });
    t.connect();
    let ours = |f: Option<Value>| f.is_some_and(|f| f["instance_id"] == t.s().instance_id());
    wait_until("every leftover gone and every file ours", || {
        t.fake
            .node_at(&format!("{FOLDER}/.mokuro-queue.json"))
            .is_none()
            && t.fake.node_at(&format!("{FOLDER}/Gamma/{FILE}")).is_none()
            && t.fake
                .node_at(&format!("{FOLDER}/Beta/.MOKURO-Series-Queue.json"))
                .is_none()
            && ours(t.file("Alpha"))
            && ours(t.file("Beta"))
    });
    // Other Bunkos' files went to the trash, not away for good.
    assert!(
        t.fake.trashed_log().len() >= 3,
        "{:?}",
        t.fake.trashed_log()
    );
    t.idle();
    // A user deleting a file: it is written again.
    let n = t.uploads();
    t.fake.reader_delete(&format!("{FOLDER}/Alpha/{FILE}"));
    t.s().feed().poll_now();
    wait_until("Alpha's file again", || ours(t.file("Alpha")));
    assert_eq!(t.uploads(), n + 1);
}

/// More leftovers than a window's burst, in folders that refuse the delete: each is tried
/// once a window and no more, and however long that goes on, a series that owes a file
/// gets it.
#[test]
fn leftovers_that_may_not_be_deleted_keep_no_file_waiting() {
    const STRAYS: usize = 25;
    let foreign: &[u8] = br#"{"v":2,"instance_id":"another-bunko","rev":1,"vols":{}}"#;
    let names: Vec<(String, String)> = (0..STRAYS)
        .map(|i| (format!("S{i:02}/v.cbz"), format!("S{i:02}/{FILE}")))
        .collect();
    let mut files: Vec<(&str, &[u8])> = vec![("Zeta/Zeta 1.cbz", b"zip")];
    for (cbz, stray) in &names {
        files.push((cbz, b"zip"));
        files.push((stray, foreign));
    }
    // 20 writes and deletes a window.
    let t = T::new(FakeBackend::webdav_plain(), &files, no_tune);
    let folders: Vec<String> = (0..STRAYS).map(|i| format!("{FOLDER}/S{i:02}")).collect();
    let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
    t.fake.refuse_writes_in(&folders);
    t.connect();
    let deletes = || t.fake.calls(FakeOp::Trash);
    // Hours go by, a few windows at each: what waited that long would be written first.
    for hours in 1..=4 {
        let n = deletes();
        wait_until("a few windows", || deletes() >= n + 2 * STRAYS);
        t.src.ahead.store(hours * 3700, Ordering::Release);
    }
    let n = deletes();
    wait_until("another window", || deletes() > n + STRAYS);
    t.src
        .set(|s| put_series(s, "Zeta", vec![("Zeta 1", queued(None))]));
    wait_until("the owed file", || t.file("Zeta").is_some());
    for (_, stray) in &names {
        assert!(t.fake.node_at(&format!("{FOLDER}/{stray}")).is_some());
    }
}

/// A leftover's delete that is refused is not tried again on the spot.
#[test]
fn a_refused_delete_of_a_leftover_is_tried_once_a_window() {
    let foreign = br#"{"v":2,"instance_id":"another-bunko","rev":1,"vols":{}}"#;
    let t = T::new(
        FakeBackend::webdav_plain(),
        &[
            ("Gamma/Gamma 1.cbz", b"zip"),
            ("Gamma/.mokuro-series-queue.json", foreign),
        ],
        |c| c.queue_floor = Some(Duration::from_secs(3600)),
    );
    t.fake.refuse_writes_in(&[&format!("{FOLDER}/Gamma")]);
    t.connect();
    let state = || t.s().series_queue().unwrap().status_json();
    wait_until("the window's burst", || {
        t.fake.calls(FakeOp::Trash) > 0 && state()["backlog"] == 0
    });
    assert_eq!(t.fake.calls(FakeOp::Trash), 1);
    t.fake.refuse_writes_in(&[]);
}

/// A server that answers a leftover's delete as one it will never do: window after
/// window, no conflict row and no failed op is left behind.
#[test]
fn a_delete_refused_for_good_leaves_no_row_each_window() {
    const REFUSED: usize = 5;
    let foreign = br#"{"v":2,"instance_id":"another-bunko","rev":1,"vols":{}}"#;
    let stray = "Gamma/.mokuro-series-queue.json";
    let t = T::new(
        FakeBackend::webdav_plain(),
        &[("Gamma/Gamma 1.cbz", b"zip"), (stray, foreign)],
        no_tune,
    );
    for _ in 0..REFUSED {
        t.fake.fail_next(
            FakeOp::Trash,
            bunko_remote::BErr::Fatal("not allowed (405)".into()),
        );
    }
    t.connect();
    wait_until("the leftover gone", || {
        t.fake.node_at(&format!("{FOLDER}/{stray}")).is_none()
    });
    assert_eq!(t.fake.calls(FakeOp::Trash), REFUSED + 1, "one try a window");
    t.idle();
    assert_eq!(t.s().conflicts(), []);
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
}

/// The same for Bunko's own file, due to go once its series owes nothing.
#[test]
fn a_refused_delete_of_an_expired_file_does_not_wait_first_in_line() {
    let t = T::new(
        FakeBackend::webdav_plain(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        no_tune,
    );
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    t.connect();
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    t.idle();
    t.src.set(|s| put_series(s, "Alpha", vec![]));
    wait_until("nothing owed in it", || {
        t.file("Alpha").is_some_and(|f| f["vols"] == json!({}))
    });
    t.idle();
    t.fake.refuse_writes_in(&[&format!("{FOLDER}/Alpha")]);
    // Past the time a finished volume stays listed.
    t.src.ahead.store(30 * 86400, Ordering::Release);
    let deletes = || t.fake.calls(FakeOp::DeletePermanent);
    wait_until("the refused delete", || deletes() > 0);
    let state = || t.s().series_queue().unwrap().status_json();
    wait_until("no mark left over", || state()["backlog"] == 0);
    let n = deletes();
    wait_until("a try in a later window", || deletes() > n);
    assert!(t.file("Alpha").is_some());
    t.fake.refuse_writes_in(&[]);
    wait_until("the file gone", || t.file("Alpha").is_none());
}

#[test]
fn the_marker_carries_the_queue_block_and_no_root_queue_file() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        lease_quick,
    );
    t.src.set(|s| {
        put_series(s, "Alpha", vec![("Alpha 1", queued(None))]);
        s.held_rows.insert("lines".into());
    });
    t.connect();
    t.holder();
    wait_until("the block in the marker", || {
        t.marker().series_queue.is_some()
    });
    let m = t.marker();
    assert_eq!(m.queue, None);
    let b = m.series_queue.unwrap();
    assert_eq!(b["v"], 2);
    assert_eq!(b["file"], FILE);
    assert_eq!(b["held"], Value::Null);
    assert_eq!(b["held_rows"], json!(["lines"]));
    assert_eq!(b["clock"].as_array().unwrap().len(), 2);
    assert!(b["clock_at"].as_i64().is_some());
    let raw: Value = {
        let root = t.fake.node_at(FOLDER).unwrap().pid;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let n = rt
            .block_on(t.fake.find_named(&root, MARKER_NAME))
            .unwrap()
            .0;
        serde_json::from_slice(&t.fake.content(&n[0].pid).unwrap()).unwrap()
    };
    assert_eq!(raw["queue"], Value::Null, "{raw}");
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    assert!(
        t.fake
            .node_at(&format!("{FOLDER}/.mokuro-queue.json"))
            .is_none()
    );
}

#[test]
fn status_files_off_writes_no_series_file_and_no_block() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        |c| {
            lease_quick(c);
            c.status_files = false;
        },
    );
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    t.connect();
    t.holder();
    assert!(t.s().series_queue().is_none());
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(t.uploads(), 0);
    assert_eq!(t.marker().series_queue, None);
}

#[test]
fn files_are_written_on_the_store_clock() {
    // The fake provider's clock is far behind this machine's.
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip"), ("Alpha/Alpha 2.cbz", b"zip")],
        lease_quick,
    );
    t.holder();
    let now = wall();
    let server = t.fake.now_ms() as f64 / 1000.0;
    assert!(now - server > 3600.0, "the fake's clock is not skewed");
    t.src.set(|s| {
        put_series(
            s,
            "Alpha",
            vec![
                ("Alpha 1", running(now - 120.0, now + 600.0)),
                ("Alpha 2", queued(None)),
            ],
        )
    });
    // The files and the marker's block (it comes with a heartbeat) are written in no
    // order: here the block always comes last.
    let marker = t.fake.hold_marker_writes();
    t.connect();
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    let a = t.file("Alpha").unwrap();
    let off = now - server;
    let at = a["at"].as_f64().unwrap();
    assert!(
        (at - (now - off)).abs() < 60.0,
        "at {at} is on the store's clock"
    );
    let job = &a["vols"]["Alpha 1"][0];
    assert!(
        (job[2].as_f64().unwrap() - (now - 120.0 - off)).abs() < 60.0,
        "{job}"
    );
    assert!(
        (job[3].as_f64().unwrap() - (now + 600.0 - off)).abs() < 120.0,
        "{job}"
    );
    assert_eq!(t.marker().series_queue, None);
    drop(marker);
    wait_until("the block in the marker", || {
        t.marker().series_queue.is_some()
    });
    let clock_at = t.marker().series_queue.unwrap()["clock_at"]
        .as_f64()
        .unwrap();
    assert!(
        (clock_at - (now - off)).abs() < 120.0,
        "the clock too: {clock_at}"
    );
}

#[test]
fn a_hold_asks_for_an_early_heartbeat_at_most_once_per_gap() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        |c| {
            lease_quick(c);
            // Regular heartbeats every 40 s: none during the test.
            c.lease_ttl = Some(Duration::from_secs(120));
        },
    );
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    t.connect();
    t.holder();
    wait_until("the block", || t.marker().series_queue.is_some());
    let held = |t: &T| t.marker().series_queue.unwrap()["held"].clone();
    assert_eq!(held(&t), Value::Null);
    t.src.set(|s| s.held = Some("no-processor".into()));
    wait_until("the hold in the marker", || {
        held(&t) == json!({"reason": "no-processor"})
    });
    let first = Instant::now();
    // An unhold right after: the next early heartbeat waits for the gap (2 s).
    t.src.set(|s| s.held = None);
    wait_until("the unhold in the marker", || held(&t) == Value::Null);
    assert!(
        first.elapsed() >= Duration::from_millis(1500),
        "a second early heartbeat {:?} after the first",
        first.elapsed()
    );
}

#[test]
fn a_window_stages_at_most_its_cap() {
    let files: Vec<(String, &[u8])> = (0..20)
        .map(|i| (format!("S{i:02}/S{i:02} 1.cbz"), &b"zip"[..]))
        .collect();
    let refs: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
    // OneDrive: 15 per window; a window of 5 s.
    let t = T::new(FakeBackend::onedrive_like(), &refs, |c| {
        c.queue_floor = Some(Duration::from_secs(5))
    });
    let sink = t.s().series_queue().unwrap().clone();
    assert_eq!(sink.cap(), 15);
    t.src.set(|s| {
        for i in 0..20 {
            let folder = format!("S{i:02}");
            let stem = format!("S{i:02} 1");
            put_series(s, &folder, vec![(stem.as_str(), queued(None))]);
        }
    });
    // Series with a file in the store (an upload the outbox retried counts once).
    let written = |t: &T| {
        (0..20)
            .filter(|i| t.file(&format!("S{i:02}")).is_some())
            .count()
    };
    let start = Instant::now();
    t.connect();
    wait_until("the first burst", || written(&t) >= 15);
    t.idle();
    if start.elapsed() < Duration::from_secs(4) {
        assert_eq!(written(&t), 15, "one window, one burst of B");
        assert_eq!(sink.backlog_len(), 5, "the rest waits");
    }
    wait_until("the second burst", || written(&t) == 20);
    assert!(
        start.elapsed() >= Duration::from_secs(5),
        "the rest waited for the next window"
    );
}

/// A Status op of a series' queue file, published directly (as the sink stages it).
fn status_put(t: &T, rel: &str, bytes: &[u8]) {
    let local = t.tmp.path().join(rel.replace('/', "_"));
    std::fs::write(&local, bytes).unwrap();
    fs::publish(
        &local,
        t.abs(rel),
        &WriteIntent::new(
            Mode::Replace { base: None },
            Origin::Status,
            Durability::Deferred,
        ),
    )
    .unwrap();
}

fn put(t: &T, rel: &str, bytes: &[u8], origin: Origin, mode: Mode) {
    let local = t.tmp.path().join(rel.replace('/', "_"));
    std::fs::write(&local, bytes).unwrap();
    fs::publish(
        &local,
        t.abs(rel),
        &WriteIntent::new(mode, origin, Durability::Deferred),
    )
    .unwrap();
}

#[test]
fn a_queue_file_waits_only_for_earlier_ocr_and_compiler_writes_of_its_series() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("S/S 1.cbz", b"zip"), ("T/T 1.cbz", b"zip")],
        |c| {
            c.status_files = false;
            c.retry_base = Duration::from_secs(2);
        },
    );
    // The sidecar's first try fails: it waits seconds for the next.
    t.fake.fail_next(
        FakeOp::Upload,
        BErr::Transient("a dropped connection".into()),
    );
    put(
        &t,
        "S/S 1.mokuro",
        b"{}",
        Origin::Ocr { claim: "c".into() },
        Mode::CreateNew,
    );
    wait_until("the sidecar's first try", || {
        t.s().outbox().iter().any(|o| o.last_error.is_some())
    });
    status_put(&t, &format!("S/{FILE}"), b"{\"v\":2}");
    status_put(&t, &format!("T/{FILE}"), b"{\"v\":2}");
    t.idle();
    let log = t.fake.upload_log();
    let at = |name: &str, nth: usize| {
        log.iter()
            .enumerate()
            .filter(|(_, n)| n.as_str() == name)
            .nth(nth)
            .map(|(i, _)| i)
            .unwrap_or_else(|| panic!("no {name} #{nth}: {log:?}"))
    };
    // T's file did not wait for S's sidecar; S's did.
    assert!(at(FILE, 0) < at("S 1.mokuro", 0), "{log:?}");
    assert!(at(FILE, 1) > at("S 1.mokuro", 0), "{log:?}");
    assert!(t.fake.node_at(&format!("{FOLDER}/T/{FILE}")).is_some());
    // Every call of theirs ran in the background class; with no lease, none in the
    // lease's.
    let stats = t.s().api_stats();
    assert_eq!(stats.last_hour(ApiClass::Lease).calls, 0);
    assert!(stats.last_hour(ApiClass::Background).calls > 0);
}

#[test]
fn series_json_and_the_queue_file_never_wait_for_each_other() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("S/S 1.cbz", b"zip"), ("U/U 1.cbz", b"zip")],
        |c| c.status_files = false,
    );
    let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let g = gate.clone();
        t.s().set_lease_gate(Arc::new(move || {
            g.load(std::sync::atomic::Ordering::Acquire)
        }));
    }
    // series.json, then the queue file; then (in another series) the other way round.
    put(
        &t,
        "S/series.json",
        b"{}",
        Origin::Compiler,
        Mode::Replace { base: None },
    );
    status_put(&t, &format!("S/{FILE}"), b"{}");
    gate.store(true, std::sync::atomic::Ordering::Release);
    t.idle();
    gate.store(false, std::sync::atomic::Ordering::Release);
    status_put(&t, &format!("U/{FILE}"), b"{}");
    put(
        &t,
        "U/series.json",
        b"{}",
        Origin::Compiler,
        Mode::Replace { base: None },
    );
    gate.store(true, std::sync::atomic::Ordering::Release);
    t.idle();
    for p in [
        "S/series.json",
        "S/.mokuro-series-queue.json",
        "U/series.json",
        "U/.mokuro-series-queue.json",
    ] {
        assert!(t.fake.node_at(&format!("{FOLDER}/{p}")).is_some(), "{p}");
    }
}

/// On every provider shape: a file rewritten in place (the Status fast path, or MEGA's
/// new node per write) is still this sink's own once the feed has listed it again, so
/// a quiet queue never writes again (a version the feed reports differently from the
/// write's answer would read as foreign and be rewritten forever).
#[test]
fn a_rewritten_file_stays_own_through_feed_polls_on_every_provider() {
    for (name, fake) in [
        ("webdav_cas", FakeBackend::webdav_cas()),
        ("webdav_plain", FakeBackend::webdav_plain()),
        ("onedrive_like", FakeBackend::onedrive_like()),
        ("mega_like", FakeBackend::mega_like()),
        ("drive_like", FakeBackend::drive_like()),
    ] {
        let t = T::new(fake, &[("Gamma/Gamma 1.cbz", b"zip")], no_tune);
        t.src
            .set(|s| put_series(s, "Gamma", vec![("Gamma 1", queued(None))]));
        t.connect();
        wait_until("Gamma's file", || t.file("Gamma").is_some());
        t.idle();
        t.src.set(|s| {
            put_series(
                s,
                "Gamma",
                vec![("Gamma 1", queued(None)), ("Gamma 2", queued(None))],
            )
        });
        wait_until("Gamma 2", || {
            t.file("Gamma")
                .is_some_and(|g| g["vols"].get("Gamma 2").is_some())
        });
        t.idle();
        let n = t.uploads();
        for _ in 0..3 {
            t.s().feed().poll_now();
            std::thread::sleep(Duration::from_millis(400));
        }
        quiet(&t, Duration::from_millis(1200));
        assert_eq!(t.uploads(), n, "{name}: written again");
        assert_eq!(n, 2, "{name}: one write per change");
    }
}

/// A server that lists a new file with a weak tag and drops the mark later (Apache): the
/// file is still this sink's own, and a quiet queue does not write it again.
#[test]
fn a_file_whose_tag_loses_its_weak_mark_is_not_written_again() {
    let fake = FakeBackend::webdav_plain();
    fake.weak_new_versions(true);
    let t = T::new(fake, &[("Gamma/Gamma 1.cbz", b"zip")], no_tune);
    t.src
        .set(|s| put_series(s, "Gamma", vec![("Gamma 1", queued(None))]));
    t.connect();
    wait_until("Gamma's file", || t.file("Gamma").is_some());
    t.idle();
    let weak = || {
        let m = fs::metadata(t.abs("Gamma/.mokuro-series-queue.json")).unwrap();
        m.version().unwrap().as_str().starts_with("W/")
    };
    assert!(weak());
    let n = t.uploads();
    t.fake.weak_new_versions(false);
    t.s().feed().poll_now();
    wait_until("the version without the mark", || !weak());
    quiet(&t, Duration::from_millis(1200));
    assert_eq!(t.uploads(), n, "written again");
}

// ---- the upgrade from the root queue file, and a source with no answer yet ---------

/// The root queue file a 0.8 pre-release wrote.
const ROOT: &str = ".mokuro-queue.json";

/// What a pre-release's lost root-file writes left in the outbox, as a trial library
/// had them: FAILED at UPLOADING with attempts 0 ("the staged bytes cannot be read"),
/// their bytes gone, a `failed-op` conflict each.
fn seed_failed_root_writes(t: &T, ids: &[u64], file_pid: &str, root_pid: &str) {
    let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
    let why = "the staged bytes cannot be read: No such file or directory (os error 2)";
    for id in ids {
        db.execute(
            "INSERT INTO outbox(op_id, seq, kind, dest, mode, origin, durability, target_pid, \
             parent_pid, name, staged, sha256, size, state, attempts, next_at, last_error, \
             created_at) VALUES(?1, ?2, 'put', ?3, 'replace', 'status', 'deferred', ?4, ?5, \
             ?3, ?1, ?6, 20, 'FAILED', 0, 0, ?7, ?8)",
            rusqlite::params![
                id.to_string(),
                *id as i64,
                ROOT,
                file_pid,
                root_pid,
                "0".repeat(64),
                why,
                (wall() * 1000.0) as i64
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO conflict(kind, path, pid, detail, first_seen) \
             VALUES('failed-op', ?1, ?2, ?3, ?4)",
            rusqlite::params![ROOT, file_pid, why, (wall() * 1000.0) as i64],
        )
        .unwrap();
    }
}

/// The first start after a 0.8 pre-release that wrote the root `.mokuro-queue.json`:
/// none of that file's writes is left in the outbox (one on its way is never sent, the
/// lost ones no longer show as failed, their conflicts go), the lease holder deletes
/// the file (its own version, for good), and the series files appear.
#[test]
fn an_upgrade_drops_the_root_queue_files_writes_and_deletes_it() {
    // A file of that name in a series folder is not the leftover: a reader's.
    let readers = br#"{"mine":true}"#;
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Alpha/Alpha 1.cbz", b"zip"),
            ("Alpha/.mokuro-queue.json", readers),
        ],
        lease_quick,
    );
    t.holder();
    let theirs = t.fake.node_at(&format!("{FOLDER}/Alpha/{ROOT}")).unwrap();
    let replace = || Mode::Replace { base: None };
    // The pre-release's root file: its status writer's own version.
    put(
        &t,
        ROOT,
        br#"{"version":1,"n":1}"#,
        Origin::Status,
        replace(),
    );
    t.idle();
    let v1 = t.fake.node_at(&format!("{FOLDER}/{ROOT}")).unwrap();
    let root = t.fake.node_at(FOLDER).unwrap();
    // One more on its way when it stopped: staged, held.
    t.s().set_lease_gate(Arc::new(|| false));
    put(
        &t,
        ROOT,
        br#"{"version":1,"n":2}"#,
        Origin::Status,
        replace(),
    );
    wait_until("the write held", || {
        t.s()
            .outbox()
            .iter()
            .any(|o| o.dest == ROOT && o.state == "HELD")
    });
    t.stop();
    seed_failed_root_writes(&t, &[9001, 9002], &v1.pid, &root.pid);
    t.start();
    let ob = t.s().outbox();
    assert!(ob.iter().all(|o| o.dest != ROOT), "{ob:?}");
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    t.holder();
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    t.connect();
    wait_until("the root file gone and Alpha's file", || {
        t.fake.node_at(&format!("{FOLDER}/{ROOT}")).is_none() && t.file("Alpha").is_some()
    });
    t.idle();
    assert!(
        t.fake.deleted_log().contains(&v1.pid),
        "deleted {:?}, trashed {:?}",
        t.fake.deleted_log(),
        t.fake.trashed_log()
    );
    let root_uploads = t.fake.upload_log().iter().filter(|n| *n == ROOT).count();
    assert_eq!(root_uploads, 1, "the held write was sent");
    assert!(t.s().outbox().iter().all(|o| o.dest != ROOT));
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    let now = t.fake.node_at(&format!("{FOLDER}/Alpha/{ROOT}")).unwrap();
    assert_eq!(now.pid, theirs.pid);
    assert_eq!(t.fake.content(&now.pid).unwrap(), readers);
    assert!(!t.fake.trashed_log().contains(&theirs.pid));
}

/// A queue source with no answer yet (the server's, until its first walk of the
/// library is over: an hour on a large cloud library).
#[derive(Default)]
struct Silent {
    asks: std::sync::atomic::AtomicUsize,
}

impl SeriesQueueSource for Silent {
    fn snapshot(&self) -> SnapshotFuture<'_> {
        self.asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Box::pin(async { None })
    }

    fn regeneration_pending(&self, _folder: &str) -> bool {
        false
    }

    fn waiting_for(&self) -> Option<&'static str> {
        Some("first_walk")
    }
}

/// Regression: a source with no answer was asked again every 10 ms (the sink looked
/// again at once when it had never looked), so the scheduler was asked about a
/// hundred times a second for as long as its first walk ran.
#[test]
fn a_source_with_no_answer_yet_is_asked_about_once_a_second() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        no_tune,
    );
    let silent = Arc::new(Silent::default());
    t.s().set_series_queue_source(silent.clone());
    let asks = || silent.asks.load(std::sync::atomic::Ordering::Relaxed);
    wait_until("the first question", || asks() > 0);
    let n = asks();
    std::thread::sleep(Duration::from_secs(3));
    let asked = asks() - n;
    assert!(asked <= 6, "asked {asked} times in 3 s");
    assert_eq!(t.uploads(), 0);
}

/// The sink's status says why no series file is written yet, then what it wrote.
#[test]
fn the_sink_status_says_why_nothing_is_written_yet() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Alpha/Alpha 1.cbz", b"zip")],
        no_tune,
    );
    let sink = t.s().series_queue().unwrap().clone();
    let state = || sink.status_json()["state"].as_str().unwrap().to_string();
    assert_eq!(state(), "no_source");
    let st = sink.status_json();
    assert_eq!(
        st,
        json!({"state": "no_source", "files": 0, "staged": 0, "backlog": 0,
               "last_flush_at": null})
    );
    // The server's queue, before its first walk of the library is over.
    t.s().set_series_queue_source(Arc::new(Silent::default()));
    wait_until("waiting for the first walk", || {
        state() == "waiting_for_first_walk"
    });
    assert_eq!(t.uploads(), 0);
    // The queue answers: Alpha's file is written.
    t.src
        .set(|s| put_series(s, "Alpha", vec![("Alpha 1", queued(None))]));
    let start = wall();
    t.connect();
    wait_until("Alpha's file", || t.file("Alpha").is_some());
    t.idle();
    wait_until("idle", || state() == "idle");
    let st = sink.status_json();
    assert_eq!(st["files"], 1, "{st}");
    assert_eq!(st["staged"], 0, "{st}");
    assert_eq!(st["backlog"], 0, "{st}");
    let at = st["last_flush_at"].as_f64().unwrap();
    assert!(at >= start - 1.0 && at <= wall() + 1.0, "{st}");
    // The writes held (the lease lost, say): fenced.
    t.s().set_lease_gate(Arc::new(|| false));
    wait_until("fenced", || state() == "fenced");
    t.s().set_lease_gate(Arc::new(|| true));
    wait_until("idle again", || state() == "idle");
}

// ---- two spellings of a series ------------------------------------------------------

/// Two spellings merge; no OCR is anywhere near them.
struct Merging;

impl CaseMergePolicy for Merging {
    fn prefer_main(&self, _: &std::path::Path, _: &std::path::Path) -> MergeChoice {
        MergeChoice::Block
    }
}

/// The storages that hold `kingdom/` beside `Kingdom/`.
fn two_spellings() -> Vec<(&'static str, FakeBackend)> {
    vec![
        ("drive_like", FakeBackend::drive_like()),
        ("mega_like", FakeBackend::mega_like()),
        (
            "mega_keeps_old",
            FakeBackend::mega_like().replace_keeps_old(),
        ),
        ("webdav_plain", FakeBackend::webdav_plain()),
        ("webdav_cas", FakeBackend::webdav_cas()),
        ("folder_like", FakeBackend::folder_like()),
    ]
}

fn merge_quickly(c: &mut RemoteStoreConfig) {
    c.quiet = Duration::from_millis(100);
    c.merge_interval = Duration::from_millis(50);
}

impl T {
    /// `kingdom/` with a queue file that names Vol 2 done; then the older `Kingdom/`
    /// arrives, and its queue file names Vol 1 as owed. No merge runs yet.
    fn a_file_in_each_spelling(fake: FakeBackend, name: &str) -> T {
        let t = T::new(fake, &[("kingdom/Vol 2.cbz", b"two")], merge_quickly);
        t.src
            .set(|s| put_series(s, "kingdom", vec![("Vol 2", queued(None))]));
        t.connect();
        wait_until("the file in kingdom/", || t.file("kingdom").is_some());
        t.fake
            .reader_put(&format!("{FOLDER}/kingdom/Vol 2.mokuro"), b"{}");
        t.src.set(|s| put_series(s, "kingdom", vec![]));
        wait_until("Vol 2 done", || {
            t.file("kingdom")
                .is_some_and(|k| k["done"].get("Vol 2").is_some())
        });
        t.idle();
        t.an_older_kingdom_arrives();
        t.src
            .set(|s| put_series(s, "Kingdom", vec![("Vol 1", queued(None))]));
        wait_until("the file in Kingdom/", || t.file("Kingdom").is_some());
        t.idle();
        assert!(t.file("kingdom").is_some(), "{name}: a file in each");
        t
    }

    fn an_older_kingdom_arrives(&self) {
        let dir = self.fake.reader_mkdir(&format!("{FOLDER}/Kingdom"));
        let old = bunko_remote::fake::EPOCH_MS - 1_000_000;
        self.fake.set_times(&dir.pid, old, old);
        self.fake
            .reader_put(&format!("{FOLDER}/Kingdom/Vol 1.cbz"), b"one");
        self.s().feed().poll_now();
        wait_until("both spellings in the index", || {
            fs::is_file(self.abs("Kingdom/Vol 1.cbz")) && fs::is_file(self.abs("kingdom/Vol 2.cbz"))
        });
    }

    /// The names in the library folder `dir`.
    fn names(&self, dir: &str) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(self.abs(dir))
            .unwrap()
            .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// `Kingdom/` is the only spelling and has `files`; there is nothing to decide.
    fn assert_merged(&self, name: &str, files: &[&str]) {
        wait_until(&format!("{name}: kingdom/ gone"), || {
            self.fake.node_at(&format!("{FOLDER}/kingdom")).is_none()
                && !fs::exists(self.abs("kingdom"))
                && !self.s().merge_busy(&self.abs("Kingdom"))
        });
        assert_eq!(self.names("Kingdom"), files, "{name}");
        assert!(
            self.s().conflicts().is_empty(),
            "{name}: {:?}",
            self.s().conflicts()
        );
    }
}

/// The queue file of a series follows the spelling that wins, so each spelling can hold
/// one by the time they merge: the losing one goes, and what it said is in the other.
#[test]
fn a_queue_file_in_each_spelling_ends_as_one() {
    for (name, fake) in two_spellings() {
        let t = T::a_file_in_each_spelling(fake, name);
        t.s().set_case_merge_policy(Arc::new(Merging));
        t.assert_merged(name, &[FILE, "Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"]);
        let k = t.file("Kingdom").unwrap();
        assert!(k["vols"].get("Vol 1").is_some(), "{name}: {k}");
        assert!(k["done"].get("Vol 2").is_some(), "{name}: {k}");
        // The sink knows the file as its own: it has nothing to write again.
        quiet(&t, Duration::from_millis(600));
    }
}

/// The same when Bunko starts again before the merge.
#[test]
fn a_queue_file_in_each_spelling_ends_as_one_after_a_restart() {
    for (name, fake) in two_spellings() {
        let mut t = T::a_file_in_each_spelling(fake, name);
        t.stop();
        t.start();
        t.connect();
        t.s().set_case_merge_policy(Arc::new(Merging));
        t.assert_merged(name, &[FILE, "Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"]);
        // Then the sink writes on in it.
        t.src.set(|s| {
            let vols = vec![("Vol 1", queued(None)), ("Vol 3", queued(None))];
            put_series(s, "Kingdom", vols)
        });
        wait_until(&format!("{name}: Vol 3 in the file"), || {
            t.file("Kingdom")
                .is_some_and(|k| k["vols"].get("Vol 3").is_some())
        });
        t.idle();
        let k = t.file("Kingdom").unwrap();
        assert!(k["done"].get("Vol 2").is_some(), "{name}: {k}");
        t.assert_merged(name, &[FILE, "Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"]);
    }
}

/// The losing spelling has the only queue file: it moves in and stays the sink's own.
#[test]
fn the_only_queue_file_moves_in_with_the_volumes() {
    for (name, fake) in two_spellings() {
        let t = T::new(fake, &[("kingdom/Vol 2.cbz", b"two")], merge_quickly);
        t.src
            .set(|s| put_series(s, "kingdom", vec![("Vol 2", queued(None))]));
        t.connect();
        wait_until("the file in kingdom/", || t.file("kingdom").is_some());
        t.idle();
        let n = t.uploads();
        t.an_older_kingdom_arrives();
        t.s().set_case_merge_policy(Arc::new(Merging));
        t.assert_merged(name, &[FILE, "Vol 1.cbz", "Vol 2.cbz"]);
        let k = t.file("Kingdom").unwrap();
        assert!(k["vols"].get("Vol 2").is_some(), "{name}: {k}");
        quiet(&t, Duration::from_millis(600));
        assert_eq!(t.uploads(), n, "{name}: written again");
    }
}

/// Somebody renames `Kingdom 1/` to `kingdom/`, beside `Kingdom/`, while the sink holds
/// what it wrote for both: a list of the volumes of `Kingdom 1/` does not take the place
/// of the one that is about `Kingdom/`, however new it is.
#[test]
fn a_series_renamed_by_hand_into_another_ones_spelling_does_not_bring_its_list() {
    for (name, fake) in two_spellings() {
        let t = T::new(
            fake,
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("Kingdom 1/Vol 2.cbz", b"two"),
            ],
            merge_quickly,
        );
        t.src
            .set(|s| put_series(s, "Kingdom", vec![("Vol 1", queued(None))]));
        t.connect();
        wait_until("the file in Kingdom/", || t.file("Kingdom").is_some());
        t.idle();
        t.src
            .set(|s| put_series(s, "Kingdom 1", vec![("Vol 2", queued(None))]));
        wait_until("the file in Kingdom 1/", || t.file("Kingdom 1").is_some());
        t.idle();
        // The scheduler has not looked at the library since: it still says what it said.
        t.src.hold.store(true, Ordering::Release);
        t.fake
            .reader_rename(&format!("{FOLDER}/Kingdom 1"), &format!("{FOLDER}/kingdom"));
        t.s().feed().poll_now();
        t.s().set_case_merge_policy(Arc::new(Merging));
        t.assert_merged(name, &[FILE, "Vol 1.cbz", "Vol 2.cbz"]);
        let k = t.file("Kingdom").unwrap();
        assert!(k["vols"].get("Vol 1").is_some(), "{name}: {k}");
        // Then it finds the volume there, and the file names both.
        t.src.set(|s| {
            put_series(s, "Kingdom 1", vec![]);
            put_series(
                s,
                "Kingdom",
                vec![("Vol 1", queued(None)), ("Vol 2", queued(None))],
            );
        });
        t.src.hold.store(false, Ordering::Release);
        wait_until("both volumes in the file", || {
            t.file("Kingdom")
                .is_some_and(|k| k["vols"].as_object().unwrap().len() == 2)
        });
        t.idle();
        assert!(t.s().conflicts().is_empty(), "{name}");
    }
}

/// Somebody corrects the spelling of a series' folder by hand: the file goes along, and is
/// written on where it is now.
#[test]
fn a_folder_respelled_by_hand_keeps_one_queue_file() {
    for (name, fake) in two_spellings() {
        let t = T::new(fake, &[("kingdom/Vol 1.cbz", b"one")], merge_quickly);
        t.src
            .set(|s| put_series(s, "kingdom", vec![("Vol 1", queued(None))]));
        t.connect();
        t.s().set_case_merge_policy(Arc::new(Merging));
        wait_until("the file in kingdom/", || t.file("kingdom").is_some());
        t.idle();
        t.fake
            .reader_rename(&format!("{FOLDER}/kingdom"), &format!("{FOLDER}/Kingdom"));
        t.s().feed().poll_now();
        t.src.set(|s| {
            put_series(
                s,
                "Kingdom",
                vec![("Vol 1", queued(None)), ("Vol 2", queued(None))],
            )
        });
        wait_until("Vol 2 in the file", || {
            t.file("Kingdom")
                .is_some_and(|k| k["vols"].get("Vol 2").is_some())
        });
        t.idle();
        t.assert_merged(name, &[FILE, "Vol 1.cbz"]);
    }
}
