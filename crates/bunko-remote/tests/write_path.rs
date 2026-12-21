//! The RemoteStore write path (plan M2 task 5; spec §3.4, §5.7, §5.8, §5.10; D6, D16,
//! D20, D21, D22): FakeBackend, real temp dirs, real time, driven through
//! `bunko_store::fs` from std threads.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::status::{LeaseEvent, MARKER_NAME, Marker, MarkerState};
use bunko_remote::{BErr, Backend, CloudHooks, RemoteStore, RemoteStoreConfig, SubmissionResult};
use bunko_store::{
    Durability, Health, LibraryStore, Mode, MountGuard, Origin, WatchEvent, WriteIntent, fs,
};
use parking_lot::Mutex;
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(20);

type Store = RemoteStore<FakeBackend>;

struct T {
    tmp: TempDir,
    root: PathBuf,
    fake: Arc<FakeBackend>,
    store: Option<Arc<Store>>,
    mount: Option<MountGuard>,
    open: Arc<AtomicBool>,
    events: Arc<Mutex<Vec<WatchEvent>>>,
    hooks: Arc<Rec>,
    tune: fn(&mut RemoteStoreConfig),
}

#[derive(Default)]
struct Rec {
    discarded: Mutex<Vec<PathBuf>>,
    submissions: Mutex<Vec<(PathBuf, Vec<u8>)>>,
    moved: Mutex<Vec<(PathBuf, PathBuf)>>,
    removed: Mutex<Vec<PathBuf>>,
    /// OCR results the store gave up on, and why.
    failed: Mutex<Vec<(PathBuf, String)>>,
}

impl CloudHooks for Rec {
    fn moved(&self, from: &Path, to: &Path, _is_dir: bool) {
        self.moved
            .lock()
            .push((from.to_path_buf(), to.to_path_buf()));
    }
    fn removed(&self, path: &Path, _is_dir: bool) {
        self.removed.lock().push(path.to_path_buf());
    }
    fn sidecar_overwritten(&self, _path: &Path) {}
    fn series_submission(&self, dir: &Path, bytes: &[u8]) -> SubmissionResult {
        self.submissions
            .lock()
            .push((dir.to_path_buf(), bytes.to_vec()));
        SubmissionResult::Applied
    }
    fn ocr_discarded(&self, path: &Path) {
        self.discarded.lock().push(path.to_path_buf());
    }
    fn ocr_failed(&self, path: &Path, reason: &str) {
        self.failed
            .lock()
            .push((path.to_path_buf(), reason.to_string()));
    }
}

fn no_tune(_: &mut RemoteStoreConfig) {}

/// An OCR result is dropped at once when its archive is gone.
fn no_grace(c: &mut RemoteStoreConfig) {
    c.orphaned_after = Duration::ZERO;
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl T {
    fn new(fake: FakeBackend, files: &[(&str, &[u8])]) -> T {
        T::with(fake, files, no_tune)
    }

    fn with(fake: FakeBackend, files: &[(&str, &[u8])], tune: fn(&mut RemoteStoreConfig)) -> T {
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
        let mut t = T {
            tmp,
            root,
            fake: Arc::new(fake),
            store: None,
            mount: None,
            open: Arc::new(AtomicBool::new(true)),
            events: Arc::default(),
            hooks: Arc::default(),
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
        (self.tune)(&mut cfg);
        cfg
    }

    /// Open (or reopen, after [`T::stop`]) the store on the same dir and provider.
    fn start(&mut self) {
        let store = RemoteStore::open_shared(self.cfg(), self.fake.clone()).unwrap();
        let open = self.open.clone();
        store.set_lease_gate(Arc::new(move || open.load(Ordering::Acquire)));
        store.set_hooks(self.hooks.clone());
        let ev = self.events.clone();
        std::mem::forget(
            store
                .watch(Arc::new(move |e: WatchEvent| ev.lock().push(e)))
                .unwrap(),
        );
        self.mount = Some(bunko_store::mount(store.clone() as Arc<dyn LibraryStore>));
        self.store = Some(store);
    }

    fn wait_steady(&self) {
        assert!(self.s().wait_steady(WAIT), "{:?}", self.s().engine_state());
        // Steady is announced before the first steady poll, which brings what the
        // provider changed during the first sync. Applied after a test's own write,
        // that page would put the entry back as it was before the write.
        self.settle_feed();
    }

    /// The poll that is running, if one is, has been applied. A poll starts only
    /// after the one before it ended, so two more are asked for: the first may be
    /// the running one, the second then starts after it.
    fn settle_feed(&self) {
        for _ in 0..2 {
            let n = self.fake.calls(FakeOp::Changes);
            self.s().feed().poll_now();
            wait_until("a feed poll", || self.fake.calls(FakeOp::Changes) > n);
        }
    }

    /// Simulate a crash: the store goes away without any further writes.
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

    fn gate(&self, open: bool) {
        self.open.store(open, Ordering::Release);
    }

    /// The store's worker came round twice more: once at least with all that is there now.
    fn rounds(&self) {
        let n = self.s().housekeeping().0;
        wait_until("the worker's rounds", || self.s().housekeeping().0 > n + 2);
    }

    /// The store looked at its rows twice more, start to end ([`prune_often`]).
    fn row_looks(&self) {
        let n = self.s().housekeeping().1;
        wait_until("looks at the rows", || self.s().housekeeping().1 > n + 2);
    }

    fn idle(&self) {
        assert!(self.s().wait_outbox_idle(WAIT), "{:?}", self.s().outbox());
    }

    /// One more feed cycle, delivered: a poll that starts now has been applied and
    /// its state published (the poll asked for after it has started), and its events
    /// have had time to reach the store-events thread.
    fn sync_feed(&self) {
        self.settle_feed();
        std::thread::sleep(Duration::from_millis(100));
    }

    /// A local file outside the library with `bytes`.
    fn local(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.tmp.path().join(format!("local-{name}"));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn publish(&self, rel: &str, bytes: &[u8], w: WriteIntent) -> bunko_store::Published {
        let src = self.local(&rel.replace('/', "_"), bytes);
        fs::publish(&src, self.abs(rel), &w).unwrap()
    }

    /// Every live node named `name` under the folder `dir` (relative to the root).
    fn remote_named(&self, dir: &str, name: &str) -> Vec<bunko_remote::RNode> {
        let parent = self.fake.node_at(&format!("{FOLDER}/{dir}")).unwrap().pid;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(self.fake.find_named(&parent, name)).unwrap().0
    }

    fn remote_bytes(&self, rel: &str) -> Option<Vec<u8>> {
        let n = self.fake.node_at(&format!("{FOLDER}/{rel}"))?;
        self.fake.content(&n.pid)
    }

    fn events(&self) -> Vec<WatchEvent> {
        // Events arrive on the store-events thread.
        std::thread::sleep(Duration::from_millis(50));
        std::mem::take(&mut *self.events.lock())
    }
}

fn deferred(origin: Origin, mode: Mode) -> WriteIntent {
    WriteIntent::new(mode, origin, Durability::Deferred)
}

fn ocr() -> Origin {
    Origin::Ocr { claim: "c1".into() }
}

fn added(p: PathBuf) -> WatchEvent {
    WatchEvent::Added {
        path: p,
        is_dir: false,
    }
}

fn version(m: &bunko_store::Meta) -> String {
    m.version()
        .map(|v| v.as_str().to_string())
        .unwrap_or_default()
}

// ---- Sync vs Deferred (D6, D21) -------------------------------------------------

#[test]
fn a_sync_publish_is_invisible_until_committed() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/a.mokuro", b"old")]);
    t.wait_steady();
    t.events();
    t.fake.set_latency(Duration::from_millis(300));
    let (src_new, src_rep) = (t.local("n", b"new file"), t.local("r", b"replaced"));
    let (dn, dr) = (t.abs("S/b.mokuro"), t.abs("S/a.mokuro"));
    let w = std::thread::spawn(move || {
        fs::rename(&src_new, &dn).unwrap();
        fs::rename(&src_rep, &dr).unwrap();
    });
    std::thread::sleep(Duration::from_millis(150));
    // In flight: other readers see the old state.
    assert!(!fs::exists(t.abs("S/b.mokuro")));
    assert_eq!(fs::read(t.abs("S/a.mokuro")).unwrap(), b"old");
    w.join().unwrap();
    t.fake.set_latency(Duration::ZERO);
    let m = fs::metadata(t.abs("S/b.mokuro")).unwrap();
    assert!(m.own() && m.len() == 8);
    let node = t.fake.node_at(&format!("{FOLDER}/S/b.mokuro")).unwrap();
    assert_eq!(version(&m), node.cver);
    assert_eq!(fs::read(t.abs("S/a.mokuro")).unwrap(), b"replaced");
    assert!(fs::metadata(t.abs("S/a.mokuro")).unwrap().own());
    assert_eq!(t.remote_bytes("S/a.mokuro").unwrap(), b"replaced");
    // One event each, at COMMITTED; the feed's echo adds none.
    assert_eq!(
        t.events(),
        vec![added(t.abs("S/b.mokuro")), added(t.abs("S/a.mokuro"))]
    );
    t.sync_feed();
    assert_eq!(t.events(), vec![]);
    assert!(t.s().outbox().is_empty() || t.s().outbox().iter().all(|o| o.state == "COMMITTED"));
}

#[test]
fn a_deferred_publish_is_visible_at_once_with_own() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    t.events();
    t.gate(false);
    let p = t.publish(
        "S/v.mokuro",
        b"{\"ocr\":1}",
        deferred(ocr(), Mode::CreateNew),
    );
    assert!(p.op.is_some());
    let m = fs::metadata(t.abs("S/v.mokuro")).unwrap();
    assert!(m.own() && m.is_file() && m.len() == 9);
    assert!(version(&m).starts_with("pending:"));
    assert_eq!(fs::read(t.abs("S/v.mokuro")).unwrap(), b"{\"ocr\":1}");
    assert_eq!(
        t.s().content_sha256(&t.abs("S/v.mokuro")).unwrap(),
        p.sha256
    );
    let names: Vec<String> = fs::read_dir(t.abs("S"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["v.mokuro"]);
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    assert_eq!(t.events(), vec![added(t.abs("S/v.mokuro"))]);
    // The publish returns at STAGED; the worker marks the op HELD when it next
    // looks (it may not have yet under load). It never leaves while the gate is shut.
    wait_until("the worker holds it", || {
        t.s().outbox()[0].state != "STAGED"
    });
    assert_eq!(t.s().outbox()[0].state, "HELD");
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    t.gate(true);
    t.idle();
    assert_eq!(t.remote_bytes("S/v.mokuro").unwrap(), b"{\"ocr\":1}");
    let m = fs::metadata(t.abs("S/v.mokuro")).unwrap();
    let node = t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).unwrap();
    assert!(m.own());
    assert_eq!(version(&m), node.cver);
    // D21: the mtime changed at COMMITTED, so the event repeats.
    assert_eq!(t.events(), vec![added(t.abs("S/v.mokuro"))]);
    // The committed bytes are in the blob cache: reading costs nothing.
    t.fake.reset_calls();
    assert_eq!(fs::read(t.abs("S/v.mokuro")).unwrap(), b"{\"ocr\":1}");
    assert_eq!(t.fake.calls(FakeOp::Read), 0);
}

#[test]
fn deferred_publish_survives_outage_and_restart() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    // The outage starts at the op's own first call (its preflight or upload) and
    // lasts until the test ends it, past the restart: a timed throttle set up front
    // could be met first by a feed poll, whose Retry-After pauses every class (the
    // governor), so the op's first call came after the outage and never failed.
    // Every call inside it answers Retry-After 300 ms, which the store honours.
    let outage = Arc::new(AtomicBool::new(false));
    let (o2, fake) = (outage.clone(), Arc::downgrade(&t.fake));
    let armed = Arc::new(AtomicBool::new(false));
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if matches!(op, FakeOp::FindNamed | FakeOp::Upload) && !armed.swap(true, Ordering::AcqRel) {
            o2.store(true, Ordering::Release);
        }
        if o2.load(Ordering::Acquire)
            && let Some(f) = fake.upgrade()
        {
            f.throttle_for(Duration::from_millis(300));
        }
    })));
    t.publish("S/v.mokuro", b"result", deferred(ocr(), Mode::CreateNew));
    wait_until("an attempt", || {
        t.s()
            .outbox()
            .first()
            .is_some_and(|o| o.last_error.is_some())
    });
    assert!(fs::exists(t.abs("S/v.mokuro")));
    t.stop();
    t.start();
    // Still pending (and visible) after the restart, while the outage lasts.
    assert!(fs::metadata(t.abs("S/v.mokuro")).unwrap().own());
    assert_eq!(t.s().outbox().len(), 1);
    assert!(t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).is_none());
    outage.store(false, Ordering::Release);
    t.idle();
    assert_eq!(t.remote_named("S", "v.mokuro").len(), 1);
    assert_eq!(t.remote_bytes("S/v.mokuro").unwrap(), b"result");
}

// ---- crash points (§5.10) ---------------------------------------------------------

#[test]
fn crash_at_each_state_yields_one_copy() {
    for point in [
        "STAGED",
        "HELD",
        "PREFLIGHT",
        "UPLOADING",
        "uploaded",
        "COMMITTED",
    ] {
        let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
        t.wait_steady();
        if point == "HELD" {
            t.gate(false);
        }
        let p = point.to_string();
        t.s().set_failpoint(Some(Arc::new(move |at: &str| at == p)));
        let src = t.local("v", b"ocr result");
        let r = fs::publish(&src, t.abs("S/v.mokuro"), &deferred(ocr(), Mode::CreateNew));
        // A stop at STAGED is publish's own: it fails. Every later point is the
        // worker's, which may reach it (and stop the store) before publish has made
        // its own STAGED check: publish then answers for the stopped store, so its
        // result says nothing there. A real crash returns nothing at all.
        if point == "STAGED" {
            assert!(r.is_err(), "{point}");
        }
        wait_until(point, || t.s().crashed());
        t.stop();
        t.gate(true);
        t.start();
        t.wait_steady();
        t.idle();
        let copies = t.remote_named("S", "v.mokuro");
        assert_eq!(copies.len(), 1, "{point}: {copies:?}");
        assert_eq!(t.fake.content(&copies[0].pid).unwrap(), b"ocr result");
        let m = fs::metadata(t.abs("S/v.mokuro")).unwrap();
        assert!(m.own(), "{point}");
        assert_eq!(version(&m), copies[0].cver, "{point}");
    }
}

#[test]
fn an_interrupted_sync_write_is_reconciled_never_duplicated() {
    for point in ["STAGED", "UPLOADING", "uploaded"] {
        let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
        t.wait_steady();
        let p = point.to_string();
        t.s().set_failpoint(Some(Arc::new(move |at: &str| at == p)));
        let src = t.local("v", b"reader upload");
        assert!(fs::rename(&src, t.abs("S/v.cbz")).is_err());
        t.stop();
        t.start();
        t.wait_steady();
        t.idle();
        let copies = t.remote_named("S", "v.cbz");
        // Before the upload: discarded (the client retries). After: indexed once.
        let want = usize::from(point == "uploaded");
        assert_eq!(copies.len(), want, "{point}");
        assert_eq!(fs::exists(t.abs("S/v.cbz")), want == 1, "{point}");
        assert!(t.s().outbox().is_empty(), "{point}: {:?}", t.s().outbox());
    }
}

// ---- preflight rules ---------------------------------------------------------------

#[test]
fn replay_never_recreates_a_missing_parent() {
    let t = T::with(FakeBackend::drive_like(), &[("S/a.cbz", b"zip")], no_grace);
    t.wait_steady();
    t.gate(false);
    t.publish("S/a.mokuro", b"sidecar", deferred(ocr(), Mode::CreateNew));
    t.fake.reader_delete(&format!("{FOLDER}/S"));
    t.sync_feed();
    assert!(!fs::exists(t.abs("S")));
    t.gate(true);
    t.idle();
    assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none());
    assert_eq!(t.fake.calls(FakeOp::Mkdir), 0);
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    // The volume went too: its result is worth nothing, and no loss.
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    assert!(t.s().conflicts().is_empty() && t.hooks.failed.lock().is_empty());
    assert!(!fs::exists(t.abs("S/a.mokuro")));
}

#[test]
fn coalescing_keeps_only_the_newest_series_json() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    t.gate(false);
    for v in ["{\"v\":1}", "{\"v\":2}", "{\"v\":3}"] {
        t.publish(
            "S/series.json",
            v.as_bytes(),
            deferred(Origin::Compiler, Mode::Replace { base: None }),
        );
    }
    assert_eq!(t.s().outbox().len(), 1);
    assert_eq!(fs::read(t.abs("S/series.json")).unwrap(), b"{\"v\":3}");
    t.gate(true);
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 1);
    assert_eq!(t.remote_bytes("S/series.json").unwrap(), b"{\"v\":3}");
    // A later compile based on the pending version replaces Bunko's own version.
    let base = version(&fs::metadata(t.abs("S/series.json")).unwrap());
    t.publish(
        "S/series.json",
        b"{\"v\":4}",
        deferred(
            Origin::Compiler,
            Mode::Replace {
                base: Some(bunko_store::Version::new(base)),
            },
        ),
    );
    t.idle();
    assert_eq!(t.remote_named("S", "series.json").len(), 1);
    assert_eq!(t.remote_bytes("S/series.json").unwrap(), b"{\"v\":4}");
}

#[test]
fn a_replacing_write_never_strands_the_op_the_worker_took() {
    // The queue file and series.json are rewritten while the worker sends the
    // previous version, and the gate opens and shuts under them (the lease). The
    // op being sent must not lose its staged bytes to the newer write.
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let stop = Arc::new(AtomicBool::new(false));
    let flapper = {
        let (open, stop) = (t.open.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0u32;
            while !stop.load(Ordering::Acquire) {
                open.store(!i.is_multiple_of(3), Ordering::Release);
                i += 1;
                std::thread::sleep(Duration::from_micros(300));
            }
        })
    };
    let mut last = Vec::new();
    for i in 0..1500 {
        last = format!("{{\"v\":{i}}}").into_bytes();
        t.publish(
            "S/series.json",
            &last,
            deferred(Origin::Compiler, Mode::Replace { base: None }),
        );
    }
    stop.store(true, Ordering::Release);
    flapper.join().unwrap();
    t.gate(true);
    t.idle();
    let stranded: Vec<_> = t
        .s()
        .outbox()
        .into_iter()
        .filter(|o| o.state != "COMMITTED" && o.state != "CONFIRMED")
        .collect();
    assert!(stranded.is_empty(), "{stranded:?}");
    assert_eq!(t.remote_bytes("S/series.json").unwrap(), last);
}

#[test]
fn d22_metadata_leaves_after_the_sidecars_it_describes() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    let replace = Mode::Replace { base: None };
    t.publish(
        "catalog.json",
        b"{}",
        deferred(Origin::Compiler, replace.clone()),
    );
    t.publish("S/series.json", b"{}", deferred(Origin::Compiler, replace));
    t.publish("S/v.mokuro", b"{}", deferred(ocr(), Mode::CreateNew));
    t.gate(true);
    t.idle();
    assert_eq!(
        t.fake.upload_log(),
        ["v.mokuro", "series.json", "catalog.json"]
    );
}

#[test]
fn ocr_create_new_over_a_foreign_sidecar_is_discarded() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    t.publish("S/v.mokuro", b"ours", deferred(ocr(), Mode::CreateNew));
    // The reader uploads its own sidecar before ours leaves.
    t.fake
        .reader_put(&format!("{FOLDER}/S/v.mokuro"), b"theirs");
    t.gate(true);
    t.idle();
    assert_eq!(*t.hooks.discarded.lock(), vec![t.abs("S/v.mokuro")]);
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    let copies = t.remote_named("S", "v.mokuro");
    assert_eq!(copies.len(), 1);
    assert_eq!(t.fake.content(&copies[0].pid).unwrap(), b"theirs");
    // No `_n` orphan anywhere.
    t.sync_feed();
    let names: Vec<String> = fs::read_dir(t.abs("S"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, ["v.cbz", "v.mokuro"]);
    assert_eq!(fs::read(t.abs("S/v.mokuro")).unwrap(), b"theirs");
    // Known to the index already: discarded at once, nothing queued.
    t.hooks.discarded.lock().clear();
    let p = t.publish(
        "S/v.mokuro",
        b"ours again",
        deferred(ocr(), Mode::CreateNew),
    );
    assert_eq!(p.op, None);
    assert_eq!(*t.hooks.discarded.lock(), vec![t.abs("S/v.mokuro")]);
    assert!(t.s().outbox().iter().all(|o| o.state != "STAGED"));
    assert!(
        t.s()
            .conflicts()
            .iter()
            .all(|(k, p, _)| k == "discarded" && p == "S/v.mokuro")
    );
}

#[test]
fn a_compiler_conflict_on_series_json_becomes_a_submission() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("S/series.json", b"{\"r\":0}")],
    );
    t.wait_steady();
    // Bunko's own version first.
    t.publish(
        "S/series.json",
        b"{\"b\":1}",
        deferred(Origin::Compiler, Mode::Replace { base: None }),
    );
    t.idle();
    let base = version(&fs::metadata(t.abs("S/series.json")).unwrap());
    t.gate(false);
    t.publish(
        "S/series.json",
        b"{\"b\":2}",
        deferred(
            Origin::Compiler,
            Mode::Replace {
                base: Some(bunko_store::Version::new(base)),
            },
        ),
    );
    // The reader rewrites it between our base and our upload.
    t.fake
        .reader_put(&format!("{FOLDER}/S/series.json"), b"{\"reader\":true}");
    t.gate(true);
    t.idle();
    assert_eq!(
        t.remote_bytes("S/series.json").unwrap(),
        b"{\"reader\":true}"
    );
    // The first adoption applied the reader's first version; the conflict, its second.
    let subs = t.hooks.submissions.lock().clone();
    assert_eq!(
        subs,
        vec![
            (t.abs("S"), b"{\"r\":0}".to_vec()),
            (t.abs("S"), b"{\"reader\":true}".to_vec())
        ]
    );
    let rows = t.s().submissions();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.2 == "applied"), "{rows:?}");
}

// ---- deletes, moves, folders ---------------------------------------------------------

/// Two copies of `S/V.cbz` on a Drive-like provider: `older` written first.
fn duplicate_volume() -> (FakeBackend, String, String) {
    let fake = FakeBackend::drive_like();
    let s = fake.reader_mkdir(&format!("{FOLDER}/S"));
    let older = fake.reader_put(&format!("{FOLDER}/S/V.cbz"), b"older").pid;
    let newer = fake.reader_put_in(&s.pid, "V.cbz", b"newer").pid;
    (fake, older, newer)
}

fn removed_at(ev: &[WatchEvent], p: &Path) -> bool {
    ev.iter()
        .any(|e| matches!(e, WatchEvent::Removed { path, .. } if path == p))
}

#[test]
fn trashing_one_copy_of_a_duplicate_never_announces_the_path_gone() {
    let (fake, _older, newer) = duplicate_volume();
    let t = T::new(fake, &[]);
    t.wait_steady();
    assert_eq!(fs::read(t.abs("S/V.cbz")).unwrap(), b"newer");
    t.events();
    // Bunko deletes what the path shows; the other copy takes its place.
    fs::remove_file(t.abs("S/V.cbz")).unwrap();
    assert_eq!(t.fake.trashed_log(), vec![newer]);
    let ev = t.events();
    assert!(!removed_at(&ev, &t.abs("S/V.cbz")), "{ev:?}");
    assert_eq!(ev, vec![added(t.abs("S/V.cbz"))], "a content change");
    assert_eq!(fs::read(t.abs("S/V.cbz")).unwrap(), b"older");
    t.sync_feed();
    assert!(!removed_at(&t.events(), &t.abs("S/V.cbz")));
    assert_eq!(fs::read(t.abs("S/V.cbz")).unwrap(), b"older");
}

#[test]
fn trashing_a_shadowed_duplicate_announces_nothing() {
    let (fake, _older, newer) = duplicate_volume();
    let mut t = T::new(fake, &[]);
    t.wait_steady();
    // The trash reaches the provider, then the store stops before its COMMITTED.
    t.s()
        .set_failpoint(Some(Arc::new(|at: &str| at == "uploaded")));
    assert!(fs::remove_file(t.abs("S/V.cbz")).is_err());
    assert_eq!(t.fake.trashed_log(), vec![newer.clone()]);
    t.stop();
    // Meanwhile the reader writes the other copy: it is the newest write, so the
    // trashed node is only a shadowed duplicate when the commit replays.
    t.fake
        .reader_put(&format!("{FOLDER}/S/V.cbz"), b"older, edited");
    t.events();
    t.start();
    t.wait_steady();
    t.idle();
    t.sync_feed();
    let ev = t.events();
    assert!(!removed_at(&ev, &t.abs("S/V.cbz")), "{ev:?}");
    assert_eq!(fs::read(t.abs("S/V.cbz")).unwrap(), b"older, edited");
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
}

#[test]
fn delete_trashes_foreign_files_and_deletes_own_ones() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("S/foreign.mokuro", b"f"), ("T/x.webp", b"x")],
    );
    t.wait_steady();
    fs::write(t.abs("S/own.json"), b"mine").unwrap();
    let foreign = t
        .fake
        .node_at(&format!("{FOLDER}/S/foreign.mokuro"))
        .unwrap()
        .pid;
    let own = t.fake.node_at(&format!("{FOLDER}/S/own.json")).unwrap().pid;
    t.events();
    fs::remove_file(t.abs("S/foreign.mokuro")).unwrap();
    fs::remove_file(t.abs("S/own.json")).unwrap();
    assert_eq!(t.fake.trashed_log(), vec![foreign]);
    assert_eq!(t.fake.deleted_log(), vec![own]);
    assert!(!fs::exists(t.abs("S/foreign.mokuro")) && !fs::exists(t.abs("S/own.json")));
    let tdir = t.fake.node_at(&format!("{FOLDER}/T")).unwrap().pid;
    assert_eq!(
        fs::remove_dir(t.abs("T")).unwrap_err().kind(),
        std::io::ErrorKind::DirectoryNotEmpty
    );
    fs::remove_dir_all(t.abs("T")).unwrap();
    assert_eq!(t.fake.trashed_log().last(), Some(&tdir));
    assert!(!fs::exists(t.abs("T/x.webp")));
    let ev = t.events();
    assert!(ev.contains(&WatchEvent::Removed {
        path: t.abs("S/foreign.mokuro"),
        is_dir: false
    }));
    assert!(ev.contains(&WatchEvent::Removed {
        path: t.abs("T"),
        is_dir: true
    }));
    // The echoes are Bunko's own: nothing more, no hooks.
    t.sync_feed();
    assert_eq!(t.events(), vec![]);
}

#[test]
fn rename_moves_by_id_including_case_only_renames() {
    for mk in [FakeBackend::drive_like, FakeBackend::onedrive_like] {
        let t = T::new(
            mk(),
            &[("S/a.mokuro", b"a"), ("S/v.cbz", b"zip"), ("U/", b"")],
        );
        t.wait_steady();
        let pid = t.fake.node_at(&format!("{FOLDER}/S/a.mokuro")).unwrap().pid;
        t.fake.reset_calls();
        fs::rename(t.abs("S/a.mokuro"), t.abs("S/b.mokuro")).unwrap();
        fs::rename(t.abs("S/b.mokuro"), t.abs("S/B.mokuro")).unwrap();
        assert_eq!(t.fake.calls(FakeOp::Update), 2);
        assert_eq!(t.fake.calls(FakeOp::Upload), 0);
        assert_eq!(
            t.fake.node_at(&format!("{FOLDER}/S/B.mokuro")).unwrap().pid,
            pid
        );
        assert!(!fs::exists(t.abs("S/a.mokuro")) && !fs::exists(t.abs("S/b.mokuro")));
        assert_eq!(fs::read(t.abs("S/B.mokuro")).unwrap(), b"a");
        // Between names only the wider filename fold joins, the same: one entry moved.
        fs::rename(t.abs("S/B.mokuro"), t.abs("S/STRASSE.mokuro")).unwrap();
        fs::rename(t.abs("S/STRASSE.mokuro"), t.abs("S/Stra\u{df}e.mokuro")).unwrap();
        fs::rename(
            t.abs("S/Stra\u{df}e.mokuro"),
            t.abs("S/Stra\u{df}e\u{200B}.mokuro"),
        )
        .unwrap();
        fs::rename(t.abs("S/Stra\u{df}e\u{200B}.mokuro"), t.abs("S/B.mokuro")).unwrap();
        assert_eq!(t.fake.calls(FakeOp::Upload), 0);
        assert_eq!(
            t.fake.node_at(&format!("{FOLDER}/S/B.mokuro")).unwrap().pid,
            pid
        );
        assert_eq!(fs::read(t.abs("S/B.mokuro")).unwrap(), b"a");
        // A folder moves with its contents.
        fs::rename(t.abs("S"), t.abs("U/S2")).unwrap();
        assert_eq!(fs::read(t.abs("U/S2/v.cbz")).unwrap(), b"zip");
        assert!(!fs::exists(t.abs("S")));
        // The echo of Bunko's own move runs nothing and changes nothing.
        t.events();
        t.sync_feed();
        assert_eq!(t.events(), vec![]);
        assert_eq!(fs::read(t.abs("U/S2/B.mokuro")).unwrap(), b"a");
    }
}

/// Holds every upload at its start until opened (or dropped, so a failing test never
/// leaves the worker stuck); `entered` hears of each upload that started.
struct UploadGate {
    shut: Arc<(Mutex<bool>, parking_lot::Condvar)>,
    entered: std::sync::mpsc::Receiver<()>,
}

impl UploadGate {
    fn shut(fake: &FakeBackend) -> UploadGate {
        let shut = Arc::new((Mutex::new(true), parking_lot::Condvar::new()));
        let (tx, entered) = std::sync::mpsc::channel();
        let (tx, held) = (Mutex::new(tx), shut.clone());
        fake.set_call_hook(Some(Arc::new(move |op| {
            if op != FakeOp::Upload {
                return;
            }
            let _ = tx.lock().send(());
            let mut shut = held.0.lock();
            while *shut {
                held.1.wait(&mut shut);
            }
        })));
        UploadGate { shut, entered }
    }

    /// The worker has taken an op and its upload has begun: it is on its way.
    fn wait_entered(&self) {
        self.entered.recv_timeout(WAIT).expect("an upload starts");
    }

    fn open(&self) {
        *self.shut.0.lock() = false;
        self.shut.1.notify_all();
    }
}

impl Drop for UploadGate {
    fn drop(&mut self) {
        self.open();
    }
}

/// What a thread doing a move or a delete reached first: the store's `settle`
/// failpoint (it waits for a write on its way), or its own end.
fn first_of_settle_or_done(
    t: &T,
    op: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> (&'static str, std::thread::JoinHandle<std::io::Result<()>>) {
    let (tx, rx) = std::sync::mpsc::channel::<&'static str>();
    let settle = Mutex::new(tx.clone());
    t.s().set_failpoint(Some(Arc::new(move |at: &str| {
        if at == "settle" {
            let _ = settle.lock().send("settle");
        }
        false
    })));
    let worker = std::thread::spawn(move || {
        let r = op();
        let _ = tx.send("done");
        r
    });
    let first = rx.recv_timeout(WAIT).expect("the call settles or ends");
    (first, worker)
}

/// A remove of a file whose Deferred write the worker has on its way (taken, its upload
/// under way) waits for that write and then removes what it left. It used to return at
/// once, leaving the write pending: the file came back when the upload finished (a
/// WebDAV DELETE answered 204 for it), and a cover hook that removed Bunko's cover there
/// to free the name deleted the cover moving in instead.
#[test]
fn removing_a_file_whose_write_is_on_its_way_removes_what_lands() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let gate = UploadGate::shut(&t.fake);
    t.publish(
        "S/v.webp",
        b"a cover",
        deferred(Origin::Thumbs, Mode::CreateNew),
    );
    gate.wait_entered();
    let p = t.abs("S/v.webp");
    let (first, remover) = first_of_settle_or_done(&t, move || fs::remove_file(&p));
    assert_eq!(
        first, "settle",
        "the remove waits for the upload on its way"
    );
    gate.open();
    remover.join().unwrap().unwrap();
    assert!(!fs::exists(t.abs("S/v.webp")));
    t.idle();
    assert!(t.remote_named("S", "v.webp").is_empty());
    assert_eq!(t.fake.upload_log(), ["v.webp"]);
    // Bunko's own version: deleted for good, not trashed.
    assert_eq!(t.fake.deleted_log().len(), 1, "{:?}", t.fake.trashed_log());
}

/// A rename of a file whose Deferred write is on its way waits for it, then moves the
/// node it left by id. It used to move the op instead, too late for the upload, which
/// landed under the old name: a cover moved along with its archive was left beside
/// nothing.
#[test]
fn renaming_a_file_whose_write_is_on_its_way_moves_what_lands() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let gate = UploadGate::shut(&t.fake);
    t.publish(
        "S/v.webp",
        b"a cover",
        deferred(Origin::Thumbs, Mode::CreateNew),
    );
    gate.wait_entered();
    let (from, to) = (t.abs("S/v.webp"), t.abs("S/w.webp"));
    let (first, renamer) = first_of_settle_or_done(&t, move || fs::rename(&from, &to));
    assert_eq!(
        first, "settle",
        "the rename waits for the upload on its way"
    );
    gate.open();
    renamer.join().unwrap().unwrap();
    t.idle();
    let landed = t.remote_named("S", "w.webp");
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(t.remote_named("S", "v.webp").is_empty());
    assert_eq!(t.fake.upload_log(), ["v.webp"], "uploaded once, then moved");
    assert_eq!(fs::read(t.abs("S/w.webp")).unwrap(), b"a cover");
    assert!(!fs::exists(t.abs("S/v.webp")));
}

/// A Deferred write whose preflight failed and that waits to try again has sent
/// nothing: a remove of its file cancels it, as one that never left.
#[test]
fn removing_a_file_whose_write_waits_to_try_again_cancels_it() {
    fn slow_retries(c: &mut RemoteStoreConfig) {
        c.retry_base = Duration::from_secs(600);
    }
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], slow_retries);
    t.wait_steady();
    t.fake.fail_next(
        FakeOp::FindNamed,
        bunko_remote::BErr::Transient("blip".into()),
    );
    t.publish(
        "S/v.webp",
        b"a cover",
        deferred(Origin::Thumbs, Mode::CreateNew),
    );
    wait_until("the preflight failed", || {
        t.s()
            .outbox()
            .first()
            .is_some_and(|o| o.state == "PREFLIGHT" && o.last_error.is_some())
    });
    fs::remove_file(t.abs("S/v.webp")).unwrap();
    assert!(!fs::exists(t.abs("S/v.webp")));
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
}

#[test]
fn a_feed_poll_between_an_own_move_and_its_commit_still_sees_an_echo() {
    // The provider applied the move (or trash) but answers slowly, and a feed poll
    // lands in between (MEGA's push wakes the feed at once): the page waits for the
    // op's COMMITTED rewrite of the ledger and the index, so it is an own echo.
    for mk in [
        FakeBackend::drive_like,
        FakeBackend::mega_like,
        FakeBackend::webdav_cas,
    ] {
        let t = T::new(mk(), &[("S/a.mokuro", b"a"), ("S/x.json", b"x")]);
        t.wait_steady();
        let fake = Arc::downgrade(&t.fake);
        let store = Arc::downgrade(t.s());
        let raced = Arc::new(AtomicUsize::new(0));
        let r2 = raced.clone();
        // The feed's poll count as each call starts: a poll after that (which the
        // push may start even before the after-hook runs) can show the change.
        let polls = Arc::new(AtomicUsize::new(0));
        let (p1, f1) = (polls.clone(), fake.clone());
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if matches!(op, FakeOp::Update | FakeOp::Trash)
                && let Some(fake) = f1.upgrade()
            {
                p1.store(fake.calls(FakeOp::Changes), Ordering::SeqCst);
            }
        })));
        t.fake.set_after_hook(Some(Arc::new(move |op| {
            if !matches!(op, FakeOp::Update | FakeOp::Trash) {
                return;
            }
            let (Some(fake), Some(store)) = (fake.upgrade(), store.upgrade()) else {
                return;
            };
            let n = polls.load(Ordering::SeqCst);
            store.feed().poll_now();
            // A poll that started before this call may be waiting for this very
            // commit: a fresh one gets a moment, not forever.
            let t0 = Instant::now();
            while fake.calls(FakeOp::Changes) <= n && t0.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(5));
            }
            if fake.calls(FakeOp::Changes) > n {
                r2.fetch_add(1, Ordering::SeqCst);
                // Room for the poll to apply its page (it must wait for the commit).
                std::thread::sleep(Duration::from_millis(300));
            }
        })));
        t.events();
        fs::rename(t.abs("S/a.mokuro"), t.abs("S/b.mokuro")).unwrap();
        fs::remove_file(t.abs("S/x.json")).unwrap();
        t.fake.set_after_hook(None);
        t.fake.set_call_hook(None);
        assert!(
            raced.load(Ordering::SeqCst) >= 1,
            "a poll ran between an op's provider call and its commit"
        );
        let ev = t.events();
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, WatchEvent::Removed { .. }))
                .count(),
            2,
            "one event set per op: {ev:?}"
        );
        t.sync_feed();
        assert_eq!(t.events(), vec![]);
        assert!(
            t.hooks.moved.lock().is_empty(),
            "{:?}",
            t.hooks.moved.lock()
        );
        assert!(t.hooks.removed.lock().is_empty());
        assert_eq!(fs::read(t.abs("S/b.mokuro")).unwrap(), b"a");
        assert_eq!(t.s().health(), Health::Online);
    }
}

#[test]
fn webdav_path_id_moves_rebase_pending_ops_and_the_ledger() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    fs::write(t.abs("S/own.json"), b"mine").unwrap();
    t.gate(false);
    t.publish("S/v.mokuro", b"sidecar", deferred(ocr(), Mode::CreateNew));
    fs::rename(t.abs("S"), t.abs("T")).unwrap();
    // The pending write moved with its folder; Bunko's own file is still its own.
    assert_eq!(fs::read(t.abs("T/v.mokuro")).unwrap(), b"sidecar");
    assert!(fs::metadata(t.abs("T/own.json")).unwrap().own());
    assert!(!fs::exists(t.abs("S/v.mokuro")));
    t.gate(true);
    t.idle();
    assert_eq!(t.remote_bytes("T/v.mokuro").unwrap(), b"sidecar");
    assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none());
    t.events();
    t.sync_feed();
    assert_eq!(t.events(), vec![]);
    assert!(fs::metadata(t.abs("T/own.json")).unwrap().own());
    // Own after the move: removing it is a permanent delete.
    fs::remove_file(t.abs("T/own.json")).unwrap();
    assert_eq!(t.fake.deleted_log().len(), 1);
}

#[test]
fn own_echoes_emit_nothing_and_do_not_trip_d19() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 1;
    }
    let t = T::with(FakeBackend::drive_like(), &[("S/keep.cbz", b"zip")], tune);
    t.wait_steady();
    t.events();
    for i in 0..4 {
        fs::write(t.abs(&format!("S/f{i}.json")), b"x").unwrap();
    }
    assert_eq!(t.events().len(), 4);
    t.sync_feed();
    assert_eq!(t.events(), vec![]);
    for i in 0..4 {
        fs::remove_file(t.abs(&format!("S/f{i}.json"))).unwrap();
    }
    assert_eq!(t.events().len(), 4);
    t.sync_feed();
    assert_eq!(t.events(), vec![]);
    assert_eq!(t.s().engine_state(), bunko_remote::EngineState::Steady);
    assert_eq!(t.s().health(), Health::Online);
    // The control: the same removals by the reader do trip D19.
    for i in 0..4 {
        t.fake.reader_put(&format!("{FOLDER}/S/r{i}.json"), b"x");
    }
    t.sync_feed();
    for i in 0..4 {
        t.fake.reader_delete(&format!("{FOLDER}/S/r{i}.json"));
    }
    t.sync_feed();
    assert!(matches!(
        t.s().engine_state(),
        bunko_remote::EngineState::Suspect { .. }
    ));
}

#[test]
fn folders_are_created_once_and_idempotently() {
    let t = T::new(FakeBackend::webdav_cas(), &[]);
    t.wait_steady();
    t.fake.reset_calls();
    fs::create_dir_all(t.abs("A/B/C")).unwrap();
    assert_eq!(t.fake.calls(FakeOp::Mkdir), 3);
    fs::create_dir_all(t.abs("A/B/C")).unwrap();
    assert_eq!(t.fake.calls(FakeOp::Mkdir), 3);
    assert_eq!(
        fs::create_dir(t.abs("A/B")).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs::create_dir(t.abs("X/Y")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(fs::metadata(t.abs("A/B/C")).unwrap().is_dir());
    assert!(t.fake.node_at(&format!("{FOLDER}/A/B/C")).is_some());
    // Publishing never creates a missing parent.
    let src = t.local("x", b"x");
    assert_eq!(
        fs::rename(&src, t.abs("Q/x.json")).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

// ---- staging (§3.4) --------------------------------------------------------------

#[test]
fn staging_files_publish_only_explicitly_and_survive_a_restart() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    {
        use std::io::Write;
        let mut f = fs::File::create(t.abs("S/.nocover")).unwrap();
        f.write_all(b"1").unwrap();
    }
    // Dropped, never published: local only, but there.
    assert!(fs::exists(t.abs("S/.nocover")));
    assert!(
        fs::metadata(t.abs("S/.nocover"))
            .unwrap()
            .as_std()
            .is_some()
    );
    assert!(t.fake.node_at(&format!("{FOLDER}/S/.nocover")).is_none());
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    t.stop();
    t.start();
    assert!(fs::exists(t.abs("S/.nocover")));
    // copy + rename: the rename publishes.
    let src = t.local("cover", b"webp bytes");
    fs::copy(&src, t.abs("S/.cover.tmp")).unwrap();
    assert!(t.fake.node_at(&format!("{FOLDER}/S/.cover.tmp")).is_none());
    fs::rename(t.abs("S/.cover.tmp"), t.abs("S/cover.webp")).unwrap();
    assert_eq!(t.remote_bytes("S/cover.webp").unwrap(), b"webp bytes");
    assert!(!fs::exists(t.abs("S/.cover.tmp")));
    fs::remove_file(t.abs("S/.nocover")).unwrap();
    assert!(!fs::exists(t.abs("S/.nocover")));
}

/// A staging file under a temporary name (a bridge upload, a compile) is published or
/// removed by its writer before it returns; one a crash cut short is never published,
/// so the next start sweeps its file and its `state.sqlite` row (§5.10). A local-only
/// final name stays (§3.4).
#[test]
fn a_crash_orphaned_temporary_staging_file_is_swept_at_startup() {
    use std::io::Write;
    let mut t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    for name in [
        "S/.v2.cbz.upload-0a1b2c.tmp",
        "S/.series.json.compile-9f.tmp",
        "S/keep",
    ] {
        let mut f = fs::File::create(t.abs(name)).unwrap();
        f.write_all(b"partial").unwrap();
    }
    assert_eq!(t.s().staging_rows().len(), 3);
    let staging = t.tmp.path().join("cloud/s/staging");
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 3);
    // The process dies mid-upload: nothing removes them.
    t.stop();
    t.start();
    assert_eq!(t.s().staging_rows(), vec!["S/keep".to_string()]);
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 1);
    assert!(!fs::exists(t.abs("S/.v2.cbz.upload-0a1b2c.tmp")));
    assert!(!fs::exists(t.abs("S/.series.json.compile-9f.tmp")));
    assert!(fs::exists(t.abs("S/keep")));
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
}

/// The tokio shim's write-open (`afs::OpenOptions`, the bridge PUT's staging file)
/// gets the store's local staging file to write at local speed; the publish takes
/// those bytes, and a removed one leaves no file and no row.
#[test]
fn the_async_write_open_is_a_local_staging_file() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (temp, dest) = (t.abs("S/.w.cbz.upload-1.tmp"), t.abs("S/w.cbz"));
    rt.block_on(async {
        use tokio::io::AsyncWriteExt;
        let mut f = bunko_store::afs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
            .unwrap();
        f.write_all(b"new volume").await.unwrap();
        f.sync_all().await.unwrap();
        // create_new: the name is taken now.
        let again = bunko_store::afs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
            .unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(bunko_store::afs::metadata(&temp).await.unwrap().len(), 10);
    });
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Dav { user: None },
        Durability::Sync,
    );
    fs::publish(&temp, &dest, &w).unwrap();
    assert_eq!(t.remote_bytes("S/w.cbz").unwrap(), b"new volume");
    assert!(t.s().staging_rows().is_empty());
    // An abandoned one: removing it leaves nothing.
    let other = t.abs("S/.x.cbz.upload-2.tmp");
    rt.block_on(async {
        bunko_store::afs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&other)
            .await
            .unwrap();
    });
    assert_eq!(t.s().staging_rows().len(), 1);
    fs::remove_file(&other).unwrap();
    assert!(t.s().staging_rows().is_empty());
    let staging = t.tmp.path().join("cloud/s/staging");
    assert_eq!(std::fs::read_dir(&staging).unwrap().count(), 0);
    // A read-open has no local file: the shim says so (reads use afs::File::open).
    let e = rt
        .block_on(
            bunko_store::afs::OpenOptions::new()
                .read(true)
                .open(t.abs("S/v.cbz")),
        )
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
}

#[test]
fn conflicts_reach_sync_callers_as_conflict_errors() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/a.mokuro", b"v1")]);
    t.wait_steady();
    let base = version(&fs::metadata(t.abs("S/a.mokuro")).unwrap());
    t.fake.reader_put(&format!("{FOLDER}/S/a.mokuro"), b"v2");
    let src = t.local("a", b"upgrade");
    let w = WriteIntent::new(
        Mode::Replace {
            base: Some(bunko_store::Version::new(base)),
        },
        Origin::Upgrade,
        Durability::Sync,
    );
    let e = fs::publish(&src, t.abs("S/a.mokuro"), &w).unwrap_err();
    assert!(bunko_store::is_conflict(&e), "{e}");
    assert_eq!(t.remote_bytes("S/a.mokuro").unwrap(), b"v2");
    // A Dav create over an existing name.
    let src = t.local("b", b"x");
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Dav { user: None },
        Durability::Sync,
    );
    let e = fs::publish(&src, t.abs("S/a.mokuro"), &w).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
}

// ---- the lease and the queue file ------------------------------------------------

#[test]
fn standby_holds_deferred_ops_and_refuses_sync_writes() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.lease = true;
    }
    let fake = FakeBackend::drive_like();
    let marker = serde_json::json!({
        "version": 1, "kind": "mokuro-bunko", "instance_id": "other-install",
        "boot_id": "b", "instance_name": "nas", "epoch": 5,
        "claimed_at": "2026-10-12T10:00:00Z", "ttl_s": 900, "state": "active"
    });
    fake.reader_mkdir(&format!("{FOLDER}/S"));
    fake.reader_put(
        &format!("{FOLDER}/.mokuro-bunko.json"),
        &serde_json::to_vec(&marker).unwrap(),
    );
    let t = T::with(fake, &[], tune);
    t.wait_steady();
    wait_until("standby", || {
        t.s().health() == Health::LeaseHeld { by: "nas".into() }
    });
    t.publish("S/v.mokuro", b"x", deferred(ocr(), Mode::CreateNew));
    // STAGED until the worker next looks (a fixed pause raced it under load).
    wait_until("the worker holds it", || {
        t.s().outbox()[0].state != "STAGED"
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(t.s().outbox()[0].state, "HELD");
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    let e = fs::write(t.abs("S/a.json"), b"x").unwrap_err();
    assert!(bunko_store::is_unavailable(&e), "{e}");
}

/// The lease on.
fn lease_quick(c: &mut RemoteStoreConfig) {
    c.lease = true;
}

/// A store whose lease claim never lands while the returned hold lives (its marker
/// write waits): it stays "claiming".
fn claiming_store(files: &[(&str, &[u8])]) -> (T, bunko_remote::fake::MarkerHold) {
    let fake = FakeBackend::drive_like();
    let hold = fake.hold_marker_writes();
    let t = T::with(fake, files, lease_quick);
    t.wait_steady();
    wait_until("the claim", || {
        lease_event(t.s()) == Some(LeaseEvent::Claiming)
    });
    // The claim says it is claiming before it records its epoch and sends its marker:
    // wait for the marker itself, so a test that stops the store here stops it mid-write.
    assert!(
        hold.wait_held(Duration::from_secs(30)),
        "the claim's marker write never reached the provider"
    );
    (t, hold)
}

fn lease_event(s: &Store) -> Option<LeaseEvent> {
    s.lease().map(|l| l.event())
}

fn wait_holder(s: &Store) {
    wait_until("the lease", || lease_event(s) == Some(LeaseEvent::Acquired));
}

/// Every marker node in the cloud root.
fn markers(fake: &FakeBackend) -> Vec<(bunko_remote::RNode, Marker)> {
    let root = fake.node_at(FOLDER).unwrap().pid;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let nodes = rt.block_on(fake.find_named(&root, MARKER_NAME)).unwrap().0;
    nodes
        .into_iter()
        .filter(|n| !n.trashed)
        .map(|n| {
            let m = Marker::parse(&fake.content(&n.pid).unwrap()).unwrap();
            (n, m)
        })
        .collect()
}

#[test]
fn a_clean_restart_resumes_the_lease_at_once_with_the_same_epoch() {
    let mut t = T::with(FakeBackend::drive_like(), &[], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    let before = markers(&t.fake);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].1.epoch, 1);
    t.stop();
    t.start();
    t.wait_steady();
    wait_holder(t.s());
    let after = markers(&t.fake);
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].0.pid, before[0].0.pid, "rewritten in place");
    assert_eq!(after[0].1.instance_id, before[0].1.instance_id);
    // Resumed, not claimed anew (a new claim would be epoch 2).
    assert_eq!(after[0].1.epoch, before[0].1.epoch, "the same epoch");
    assert_eq!(after[0].1.claimed_at, before[0].1.claimed_at);
    assert_ne!(after[0].1.boot_id, before[0].1.boot_id, "the new boot id");
    assert_eq!(t.s().health(), Health::Online);
}

/// A Sync write while this Bunko is still claiming the library (its marker write) is
/// refused before the store takes the caller's bytes: the caller keeps its file, as on
/// an outbox-full refusal, and nothing of it is left in the outbox or the cloud. (An
/// upgrade's result was moved into
/// the outbox and dropped with the refused op, and the upgrade then failed on its own
/// vanished file: "No such file or directory".)
#[test]
fn a_sync_write_refused_while_claiming_keeps_the_callers_file() {
    let (t, _hold) = claiming_store(&[("S/", b""), ("S/v.mokuro", b"old")]);
    let src = t.local("result", b"new");
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Upgrade,
        Durability::Sync,
    );
    let e = fs::publish(&src, t.abs("S/v.mokuro"), &w).unwrap_err();
    assert!(
        matches!(
            bunko_store::classify(&e),
            bunko_store::ErrorClass::LeaseClaiming { .. }
        ),
        "{e}"
    );
    assert_eq!(
        std::fs::read(&src).unwrap(),
        b"new",
        "the caller keeps its file"
    );
    assert!(
        t.s().outbox().iter().all(|o| o.dest != "S/v.mokuro"),
        "{:?}",
        t.s().outbox()
    );
    let node = t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).unwrap();
    assert_eq!(t.fake.content(&node.pid).unwrap(), b"old");
}

/// The store says whether this Bunko is still claiming the library; once its marker
/// is written it holds the library, is not claiming, and a Sync write goes.
#[test]
fn the_store_says_it_is_claiming_until_it_holds_the_library() {
    let (t, hold) = claiming_store(&[("S/", b"")]);
    assert!(t.s().claiming(), "the store says it is claiming");
    drop(hold);
    wait_holder(t.s());
    assert!(!t.s().claiming());
    let w = WriteIntent::new(Mode::CreateNew, Origin::Upgrade, Durability::Sync);
    t.publish("S/v.mokuro", b"new", w);
    let node = t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).unwrap();
    assert_eq!(t.fake.content(&node.pid).unwrap(), b"new");
}

#[test]
fn a_crash_during_the_claim_claims_at_once_on_restart() {
    let (mut t, hold) = claiming_store(&[]);
    // The claim's marker write is on its way: crash.
    t.stop();
    drop(hold);
    assert!(markers(&t.fake).is_empty());
    t.start();
    t.wait_steady();
    wait_holder(t.s());
    let after = markers(&t.fake);
    assert_eq!(after.len(), 1, "{after:?}");
    // Above the epoch the stopped run recorded before its write.
    assert_eq!(after[0].1.epoch, 2);
    assert_eq!(t.s().health(), Health::Online);
}

#[test]
fn a_cloned_state_folder_goes_standby_while_the_original_runs() {
    let t = T::with(FakeBackend::drive_like(), &[], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    let original = markers(&t.fake);
    // Copy state.sqlite (and its WAL) into a second store folder.
    let src = t.tmp.path().join("cloud/s");
    let dir2 = t.tmp.path().join("cloud/s2");
    std::fs::create_dir_all(&dir2).unwrap();
    for f in ["state.sqlite", "state.sqlite-wal"] {
        if src.join(f).exists() {
            std::fs::copy(src.join(f), dir2.join(f)).unwrap();
        }
    }
    let mut cfg = t.cfg();
    cfg.root = dir2.join("library");
    cfg.dir = dir2;
    cfg.mount_id = 5;
    let clone = RemoteStore::open_shared(cfg, t.fake.clone()).unwrap();
    assert_eq!(clone.instance_id(), t.s().instance_id());
    assert!(clone.wait_steady(WAIT), "{:?}", clone.engine_state());
    wait_until("the clone's standby", || {
        matches!(lease_event(&clone), Some(LeaseEvent::Standby { .. }))
    });
    assert!(matches!(clone.health(), Health::LeaseHeld { .. }));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(lease_event(t.s()), Some(LeaseEvent::Acquired));
    let now = markers(&t.fake);
    assert_eq!(now.len(), 1, "the clone wrote nothing: {now:?}");
    assert_eq!(now[0].1.boot_id, original[0].1.boot_id);
}

// ---- ownership and integrity hardening ---------------------------------------------

/// Restart a store that stopped right after UPLOADING was persisted, with `meddle`
/// run on the provider while it was down.
fn crash_before_upload(
    t: &mut T,
    rel: &str,
    bytes: &[u8],
    w: WriteIntent,
    meddle: impl FnOnce(&T),
) {
    t.s()
        .set_failpoint(Some(Arc::new(|at: &str| at == "UPLOADING")));
    let src = t.local(&rel.replace('/', "_"), bytes);
    let _ = fs::publish(&src, t.abs(rel), &w);
    wait_until("the crash", || t.s().crashed());
    t.stop();
    meddle(t);
    t.start();
    t.wait_steady();
    t.idle();
}

#[test]
fn reconcile_never_adopts_a_large_foreign_file_of_the_same_size() {
    // No provider hash and no pin: the size is all the provider says.
    let mut t = T::new(FakeBackend::webdav_plain(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    let ours = vec![1u8; 5 << 20];
    let theirs = vec![2u8; 5 << 20];
    crash_before_upload(
        &mut t,
        "S/v.mokuro",
        &ours,
        deferred(ocr(), Mode::CreateNew),
        |t| {
            t.fake.reader_put(&format!("{FOLDER}/S/v.mokuro"), &theirs);
        },
    );
    // The reader's file stays the reader's: never own, never overwritten, and a
    // later remove only trashes it.
    assert_eq!(t.remote_bytes("S/v.mokuro").unwrap(), theirs);
    assert!(!fs::metadata(t.abs("S/v.mokuro")).unwrap().own());
    assert_eq!(t.hooks.discarded.lock().len(), 1);
    fs::remove_file(t.abs("S/v.mokuro")).unwrap();
    assert!(
        t.fake.deleted_log().is_empty(),
        "{:?}",
        t.fake.deleted_log()
    );
    assert_eq!(t.fake.trashed_log().len(), 1);
}

#[test]
fn reconcile_proves_a_small_file_by_a_pinned_re_download() {
    for (theirs, adopted) in [(b"OCR B".as_slice(), false), (b"OCR A".as_slice(), true)] {
        let mut t = T::new(FakeBackend::webdav_plain(), &[("S/v.cbz", b"zip")]);
        t.wait_steady();
        crash_before_upload(
            &mut t,
            "S/v.mokuro",
            b"OCR A",
            deferred(ocr(), Mode::CreateNew),
            |t| {
                t.fake.reader_put(&format!("{FOLDER}/S/v.mokuro"), theirs);
            },
        );
        let m = fs::metadata(t.abs("S/v.mokuro")).unwrap();
        assert_eq!(m.own(), adopted, "{theirs:?}");
        assert_eq!(t.hooks.discarded.lock().len(), usize::from(!adopted));
        assert_eq!(t.remote_named("S", "v.mokuro").len(), 1);
    }
}

#[test]
fn a_permanent_delete_needs_the_providers_current_version_to_be_proven_own() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    fs::write(t.abs("S/own.json"), b"mine").unwrap();
    let pid = t.fake.node_at(&format!("{FOLDER}/S/own.json")).unwrap().pid;
    assert!(fs::metadata(t.abs("S/own.json")).unwrap().own());
    // The reader replaces it (same id, new version); the index has not seen it yet.
    t.fake
        .reader_put(&format!("{FOLDER}/S/own.json"), b"the reader's");
    fs::remove_file(t.abs("S/own.json")).unwrap();
    assert!(t.fake.deleted_log().is_empty());
    assert_eq!(t.fake.trashed_log(), vec![pid]);
}

#[test]
fn control_files_and_reserved_names_are_not_writable_through_the_shim() {
    let t = T::new(FakeBackend::onedrive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    let denied = |r: std::io::Result<()>| {
        let e = r.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    };
    let dav = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Dav {
            user: Some("u".into()),
        },
        Durability::Sync,
    );
    for name in [
        ".mokuro-bunko.json",
        ".MOKURO-Bunko.json",
        ".mokuro-queue.json",
    ] {
        let src = t.local("ctl", b"{}");
        denied(fs::publish(&src, t.abs(name), &dav).map(|_| ()));
        denied(fs::rename(&src, t.abs(name)));
        denied(fs::write(t.abs(name), b"{}"));
        denied(fs::rename(t.abs("S/v.cbz"), t.abs(name)));
    }
    // A series' queue file, in every spelling the fold joins, at any depth below the
    // root (queue file v2 §6.6); Bunko's compiler is refused as well.
    let compiler = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Compiler,
        Durability::Deferred,
    );
    for name in [
        "S/.mokuro-series-queue.json",
        "S/.MOKURO-Series-Queue.JSON",
        "S/.mokuro-series-queue\u{200B}.json",
    ] {
        let src = t.local("sq", b"{}");
        denied(fs::publish(&src, t.abs(name), &dav).map(|_| ()));
        denied(fs::publish(&src, t.abs(name), &compiler).map(|_| ()));
        denied(fs::rename(&src, t.abs(name)));
        denied(fs::write(t.abs(name), b"{}"));
        denied(fs::rename(t.abs("S/v.cbz"), t.abs(name)));
    }
    // The WebDAV driver's staged-upload and probe names.
    denied(fs::write(t.abs("S/.v.mokuro.bunko-7.tmp"), b"x"));
    denied(fs::create_dir(t.abs(".bunko-probe-Aa")));
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    // Only the status writer may publish the queue files; a series file at the root
    // is no series file (the root rules are unchanged: any writer).
    let src = t.local("q", b"{}");
    let status = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Status,
        Durability::Deferred,
    );
    fs::publish(&src, t.abs(".mokuro-queue.json"), &status).unwrap();
    let src = t.local("sq-status", b"{}");
    fs::publish(&src, t.abs("S/.mokuro-series-queue.json"), &status).unwrap();
    let src = t.local("sq-root", b"{}");
    fs::publish(&src, t.abs(".mokuro-series-queue.json"), &compiler).unwrap();
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 3);
}

#[cfg(unix)]
#[test]
fn local_sources_outside_the_staging_folders_are_refused() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let denied = |r: std::io::Result<u64>| {
        let e = r.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    };
    let w = deferred(Origin::Compiler, Mode::Replace { base: None });
    // An arbitrary local file, directly or through a rename or a copy.
    denied(fs::publish("/etc/passwd", t.abs("S/a"), &w).map(|_| 0));
    denied(fs::rename("/etc/passwd", t.abs("S/a")).map(|_| 0));
    denied(fs::copy("/etc/passwd", t.abs("S/a")));
    // A symlink or a hard link inside an allowed folder.
    let link = t.tmp.path().join("link");
    std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
    denied(fs::publish(&link, t.abs("S/a"), &w).map(|_| 0));
    let orig = t.local("orig", b"x");
    let hard = t.tmp.path().join("hard");
    std::fs::hard_link(&orig, &hard).unwrap();
    denied(fs::publish(&hard, t.abs("S/a"), &w).map(|_| 0));
    // Bunko's own cloud state (the store's databases, credentials).
    let state = t.tmp.path().join("cloud/s/state.sqlite");
    denied(fs::publish(&state, t.abs("S/a"), &w).map(|_| 0));
    let creds = t.tmp.path().join("cloud/credentials.json");
    std::fs::write(&creds, b"{}").unwrap();
    denied(fs::copy(&creds, t.abs("S/a")));
    assert!(state.is_file() && creds.is_file());
    assert!(t.s().outbox().is_empty());
    // A file staged under the storage base is fine.
    let ok = t.local("ok", b"fine");
    fs::publish(&ok, t.abs("S/a"), &w).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/a").unwrap(), b"fine");
}

#[test]
fn staged_bytes_changed_after_staging_fail_the_op() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    t.gate(false);
    let new = |o| deferred(o, Mode::CreateNew);
    t.publish("S/v.mokuro", b"ocr result", new(ocr()));
    t.publish("S/v.webp", b"the cover!", new(Origin::Thumbs));
    for f in std::fs::read_dir(t.tmp.path().join("cloud/s/outbox")).unwrap() {
        std::fs::write(f.unwrap().path(), b"tampered!!").unwrap();
    }
    t.gate(true);
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    // The server hears of the result, and the cover's op tells the admin.
    wait_until("word of the result", || t.hooks.failed.lock().len() == 1);
    assert_eq!(t.hooks.failed.lock()[0].0, t.abs("S/v.mokuro"));
    let ob = t.s().outbox();
    assert_eq!(ob.len(), 1, "{ob:?}");
    assert_eq!((ob[0].state, ob[0].dest.as_str()), ("FAILED", "S/v.webp"));
    let told = t.s().conflicts();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0, "failed-op");
}

#[test]
fn a_write_response_with_other_bytes_is_not_own_and_is_retried() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    t.fake.mangle_uploads(1);
    t.publish(
        "S/v.mokuro",
        b"ocr result",
        deferred(ocr(), Mode::CreateNew),
    );
    t.idle();
    let copies = t.remote_named("S", "v.mokuro");
    assert_eq!(copies.len(), 1, "{copies:?}");
    assert_eq!(t.fake.content(&copies[0].pid).unwrap(), b"ocr result");
    assert_eq!(t.fake.trashed_log().len(), 1, "the corrupt copy is trashed");
    assert!(t.fake.deleted_log().is_empty());
    assert!(t.s().conflicts().iter().any(|c| c.0 == "corrupt"));
    assert!(fs::metadata(t.abs("S/v.mokuro")).unwrap().own());
}

#[test]
fn a_queued_write_never_lands_in_a_replacement_folder() {
    // The reader deletes the folder and makes a new one by the same name; `back`: with
    // the archive in it.
    for back in [false, true] {
        let t = T::with(
            FakeBackend::drive_like(),
            &[("S/v.cbz", b"zip")],
            if back { no_tune } else { no_grace },
        );
        t.wait_steady();
        t.gate(false);
        t.publish("S/v.mokuro", b"sidecar", deferred(ocr(), Mode::CreateNew));
        t.fake.reader_delete(&format!("{FOLDER}/S"));
        t.fake.reader_mkdir(&format!("{FOLDER}/S"));
        if back {
            t.fake.reader_put(&format!("{FOLDER}/S/v.cbz"), b"zip");
        }
        t.sync_feed();
        t.gate(true);
        t.idle();
        assert_eq!(t.fake.calls(FakeOp::Upload), 0, "{back}");
        assert!(t.s().outbox().is_empty(), "{back}: {:?}", t.s().outbox());
        assert!(t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).is_none());
        // The volume that is there needs a result: the server hears that this one failed.
        let told = usize::from(back);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(t.hooks.failed.lock().len(), told, "{back}");
    }
}

// ---- The Status fast path (queue file v2 §6.6) ----------------------------------

const QUEUE_FILE: &str = ".mokuro-series-queue.json";

fn status() -> WriteIntent {
    deferred(Origin::Status, Mode::Replace { base: None })
}

/// What one Status write of `bytes` to `rel` cost: governed calls in the api log,
/// and the provider's `find_named`, `stat` and upload calls.
fn status_write(t: &T, rel: &str, bytes: &[u8]) -> (u64, usize, usize, usize) {
    t.idle();
    let calls = t.s().api_stats().total_hour().calls;
    t.fake.reset_calls();
    t.publish(rel, bytes, status());
    t.idle();
    assert_eq!(t.remote_bytes(rel).as_deref(), Some(bytes), "{rel}");
    (
        t.s().api_stats().total_hour().calls - calls,
        t.fake.calls(FakeOp::FindNamed),
        t.fake.calls(FakeOp::Stat),
        t.fake.calls(FakeOp::Upload),
    )
}

#[test]
fn a_drive_status_write_is_one_call_and_a_missing_file_falls_back_to_a_create() {
    let t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    let rel = format!("S/{QUEUE_FILE}");
    // The first write creates the file: the parent is asked for the name first.
    assert_eq!(status_write(&t, &rel, b"{\"rev\":1}"), (2, 1, 0, 1));
    let pid = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap().pid;
    // A file the index holds is overwritten by id: one call in the governor's log.
    assert_eq!(status_write(&t, &rel, b"{\"rev\":2}"), (1, 0, 0, 1));
    assert_eq!(t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap().pid, pid);
    t.sync_feed();
    assert!(
        fs::metadata(t.abs(&rel)).unwrap().own(),
        "the fast write is in the ledger"
    );
    assert_eq!(status_write(&t, &rel, b"{\"rev\":3}"), (1, 0, 0, 1));
    // Deleted behind the feed's back: the overwrite's 404 falls back to the full path,
    // which creates the file again.
    t.fake.reader_delete_pid(&pid);
    assert_eq!(status_write(&t, &rel, b"{\"rev\":4}"), (3, 1, 0, 2));
    let pid2 = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap().pid;
    assert_ne!(pid2, pid);
    // Trashed: the same.
    t.fake.reader_trash_pid(&pid2);
    assert_eq!(status_write(&t, &rel, b"{\"rev\":5}"), (3, 1, 0, 2));
    assert_eq!(t.remote_named("S", QUEUE_FILE).len(), 1);
    // And the new file is the one the next write overwrites.
    assert_eq!(status_write(&t, &rel, b"{\"rev\":6}"), (1, 0, 0, 1));
    assert!(
        t.s()
            .outbox()
            .iter()
            .all(|o| o.state == "CONFIRMED" || o.state == "COMMITTED"),
        "{:?}",
        t.s().outbox()
    );
}

#[test]
fn a_webdav_status_write_makes_no_stat() {
    for fake in [FakeBackend::webdav_cas(), FakeBackend::webdav_plain()] {
        let t = T::new(fake, &[("S/S 1.cbz", b"zip")]);
        t.wait_steady();
        let rel = format!("S/{QUEUE_FILE}");
        assert_eq!(status_write(&t, &rel, b"{\"rev\":1}"), (2, 1, 0, 1));
        assert_eq!(status_write(&t, &rel, b"{\"rev\":2}"), (1, 0, 0, 1));
        assert_eq!(status_write(&t, &rel, b"{\"rev\":3}"), (1, 0, 0, 1));
    }
}

#[test]
fn a_status_write_over_a_changed_file_takes_the_full_path() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    let rel = format!("S/{QUEUE_FILE}");
    status_write(&t, &rel, b"{\"rev\":1}");
    // Someone else's bytes, which the feed has not brought yet: If-Match fails, the
    // full path finds the file and overwrites it (a Status file is Bunko's).
    t.fake
        .reader_put(&format!("{FOLDER}/{rel}"), b"{\"theirs\":true}");
    assert_eq!(status_write(&t, &rel, b"{\"rev\":2}"), (3, 1, 0, 2));
    assert_eq!(status_write(&t, &rel, b"{\"rev\":3}"), (1, 0, 0, 1));
}

#[test]
fn a_mega_status_write_leaves_one_node() {
    let t = T::new(FakeBackend::mega_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    let rel = format!("S/{QUEUE_FILE}");
    status_write(&t, &rel, b"{\"rev\":1}");
    // A replace is a new node; the old one goes (MEGA has no write by id).
    let (_, find, _, up) = status_write(&t, &rel, b"{\"rev\":2}");
    assert_eq!((find, up), (0, 1));
    status_write(&t, &rel, b"{\"rev\":3}");
    assert_eq!(t.remote_named("S", QUEUE_FILE).len(), 1);
}

#[test]
fn a_status_write_never_overwrites_another_spelling_in_place() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("S/S 1.cbz", b"zip"),
            ("S/.Mokuro-Series-Queue.json", b"{\"old\":true}"),
        ],
    );
    t.wait_steady();
    let rel = format!("S/{QUEUE_FILE}");
    // Another spelling of the name is never the file the write overwrites: the
    // folder is asked for the exact name, which is created.
    let (_, find, _, up) = status_write(&t, &rel, b"{\"rev\":1}");
    assert_eq!((find, up), (1, 1));
    assert_eq!(
        t.remote_bytes("S/.Mokuro-Series-Queue.json").as_deref(),
        Some(&b"{\"old\":true}"[..])
    );
}

// ---- staged bytes (a trial library's FAILED root queue writes) --------------------

/// Regression: two writers staged one file at once (a 0.8 pre-release's root queue
/// file: its floor timer and its 2 s loop). The newer write's coalescing superseded the
/// older one between the older one's two staging steps (its row and bytes went), and
/// the older one then saved itself again: an op without bytes, run at once, FAILED at
/// UPLOADING ("the staged bytes cannot be read") with attempts 0, for good. The older
/// one also superseded the newer one, so neither reached the provider.
#[test]
fn a_write_superseded_while_it_was_staged_stays_superseded() {
    for (rel, origin) in [
        (format!("S/{QUEUE_FILE}"), Origin::Status),
        ("S/series.json".to_string(), Origin::Compiler),
    ] {
        let t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
        t.wait_steady();
        t.gate(false);
        let w = deferred(origin.clone(), Mode::Replace { base: None });
        let dest = t.abs(&rel);
        let older = t
            .s()
            .stage_half(&t.local("older", b"{\"v\":1}"), &dest, &w)
            .unwrap();
        let newer = t
            .s()
            .stage_half(&t.local("newer", b"{\"v\":2}"), &dest, &w)
            .unwrap();
        t.s().stage_rest(newer).unwrap();
        t.s().stage_rest(older).unwrap();
        t.gate(true);
        t.idle();
        let left: Vec<_> = t
            .s()
            .outbox()
            .into_iter()
            .filter(|o| !matches!(o.state, "COMMITTED" | "CONFIRMED"))
            .collect();
        assert!(left.is_empty(), "{origin:?}: {left:?}");
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
        assert_eq!(
            t.remote_bytes(&rel).as_deref(),
            Some(&b"{\"v\":2}"[..]),
            "{origin:?}: the newer write lands"
        );
        assert_eq!(fs::read(t.abs(&rel)).unwrap(), b"{\"v\":2}");
    }
}

/// An op whose staged bytes are gone can never be sent. A Status file is dropped (its
/// writer stages it again), an OCR result is told to the server as failed; any other
/// write is a lost write, reported with its path as a `lost-write` conflict. None sits
/// FAILED with attempts 0 for good.
#[test]
fn an_op_whose_staged_bytes_are_gone_is_dropped_or_reported_lost_by_origin() {
    let t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    let replace = Mode::Replace { base: None };
    let status = format!("S/{QUEUE_FILE}");
    let ops = [
        t.publish(
            &status,
            b"{\"v\":2}",
            deferred(Origin::Status, replace.clone()),
        ),
        t.publish(
            "S/S 1.mokuro",
            b"{\"ocr\":1}",
            deferred(ocr(), Mode::CreateNew),
        ),
        t.publish("catalog.json", b"{}", deferred(Origin::Compiler, replace)),
    ];
    let outbox = t.tmp.path().join("cloud/s/outbox");
    for p in &ops {
        std::fs::remove_file(outbox.join(p.op.unwrap().0.to_string())).unwrap();
    }
    t.gate(true);
    t.idle();
    let ob = t.s().outbox();
    assert!(ob.is_empty(), "{ob:?}");
    let conflicts = t.s().conflicts();
    assert!(
        conflicts.iter().all(|(kind, _, _)| kind == "lost-write"),
        "{conflicts:?}"
    );
    let mut lost: Vec<&str> = conflicts.iter().map(|(_, p, _)| p.as_str()).collect();
    lost.sort_unstable();
    assert_eq!(lost, ["catalog.json"], "{conflicts:?}");
    wait_until("word of the result", || !t.hooks.failed.lock().is_empty());
    assert_eq!(t.hooks.failed.lock()[0].0, t.abs("S/S 1.mokuro"));
    assert!(
        conflicts
            .iter()
            .all(|(_, _, detail)| detail.contains("staged bytes")),
        "{conflicts:?}"
    );
    // Nothing reached the provider, and the library no longer shows the lost files.
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    assert!(!fs::exists(t.abs("S/S 1.mokuro")));
    assert!(!fs::exists(t.abs(&status)));
}

/// Regression: staged bytes that are there but cannot be read (a permission, an I/O
/// error, too many open files) were taken for gone. An OCR result, a compiled file or a
/// reader's write then ended CONFLICT and its bytes were deleted, so a passing error
/// cost the write for good. Only a staged file that does not exist is a lost write; one
/// that cannot be read stays and is tried again.
#[cfg(unix)]
#[test]
fn staged_bytes_that_cannot_be_read_are_kept() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    let p = t.publish(
        "S/S 1.mokuro",
        b"{\"ocr\":1}",
        deferred(ocr(), Mode::CreateNew),
    );
    let staged = t
        .tmp
        .path()
        .join("cloud/s/outbox")
        .join(p.op.unwrap().0.to_string());
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&staged).is_ok() {
        // Root reads any file: nothing to test here.
        return;
    }
    t.gate(true);
    wait_until("a few tries", || {
        t.s().outbox().iter().any(|o| o.attempts >= 2)
    });
    let ob = t.s().outbox();
    assert!(
        ob[0]
            .last_error
            .as_ref()
            .unwrap()
            .contains("cannot be read"),
        "{ob:?}"
    );
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    // The error passes: the write lands.
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/S 1.mokuro").unwrap(), b"{\"ocr\":1}");
    assert!(t.hooks.failed.lock().is_empty());
}

// ---- A change page cut before an own write and applied after it ------------------

/// A stable-id provider, then two path-id ones (the folder driver, WebDAV).
type Profile = (&'static str, fn() -> FakeBackend);

fn stale_page_profiles() -> [Profile; 3] {
    [
        ("drive_like", FakeBackend::drive_like),
        ("folder_like", FakeBackend::folder_like),
        ("webdav_cas", FakeBackend::webdav_cas),
    ]
}

/// Runs `test` on each of [`stale_page_profiles`], then fails naming every profile it
/// failed on (each failure's message is printed as it happens).
fn each_stale_page_profile(test: impl Fn(&'static str, fn() -> FakeBackend)) {
    let failed: Vec<&str> = stale_page_profiles()
        .into_iter()
        .filter(|(name, mk)| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| test(name, *mk))).is_err()
        })
        .map(|(name, _)| name)
        .collect();
    assert!(failed.is_empty(), "failed on {failed:?}");
}

/// The feed cuts a page before `write` and applies it after: the reader touches `rel`
/// (a new modification time, so the page carries the node as it is before the write),
/// the page is cut and held, `write` runs (Bunko's own write, committed when it
/// returns), then the page is answered. Returns once that page is applied: the poll
/// after it, which carries the write's own change, is cut and held, so the index shows
/// what the earlier page left. Dropping the hold lets the feed go on.
fn page_cut_before(t: &T, rel: &str, write: impl FnOnce()) -> bunko_remote::fake::PageHold {
    let n = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap();
    let held = t.fake.hold_page_with(&n.pid);
    t.fake
        .set_times(&n.pid, n.created_ms, n.base_mtime_ms + 5_000);
    t.s().feed().poll_now();
    assert!(held.wait_cut(WAIT), "a page with {rel} is cut");
    write();
    let next = t.fake.hold_page_with(&n.pid);
    t.s().feed().poll_now();
    held.release();
    assert!(next.wait_cut(WAIT), "the page after it is cut");
    next
}

/// Bunko deletes a volume while a page cut before the delete is on its way: the page
/// must not list it again. It did, until the next poll (the folder driver in CI: the
/// catalog answered 200 for a manifest right after a successful DELETE).
#[test]
fn an_own_delete_stays_deleted_when_a_page_cut_before_it_applies() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/keep.cbz", b"k")]);
        t.wait_steady();
        t.events();
        let next = page_cut_before(&t, "S/v.cbz", || fs::remove_file(t.abs("S/v.cbz")).unwrap());
        assert!(
            !fs::exists(t.abs("S/v.cbz")),
            "{name}: the deleted volume is back"
        );
        let ev = t.events();
        assert!(
            !ev.contains(&added(t.abs("S/v.cbz"))),
            "{name}: announced again: {ev:?}"
        );
        assert!(removed_at(&ev, &t.abs("S/v.cbz")), "{name}: {ev:?}");
        drop(next);
        t.sync_feed();
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        assert!(fs::exists(t.abs("S/keep.cbz")), "{name}");
        assert!(t.hooks.removed.lock().is_empty(), "{name}: own delete");
    });
}

/// Bunko renames a volume while a page cut before the rename is on its way: the new
/// name stays, the old one does not come back (and, by id, no move hook runs back to it).
#[test]
fn an_own_rename_stays_when_a_page_cut_before_it_applies() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.cbz", b"zip")]);
        t.wait_steady();
        let next = page_cut_before(&t, "S/v.cbz", || {
            fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap()
        });
        assert!(fs::exists(t.abs("S/w.cbz")), "{name}: the new name is gone");
        assert!(
            !fs::exists(t.abs("S/v.cbz")),
            "{name}: the old name is back"
        );
        drop(next);
        t.sync_feed();
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        assert_eq!(fs::read(t.abs("S/w.cbz")).unwrap(), b"zip", "{name}");
        assert!(
            t.hooks.moved.lock().is_empty(),
            "{name}: {:?}",
            t.hooks.moved.lock()
        );
    });
}

/// Bunko writes a new version while a page cut before the write is on its way: the
/// index keeps the new version.
#[test]
fn an_own_overwrite_stays_when_a_page_cut_before_it_applies() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.mokuro", b"old")]);
        t.wait_steady();
        let p = t.abs("S/v.mokuro");
        let next = page_cut_before(&t, "S/v.mokuro", || fs::write(&p, b"new").unwrap());
        let now = t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).unwrap();
        assert_eq!(
            version(&fs::metadata(&p).unwrap()),
            now.cver,
            "{name}: the index went back to the old version"
        );
        assert_eq!(fs::read(&p).unwrap(), b"new", "{name}");
        drop(next);
        t.sync_feed();
        assert_eq!(version(&fs::metadata(&p).unwrap()), now.cver, "{name}");
        assert_eq!(fs::read(&p).unwrap(), b"new", "{name}");
    });
}

/// What the reader changes after Bunko's own write, while the page cut before it is on
/// its way, is never lost: the index shows it once the poll after that page is in, at
/// the latest. A file edited after Bunko renamed it, and a file the reader put back
/// after Bunko deleted it.
#[test]
fn a_foreign_change_after_an_own_write_is_still_applied() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/x.cbz", b"x")]);
        t.wait_steady();
        let fake = t.fake.clone();
        let next = page_cut_before(&t, "S/v.cbz", || {
            fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap();
            fake.reader_put(&format!("{FOLDER}/S/w.cbz"), b"theirs");
        });
        drop(next);
        let next = page_cut_before(&t, "S/x.cbz", || {
            fs::remove_file(t.abs("S/x.cbz")).unwrap();
            fake.reader_put(&format!("{FOLDER}/S/x.cbz"), b"back");
        });
        drop(next);
        t.sync_feed();
        for (rel, bytes) in [("S/w.cbz", &b"theirs"[..]), ("S/x.cbz", b"back")] {
            let p = t.abs(rel);
            let now = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap();
            assert_eq!(
                version(&fs::metadata(&p).unwrap()),
                now.cver,
                "{name} {rel}"
            );
            assert_eq!(fs::read(&p).unwrap(), bytes, "{name} {rel}");
        }
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
    });
}

/// A foreign change with no own write of that node applies as it always did, with no
/// extra provider call, own writes of other nodes during the poll notwithstanding.
#[test]
fn a_foreign_change_applies_without_a_stat() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/a.json", b"a")]);
        t.wait_steady();
        let pid = t.fake.node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
        let stats = t.fake.calls(FakeOp::Stat);
        let held = t.fake.hold_page_with(&pid);
        t.fake
            .reader_rename(&format!("{FOLDER}/S/v.cbz"), &format!("{FOLDER}/S/w.cbz"));
        t.s().feed().poll_now();
        assert!(held.wait_cut(WAIT), "{name}");
        // Bunko's own writes of other nodes meanwhile.
        fs::write(t.abs("S/a.json"), b"b").unwrap();
        fs::write(t.abs("S/new.json"), b"n").unwrap();
        drop(held);
        t.sync_feed();
        assert!(fs::exists(t.abs("S/w.cbz")), "{name}");
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        assert_eq!(fs::read(t.abs("S/a.json")).unwrap(), b"b", "{name}");
        assert_eq!(
            *t.hooks.moved.lock(),
            vec![(t.abs("S/v.cbz"), t.abs("S/w.cbz"))],
            "{name}"
        );
        assert_eq!(t.fake.calls(FakeOp::Stat), stats, "{name}: no stat");
    });
}

/// The echo of Bunko's own write, in a page cut after its provider call and applied
/// after its commit, agrees with the index: it applies with no extra provider call.
#[test]
fn an_echo_cut_before_its_commit_applies_without_a_stat() {
    each_stale_page_profile(|name, mk| {
        let t = T::new(mk(), &[("S/v.cbz", b"zip")]);
        t.wait_steady();
        let pid = t.fake.node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
        let store = Arc::downgrade(t.s());
        let cut = Arc::new(AtomicBool::new(false));
        let c2 = cut.clone();
        // The hold is set before the rename: the feed may cut the page by itself the
        // moment the provider has renamed, before the hook below runs, and a hold set
        // only in the hook then never saw that page (the test failed so, once).
        let held = Arc::new(Mutex::new(Some(t.fake.hold_page_with(&pid))));
        let h2 = held.clone();
        t.fake.set_after_hook(Some(Arc::new(move |op| {
            if op != FakeOp::Update {
                return;
            }
            let (Some(store), Some(held)) = (store.upgrade(), h2.lock().take()) else {
                return;
            };
            // The provider renamed it; Bunko has not committed yet.
            store.feed().poll_now();
            c2.store(held.wait_cut(WAIT), Ordering::SeqCst);
        })));
        let stats = t.fake.calls(FakeOp::Stat);
        fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap();
        t.fake.set_after_hook(None);
        drop(held.lock().take());
        assert!(
            cut.load(Ordering::SeqCst),
            "{name}: a page was cut in between"
        );
        t.sync_feed();
        assert!(fs::exists(t.abs("S/w.cbz")), "{name}");
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        assert_eq!(t.fake.calls(FakeOp::Stat), stats, "{name}: no stat");
        assert!(t.hooks.moved.lock().is_empty(), "{name}");
    });
}

/// A MEGA-style replace is COMMITTED for a moment before its SUPERSEDE_OLD step. Its
/// echo arriving then does not end the op mid-run (which lost the SUPERSEDE_OLD row,
/// so a stop at that step left the replaced node for good, and otherwise left the op
/// COMMITTED with its echo used up): the op runs to its end, then the echo confirms it.
#[test]
fn an_echo_does_not_end_a_replace_mid_run() {
    let t = T::new(
        FakeBackend::mega_like().replace_keeps_old(),
        &[("S/", b""), ("S/a.json", b"old")],
    );
    t.wait_steady();
    let old = t.fake.node_at(&format!("{FOLDER}/S/a.json")).unwrap().pid;
    // No change page is fetched until the op's ledger row is written, so the new
    // node's page reads as Bunko's own echo. (A page fetched between the upload and
    // the commit takes the node for another writer's, and no echo ever comes: a gap
    // of its own, not this test's.)
    let hold = Arc::new(AtomicBool::new(true));
    let h2 = hold.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        while op == FakeOp::Changes && h2.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    })));
    let (fake, store) = (Arc::downgrade(&t.fake), Arc::downgrade(t.s()));
    let ended_mid_run = Arc::new(AtomicBool::new(false));
    let (h3, e2) = (hold.clone(), ended_mid_run.clone());
    t.s().set_failpoint(Some(Arc::new(move |at: &str| {
        if at != "COMMITTED" {
            return false;
        }
        let (Some(fake), Some(store)) = (fake.upgrade(), store.upgrade()) else {
            return false;
        };
        h3.store(false, Ordering::SeqCst);
        // The new node's echo is in: a feed poll that started after the commit has
        // been applied (a poll starts only after the one before it ended).
        for _ in 0..2 {
            let n = fake.calls(FakeOp::Changes);
            store.feed().poll_now();
            wait_until("a feed poll", || fake.calls(FakeOp::Changes) > n);
        }
        // The worker looks for echoes at least every 200 ms: give it a few rounds.
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(1) {
            if store.outbox().is_empty() {
                e2.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    })));
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Dav { user: None },
        Durability::Sync,
    );
    fs::publish(t.local("new", b"new"), t.abs("S/a.json"), &w).unwrap();
    t.s().set_failpoint(None);
    hold.store(false, Ordering::SeqCst);
    t.fake.set_call_hook(None);
    assert!(
        !ended_mid_run.load(Ordering::SeqCst),
        "the echo ended the op between COMMITTED and SUPERSEDE_OLD"
    );
    assert!(
        t.fake.trashed_log().contains(&old) || t.fake.deleted_log().contains(&old),
        "the replaced node is gone"
    );
    wait_until("the echo confirms the finished op", || {
        t.s().outbox().is_empty()
    });
}

/// A MEGA-style replace whose SUPERSEDE_OLD step could not remove the replaced node
/// (the provider failed for a moment) keeps the op at SUPERSEDE_OLD and tries again,
/// as it would after a restart; the old node does not stay beside the new one.
#[test]
fn a_supersede_the_provider_failed_is_tried_again() {
    let t = T::new(
        FakeBackend::mega_like().replace_keeps_old(),
        &[("S/", b""), ("S/a.json", b"old")],
    );
    t.wait_steady();
    let old = t.fake.node_at(&format!("{FOLDER}/S/a.json")).unwrap().pid;
    t.fake.fail_next(
        FakeOp::Trash,
        bunko_remote::BErr::Transient("connection reset".into()),
    );
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Dav { user: None },
        Durability::Sync,
    );
    fs::publish(t.local("new", b"new"), t.abs("S/a.json"), &w).unwrap();
    wait_until("the replaced node removed on a later try", || {
        t.fake.trashed_log().contains(&old) || t.fake.deleted_log().contains(&old)
    });
    assert_eq!(t.fake.calls(FakeOp::Trash), 2, "one failed try, one more");
    assert_eq!(fs::read(t.abs("S/a.json")).unwrap(), b"new");
    // Nothing is left to do (the op is COMMITTED, or confirmed by its echo).
    t.idle();
}

/// A removal the provider refuses for good (not a passing failure) is not tried
/// forever: the op ends, and the replaced node stays (a duplicate the index hides).
#[test]
fn a_supersede_the_provider_refused_ends() {
    let t = T::new(
        FakeBackend::mega_like().replace_keeps_old(),
        &[("S/", b""), ("S/a.json", b"old")],
    );
    t.wait_steady();
    let old = t.fake.node_at(&format!("{FOLDER}/S/a.json")).unwrap().pid;
    t.fake.fail_next(
        FakeOp::Trash,
        bunko_remote::BErr::Fatal("access denied".into()),
    );
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Dav { user: None },
        Durability::Sync,
    );
    fs::publish(t.local("new", b"new"), t.abs("S/a.json"), &w).unwrap();
    // The worker takes up only ops at SUPERSEDE_OLD: this one is past it.
    assert!(
        t.s().outbox().iter().all(|o| o.state != "SUPERSEDE_OLD"),
        "{:?}",
        t.s().outbox()
    );
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Trash), 1, "not tried again");
    assert!(t.fake.content(&old).is_some(), "the replaced node stays");
    assert_eq!(fs::read(t.abs("S/a.json")).unwrap(), b"new");
}

/// A replace interrupted at SUPERSEDE_OLD (MEGA: the replaced node is still there)
/// finishes only while this Bunko holds the library: in standby, after another Bunko
/// took it, the leftover op leaves that node alone.
#[test]
fn supersede_old_does_not_run_in_standby() {
    let mut t = T::with(
        FakeBackend::mega_like().replace_keeps_old(),
        &[("S/", b""), ("S/a.json", b"old")],
        lease_quick,
    );
    t.wait_steady();
    wait_holder(t.s());
    let old = t.fake.node_at(&format!("{FOLDER}/S/a.json")).unwrap().pid;
    t.s()
        .set_failpoint(Some(Arc::new(|at: &str| at == "SUPERSEDE_OLD")));
    let w = WriteIntent::new(
        Mode::Replace { base: None },
        Origin::Dav { user: None },
        Durability::Sync,
    );
    let _ = fs::publish(t.local("new", b"new"), t.abs("S/a.json"), &w);
    assert!(
        t.s().outbox().iter().any(|o| o.state == "SUPERSEDE_OLD"),
        "{:?}",
        t.s().outbox()
    );
    assert!(
        t.fake.content(&old).is_some(),
        "the replaced node is still there"
    );
    t.stop();
    // Meanwhile another Bunko holds the library.
    let other = br#"{"kind":"mokuro-bunko","instance_id":"other","instance_name":"laptop",
        "epoch":99,"state":"active","ttl_s":900}"#;
    t.fake.reader_put(&format!("{FOLDER}/{MARKER_NAME}"), other);
    t.start();
    t.wait_steady();
    wait_until("standby", || {
        matches!(lease_event(t.s()), Some(LeaseEvent::Standby { .. }))
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        !t.fake.trashed_log().contains(&old) && !t.fake.deleted_log().contains(&old),
        "the replaced node stays while another Bunko holds the library"
    );
    assert!(
        t.s().outbox().iter().any(|o| o.state == "SUPERSEDE_OLD"),
        "{:?}",
        t.s().outbox()
    );
}

/// Another Bunko's take over reaches this one through the change feed: it stands down
/// within a feed round (MEGA pushes changes), not at its next heartbeat (20 min on
/// MEGA), and nothing of its own is written in reply.
#[test]
fn feed_seen_foreign_marker_triggers_a_check() {
    let t = T::with(FakeBackend::mega_like(), &[("S/", b"")], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    let mine = markers(&t.fake);
    assert_eq!(mine.len(), 1);
    let uploads = t.fake.calls(FakeOp::Upload);
    let other = format!(
        r#"{{"kind":"mokuro-bunko","instance_id":"other","instance_name":"laptop",
        "epoch":{},"state":"active","ttl_s":3600,"took_over_from":"{}"}}"#,
        mine[0].1.epoch + 1,
        mine[0].1.instance_id
    );
    t.fake
        .reader_put(&format!("{FOLDER}/{MARKER_NAME}"), other.as_bytes());
    wait_until("the take over seen", || {
        matches!(lease_event(t.s()), Some(LeaseEvent::Lost { .. }))
    });
    assert!(!t.s().lease().unwrap().fence().ok());
    assert_eq!(
        t.fake.calls(FakeOp::Upload),
        uploads,
        "no marker write in reply"
    );
}

/// A start after a Quit (the record says this Bunko released the library) is a claim
/// like any other: while its marker write is on its way the store says it is claiming
/// (a Sync write gets `storage-lease-claiming` with a Retry-After), never "this Bunko
/// released the library".
#[test]
fn a_start_after_quit_is_claiming_not_released() {
    let mut t = T::with(FakeBackend::drive_like(), &[("S/", b"")], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    assert!(t.s().release_lease(Duration::from_secs(10)).unwrap());
    assert_eq!(markers(&t.fake)[0].1.state, MarkerState::Released);
    t.stop();
    let hold = t.fake.hold_marker_writes();
    t.start();
    t.wait_steady();
    wait_until("the claim", || {
        lease_event(t.s()) == Some(LeaseEvent::Claiming)
    });
    assert!(t.s().claiming(), "claiming, not released");
    let w = WriteIntent::new(
        Mode::CreateNew,
        Origin::Dav { user: None },
        Durability::Sync,
    );
    let e = fs::publish(t.local("x", b"x"), t.abs("S/x.json"), &w).unwrap_err();
    assert!(
        matches!(
            bunko_store::classify(&e),
            bunko_store::ErrorClass::LeaseClaiming {
                retry_after: Some(_)
            }
        ),
        "{e}"
    );
    drop(hold);
    wait_holder(t.s());
    assert!(!t.s().claiming());
}

/// Release waits for the write in flight (the op barrier) before the marker says
/// `released`, so that write is never later than the hand-over; and it is bounded by
/// its timeout when that write takes too long.
#[test]
fn release_waits_for_the_operation_in_flight() {
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    t.fake.set_latency(Duration::from_millis(300));
    let uploads = t.fake.calls(FakeOp::Upload);
    let writer = {
        let (src, dest) = (t.local("in-flight", b"bytes"), t.abs("S/in-flight.json"));
        std::thread::spawn(move || {
            let w = WriteIntent::new(
                Mode::CreateNew,
                Origin::Dav { user: None },
                Durability::Sync,
            );
            fs::publish(src, dest, &w)
        })
    };
    // In flight means its upload has started (a call is counted as it starts, before
    // the latency): a write that has not reached the provider yet is rightly refused
    // by a release, and a fixed sleep let a slow machine release first.
    wait_until("the write's upload to start", || {
        t.fake.calls(FakeOp::Upload) > uploads
    });
    assert!(t.s().release_lease(Duration::from_secs(20)).unwrap());
    writer.join().unwrap().unwrap();
    let log = t.fake.upload_log();
    let write = log
        .iter()
        .position(|n| n == "in-flight.json")
        .expect("the write landed");
    let released = log.iter().rposition(|n| n == MARKER_NAME).unwrap();
    assert!(
        write < released,
        "the write before the released marker: {log:?}"
    );

    // Bounded: a write in flight longer than the release's timeout.
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    t.fake.set_latency(Duration::from_secs(3));
    let writer = {
        let (src, dest) = (t.local("slow", b"bytes"), t.abs("S/slow.json"));
        std::thread::spawn(move || {
            let w = WriteIntent::new(
                Mode::CreateNew,
                Origin::Dav { user: None },
                Durability::Sync,
            );
            let _ = fs::publish(src, dest, &w);
        })
    };
    std::thread::sleep(Duration::from_millis(500));
    let at = std::time::Instant::now();
    let e = t.s().release_lease(Duration::from_millis(500)).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
    writer.join().unwrap();
}

// ---- committed writes leave the outbox (while running, not at the next start) ------

/// Every provider's shape: opaque ids or paths as ids, versions kept or replaced. None
/// pushes: the feed is delayed until a test asks for a poll.
fn every_provider() -> Vec<(&'static str, FakeBackend)> {
    vec![
        ("drive", FakeBackend::drive_like()),
        ("onedrive", FakeBackend::onedrive_like()),
        ("mega", FakeBackend::mega_like().without_push()),
        ("webdav cas", FakeBackend::webdav_cas()),
        ("webdav plain", FakeBackend::webdav_plain()),
        ("folder", FakeBackend::folder_like().without_push()),
    ]
}

impl T {
    /// The files in the outbox folder.
    fn outbox_files(&self) -> usize {
        let count =
            || std::fs::read_dir(self.tmp.path().join("cloud/s/outbox")).map_or(0, |d| d.count());
        // An op leaves the list a moment before its file goes.
        let t0 = Instant::now();
        let ops = || self.store.as_ref().map_or(0, |s| s.outbox().len());
        while count() > ops() && t0.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
        count()
    }

    /// The feed runs, then the worker: no op is left, and no file of one.
    fn assert_outbox_empties(&self, what: &str) {
        self.sync_feed();
        let t0 = Instant::now();
        while !(self.s().outbox().is_empty() && self.outbox_files() == 0) {
            assert!(
                t0.elapsed() < Duration::from_secs(3),
                "{what}: {} files, {:?}",
                self.outbox_files(),
                self.s().outbox()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The feed has not run: the committed writes are all still there.
    fn assert_kept(&self, what: &str, n: usize) {
        std::thread::sleep(Duration::from_millis(500));
        let ob = self.s().outbox();
        assert_eq!(ob.len(), n, "{what}: {ob:?}");
        assert!(ob.iter().all(|o| o.state == "COMMITTED"), "{what}: {ob:?}");
        // Their bytes are the provider's.
        assert_eq!(self.outbox_files(), 0, "{what}");
    }
}

/// Run `f` for every provider, side by side; report every one that fails, not the first
/// only.
fn on_every_provider(f: impl Fn(&str, T) + Sync) {
    on_every_provider_tuned(no_tune, f);
}

fn on_every_provider_tuned(tune: fn(&mut RemoteStoreConfig), f: impl Fn(&str, T) + Sync) {
    let f = &f;
    let failed: Vec<&str> = std::thread::scope(|s| {
        let runs: Vec<_> = every_provider()
            .into_iter()
            .map(|(what, fake)| {
                let run = s.spawn(move || {
                    let t = T::with(fake, &[("S/", b"")], tune);
                    t.wait_steady();
                    f(what, t);
                });
                (what, run)
            })
            .collect();
        runs.into_iter()
            .filter_map(|(what, run)| run.join().is_err().then_some(what))
            .collect()
    });
    assert!(failed.is_empty(), "failed on {failed:?}");
}

#[test]
fn a_write_overtaken_by_another_write_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        fs::write(t.abs("S/v.cbz"), b"second one").unwrap();
        t.assert_kept(what, 2);
        t.assert_outbox_empties(what);
        assert_eq!(fs::read(t.abs("S/v.cbz")).unwrap(), b"second one");
        assert_eq!(t.remote_bytes("S/v.cbz").unwrap(), b"second one");
    });
}

#[test]
fn a_write_deleted_before_its_echo_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        fs::remove_file(t.abs("S/v.cbz")).unwrap();
        t.assert_outbox_empties(what);
        assert!(t.remote_bytes("S/v.cbz").is_none());
    });
}

#[test]
fn a_write_moved_before_its_echo_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap();
        t.assert_outbox_empties(what);
        assert_eq!(t.remote_bytes("S/w.cbz").unwrap(), b"first");
        assert_eq!(fs::read(t.abs("S/w.cbz")).unwrap(), b"first");
    });
}

#[test]
fn a_write_whose_folder_moves_before_its_echo_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        fs::rename(t.abs("S"), t.abs("R")).unwrap();
        t.assert_outbox_empties(what);
        assert_eq!(t.remote_bytes("R/v.cbz").unwrap(), b"first");
    });
}

#[test]
fn a_write_whose_folder_is_deleted_before_its_echo_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::create_dir(t.abs("S/In")).unwrap();
        fs::write(t.abs("S/In/v.cbz"), b"first").unwrap();
        fs::remove_dir_all(t.abs("S")).unwrap();
        t.assert_outbox_empties(what);
        assert!(t.remote_bytes("S/In/v.cbz").is_none(), "{what}");
    });
}

#[test]
fn a_write_a_reader_overtakes_leaves_the_outbox() {
    for how in ["replace", "delete", "rename"] {
        on_every_provider(|what, t| {
            fs::write(t.abs("S/v.cbz"), b"first").unwrap();
            t.assert_kept(what, 1);
            let at = format!("{FOLDER}/S/v.cbz");
            match how {
                "replace" => drop(t.fake.reader_put(&at, b"a reader's own")),
                "delete" => t.fake.reader_delete(&at),
                _ => drop(t.fake.reader_rename(&at, &format!("{FOLDER}/S/w.cbz"))),
            }
            // Bunko has not heard of it: the row stays.
            t.assert_kept(what, 1);
            t.assert_outbox_empties(&format!("{what}, {how}"));
        });
    }
}

#[test]
fn a_write_of_the_same_bytes_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"same").unwrap();
        fs::write(t.abs("S/v.cbz"), b"same").unwrap();
        t.assert_outbox_empties(what);
        // Again, once the feed has told of the version.
        fs::write(t.abs("S/v.cbz"), b"same").unwrap();
        t.assert_outbox_empties(what);
    });
}

#[test]
fn a_write_the_feed_shows_before_it_is_committed_leaves_the_outbox() {
    on_every_provider(|what, t| {
        // The answer is slow: the feed brings the new version before the commit.
        let feed = t.s().clone();
        let fake = t.fake.clone();
        t.fake.set_after_hook(Some(Arc::new(move |op: FakeOp| {
            if op == FakeOp::Upload {
                let n = fake.calls(FakeOp::Changes);
                feed.feed().poll_now();
                let t0 = Instant::now();
                while fake.calls(FakeOp::Changes) == n && t0.elapsed() < WAIT {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        })));
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        t.fake.set_after_hook(None);
        t.assert_outbox_empties(what);
        assert_eq!(fs::read(t.abs("S/v.cbz")).unwrap(), b"first");
    });
}

#[test]
fn a_write_from_before_the_cursor_was_lost_leaves_the_outbox() {
    on_every_provider(|what, t| {
        fs::write(t.abs("S/v.cbz"), b"first").unwrap();
        t.fake.lose_cursor();
        t.assert_kept(what, 1);
        t.assert_outbox_empties(what);
    });
}

/// Each version a write waits to hear of is remembered until then, and no longer: the
/// changes Bunko makes of which no write waits for word leave nothing behind.
#[test]
fn nothing_is_remembered_of_settled_writes() {
    on_every_provider(|what, t| {
        for i in 0..5 {
            fs::write(t.abs("S/v.cbz"), format!("take {i}")).unwrap();
        }
        fs::create_dir(t.abs("R")).unwrap();
        fs::rename(t.abs("S/v.cbz"), t.abs("R/w.cbz")).unwrap();
        assert!(t.s().echoes_waiting() > 0, "{what}");
        t.assert_outbox_empties(what);
        fs::remove_file(t.abs("R/w.cbz")).unwrap();
        t.assert_outbox_empties(what);
        assert_eq!(t.s().echoes_waiting(), 0, "{what}");
    });
}

// ---- the outbox budget counts the files that are there ------------------------------

/// The bytes of the files in the outbox folder.
fn outbox_on_disk(t: &T) -> u64 {
    std::fs::read_dir(t.tmp.path().join("cloud/s/outbox"))
        .unwrap()
        .map(|f| f.unwrap().metadata().unwrap().len())
        .sum()
}

#[test]
fn the_disk_report_counts_the_files_that_are_there() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    // An uploaded write holds none, though the feed has yet to show it.
    for i in 0..3 {
        fs::write(t.abs(&format!("S/{i}.cbz")), vec![7u8; 1000]).unwrap();
    }
    assert_eq!((t.s().outbox().len(), outbox_on_disk(&t)), (3, 0));
    assert_eq!(t.s().disk_report().outbox.bytes, 0);
    // A cover the provider refuses holds its bytes, and owes nothing: new OCR work is not
    // held up by it.
    t.fake.fail_next(FakeOp::Upload, BErr::Fatal("no".into()));
    let new = deferred(Origin::Thumbs, Mode::CreateNew);
    t.publish("S/v.webp", &[7u8; 500], new.clone());
    t.idle();
    assert_eq!(outbox_on_disk(&t), 500);
    assert_eq!(t.s().disk_report().outbox.bytes, 500);
    assert_eq!(t.s().outbox_disk_bytes(), 500);
    assert_eq!(t.s().outbox_bytes(), 0);
    assert!(t.s().accepting_claims());
    // The store's own records and the files it is writing count too.
    let records = t.s().disk_report().records.bytes;
    assert!(records > 0);
    std::fs::write(t.tmp.path().join("cloud/s/staging/x"), [0u8; 3000]).unwrap();
    assert!(t.s().disk_report().records.bytes >= records + 3000);
}

#[test]
fn an_uploaded_write_takes_no_room_in_the_outbox() {
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], |c| {
        c.outbox_max_bytes = Some(30);
    });
    t.wait_steady();
    // The feed polls once an hour here: nothing waits for it to make room.
    for i in 0..5 {
        fs::write(t.abs(&format!("S/{i}.cbz")), [i; 20]).unwrap();
        let rel = format!("S/{i}.mokuro");
        t.publish(&rel, &[i; 20], deferred(ocr(), Mode::CreateNew));
        t.idle();
        assert_eq!(t.remote_bytes(&rel).unwrap(), [i; 20]);
        assert_eq!(t.outbox_files(), 0, "after {rel}");
    }
}

// ---- what the store lets go of while it runs (prune.rs) -------------------------------

fn spool_files(t: &T) -> usize {
    std::fs::read_dir(t.tmp.path().join("cloud/s/spool")).map_or(0, |d| d.count())
}

#[test]
fn a_spooled_archive_goes_with_its_file() {
    for how in ["delete", "replace", "reader deletes", "delete the folder"] {
        on_every_provider(|what, t| {
            let what = format!("{what}, {how}");
            let v = t.abs("S/v.cbz");
            t.fake.reader_mkdir(&format!("{FOLDER}/R"));
            t.fake
                .reader_put(&format!("{FOLDER}/S/v.cbz"), &[5u8; 4000]);
            t.fake
                .reader_put(&format!("{FOLDER}/R/other.cbz"), &[6u8; 4000]);
            t.sync_feed();
            let open = t.s().local_path(&v, None).unwrap();
            drop(t.s().local_path(&t.abs("R/other.cbz"), None).unwrap());
            if t.s().cache_stats().spools == 0 {
                // A local folder is read in place.
                return;
            }
            assert_eq!(spool_files(&t), 2, "{what}");
            match how {
                "delete" => fs::remove_file(&v).unwrap(),
                "replace" => fs::write(&v, b"another").unwrap(),
                "delete the folder" => fs::remove_dir_all(t.abs("S")).unwrap(),
                _ => t.fake.reader_delete(&format!("{FOLDER}/S/v.cbz")),
            }
            t.sync_feed();
            // Something still reads it: it stays, whole.
            t.rounds();
            assert_eq!(std::fs::read(open.path()).unwrap(), [5u8; 4000], "{what}");
            drop(open);
            wait_until(&format!("{what}: the archive to go"), || {
                spool_files(&t) == 1
            });
            // The other one's file is still in the library.
            t.rounds();
            assert_eq!(t.s().cache_stats().spools, 1, "{what}");
            assert_eq!(spool_files(&t), 1, "{what}");
        });
    }
}

/// The store looks for rows to prune all the time (a version still must be gone for a day).
fn prune_often(c: &mut RemoteStoreConfig) {
    c.prune_every = Duration::from_millis(20);
}

impl T {
    fn state_db(&self) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        c.busy_timeout(WAIT).unwrap();
        c
    }

    fn rows(&self, sql: &str) -> i64 {
        self.state_db().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Every row was written long ago.
    fn age_rows(&self) {
        self.state_db()
            .execute_batch("UPDATE ledger SET at = 1; UPDATE outbox SET created_at = 1;")
            .unwrap();
    }

    /// Every version that is missing now has been missing for long.
    fn age_absences(&self) {
        self.row_looks();
        self.state_db()
            .execute_batch("UPDATE absent SET since = 1")
            .unwrap();
    }

    /// The file's version as the provider has it now.
    fn remote_version(&self, rel: &str) -> (String, String) {
        let n = self.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap();
        (n.pid, n.cver)
    }

    fn in_ledger(&self, v: &(String, String)) -> bool {
        self.state_db()
            .query_row(
                "SELECT COUNT(*) FROM ledger WHERE pid = ?1 AND cver = ?2",
                [&v.0, &v.1],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }
}

#[test]
fn ledger_rows_of_versions_that_are_gone_are_pruned_and_the_others_kept() {
    for (what, fake) in every_provider() {
        let mut t = T::with(fake, &[("S/", b"")], prune_often);
        t.wait_steady();
        for (name, body) in [("gone", "1"), ("again", "1"), ("again", "2"), ("kept", "1")] {
            let at = t.abs(&format!("S/{name}.mokuro"));
            fs::write(at, format!("{name} {body}")).unwrap();
        }
        let (again, kept) = (
            t.remote_version("S/again.mokuro"),
            t.remote_version("S/kept.mokuro"),
        );
        fs::remove_file(t.abs("S/gone.mokuro")).unwrap();
        // A result waits to replace `kept`: its base is a version the row answers for.
        t.gate(false);
        let base = fs::metadata(t.abs("S/kept.mokuro"))
            .unwrap()
            .version()
            .cloned();
        t.publish(
            "S/kept.mokuro",
            b"kept 2",
            deferred(ocr(), Mode::Replace { base }),
        );
        t.sync_feed();
        // How old a row is says nothing: its version is missing only since now.
        t.age_rows();
        t.row_looks();
        let young = t.rows("SELECT COUNT(*) FROM ledger");
        assert!(young >= 4, "{what}: {young}");
        t.age_absences();
        wait_until("old rows to go", || {
            t.rows("SELECT COUNT(*) FROM ledger") < young
        });
        t.row_looks();
        assert_eq!(t.rows("SELECT COUNT(*) FROM absent"), 0, "{what}");
        assert_eq!(t.rows("SELECT COUNT(*) FROM ledger"), 2, "{what}");
        assert!(t.in_ledger(&again) && t.in_ledger(&kept), "{what}");
        assert!(fs::metadata(t.abs("S/again.mokuro")).unwrap().own());
        // What the rows answer for still works: the result replaces the version it was
        // made from, and a restart knows its own files.
        t.gate(true);
        t.idle();
        assert_eq!(t.remote_bytes("S/kept.mokuro").unwrap(), b"kept 2");
        assert!(t.hooks.discarded.lock().is_empty(), "{what}");
        t.stop();
        t.start();
        t.wait_steady();
        for f in ["S/again.mokuro", "S/kept.mokuro"] {
            assert!(fs::metadata(t.abs(f)).unwrap().own(), "{what}: {f}");
        }
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    }
}

/// A file that goes and comes back: the day starts over, and Bunko still knows its own.
#[test]
fn a_version_that_comes_back_is_not_forgotten() {
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], prune_often);
    t.wait_steady();
    fs::write(t.abs("S/v.mokuro"), b"1").unwrap();
    let v = t.remote_version("S/v.mokuro");
    t.sync_feed();
    let missing = || t.rows("SELECT COUNT(*) FROM absent");
    let at = format!("{FOLDER}/S/v.mokuro");
    for _ in 0..2 {
        t.age_rows();
        let pid = t.fake.reader_detach(&at);
        t.sync_feed();
        wait_until("it to be missed", || missing() == 1);
        t.row_looks();
        assert!(t.in_ledger(&v), "missing only since now");
        t.fake.reader_attach(&pid, &at);
        t.sync_feed();
        wait_until("it to be seen again", || missing() == 0);
    }
    assert_eq!(t.remote_version("S/v.mokuro"), v);
    assert!(fs::metadata(t.abs("S/v.mokuro")).unwrap().own());
}

/// While the provider cannot be heard the index may be behind: nothing is pruned on what
/// it says.
#[test]
fn nothing_is_pruned_before_the_feed_has_caught_up() {
    let mut t = T::with(FakeBackend::drive_like(), &[("S/", b"")], prune_often);
    t.wait_steady();
    fs::write(t.abs("S/v.mokuro"), b"1").unwrap();
    fs::write(t.abs("S/v.mokuro"), b"2").unwrap();
    t.sync_feed();
    t.age_rows();
    t.age_absences();
    t.stop();
    // Known to be missing for long, and one more that was not looked for yet.
    t.state_db()
        .execute_batch(
            "INSERT INTO ledger(pid, cver, at) VALUES('p', 'c', 1), ('q', 'c', 1); \
             INSERT INTO absent(pid, cver, since) VALUES('p', 'c', 1);",
        )
        .unwrap();
    let missing = t.rows("SELECT COUNT(*) FROM absent");
    let before = t.rows("SELECT COUNT(*) FROM ledger");
    // The change feed answers only later.
    let open = Arc::new(AtomicBool::new(false));
    let gate = open.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op: FakeOp| {
        let t0 = Instant::now();
        while op == FakeOp::Changes && !gate.load(Ordering::Acquire) && t0.elapsed() < WAIT {
            std::thread::sleep(Duration::from_millis(5));
        }
    })));
    t.start();
    t.rounds();
    assert_eq!(t.s().housekeeping().1, 0);
    assert_eq!(t.rows("SELECT COUNT(*) FROM ledger"), before);
    assert_eq!(t.rows("SELECT COUNT(*) FROM absent"), missing);
    open.store(true, Ordering::Release);
    wait_until("the prune", || {
        t.rows("SELECT COUNT(*) FROM ledger") < before
    });
}

/// What was in a deleted folder is forgotten with it, below it too; what is still there,
/// and a folder that comes back, is not.
#[test]
fn the_index_forgets_what_was_in_a_deleted_folder() {
    on_every_provider_tuned(prune_often, |what, t| {
        for d in ["Gone", "Gone/In", "Kept", "Back"] {
            fs::create_dir(t.abs(d)).unwrap();
        }
        for f in ["Gone/a.cbz", "Gone/In/b.cbz", "Kept/c.cbz", "Back/d.cbz"] {
            fs::write(t.abs(f), f.as_bytes()).unwrap();
        }
        t.sync_feed();
        fs::remove_dir_all(t.abs("Gone")).unwrap();
        fs::remove_dir_all(t.abs("Back")).unwrap();
        let count = || {
            let db = t.tmp.path().join("cloud/s/index.sqlite");
            let c = rusqlite::Connection::open(db).unwrap();
            c.busy_timeout(WAIT).unwrap();
            c.query_row("SELECT COUNT(*) FROM node WHERE eid IS NULL", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        };
        t.sync_feed();
        wait_until(&format!("{what}: no row without a place"), || {
            t.s().feed().poll_now();
            count() == 0
        });
        assert_eq!(fs::read(t.abs("Kept/c.cbz")).unwrap(), b"Kept/c.cbz");
        // The folder comes back, by another hand, with a file in it.
        t.fake.reader_mkdir(&format!("{FOLDER}/Back"));
        t.fake.reader_put(&format!("{FOLDER}/Back/d.cbz"), b"again");
        t.sync_feed();
        assert_eq!(fs::read(t.abs("Back/d.cbz")).unwrap(), b"again", "{what}");
        assert!(!fs::exists(t.abs("Gone")), "{what}");
    });
}

#[test]
fn what_bunko_makes_again_or_of_a_deleted_volume_is_no_lost_write() {
    let t = T::with(FakeBackend::drive_like(), &[("S/", b"")], prune_often);
    t.wait_steady();
    t.gate(false);
    let new = |o| deferred(o, Mode::CreateNew);
    t.publish("S/v.webp", b"cover", new(Origin::Thumbs));
    t.publish("S/series.json", b"{}", new(Origin::Compiler));
    t.publish("S/v.mokuro", b"ocr", new(ocr()));
    // What an older build left for such files, and one it settled.
    {
        let db = t.state_db();
        for (path, resolved) in [
            ("Old/v.webp", 0),
            ("Old/series.json", 0),
            ("Old/v.mokuro", 0),
            ("Old/x.mokuro", 1),
        ] {
            db.execute(
                "INSERT INTO conflict(kind, path, detail, first_seen, resolved) VALUES('lost-write', ?1, \
                 'its destination was deleted before it was uploaded', 1, ?2)",
                rusqlite::params![path, resolved],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO conflict(kind, path, detail, first_seen) \
             VALUES('lost-write', 'Real/v.json', 'the file is gone', 1)",
            [],
        )
        .unwrap();
    }
    fs::remove_dir_all(t.abs("S")).unwrap();
    wait_until("the settled rows to go", || {
        t.rows("SELECT COUNT(*) FROM conflict") == 1
    });
    // Another kind of loss stays.
    let told = t.s().conflicts();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].1, "Real/v.json");
    assert!(t.s().outbox().is_empty());
    assert!(t.hooks.failed.lock().is_empty());
}

/// The same when the folder is found gone only as the file is sent.
#[test]
fn a_derived_file_whose_folder_is_gone_when_it_is_sent_is_no_lost_write() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/", b"")]);
    t.wait_steady();
    t.gate(false);
    let new = |o| deferred(o, Mode::CreateNew);
    t.publish("S/series.json", b"{}", new(Origin::Status));
    t.publish("S/v.mokuro", b"ocr", new(ocr()));
    t.fake.reader_delete(&format!("{FOLDER}/S"));
    t.gate(true);
    t.idle();
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    assert!(t.hooks.failed.lock().is_empty());
}

/// The row of a `series.json` that gave up is read by the look for a harmless race: it
/// stands as long as its report does, one per file, across a restart.
#[test]
fn the_row_of_a_compile_that_gave_up_goes_with_its_report() {
    let mut t = T::with(FakeBackend::drive_like(), &[("S/", b"")], prune_often);
    t.wait_steady();
    for _ in 0..3 {
        t.gate(false);
        t.publish(
            "S/series.json",
            b"{}",
            deferred(Origin::Compiler, Mode::Replace { base: None }),
        );
        // The feed has not told of the folder that takes the name.
        t.fake.reader_mkdir(&format!("{FOLDER}/S/series.json"));
        t.gate(true);
        t.idle();
        let ob = t.s().outbox();
        assert_eq!(ob.len(), 1, "{ob:?}");
        assert_eq!(ob[0].state, "CONFLICT");
        assert_eq!(t.outbox_files(), 0);
        t.fake.reader_delete(&format!("{FOLDER}/S/series.json"));
    }
    t.stop();
    t.start();
    t.row_looks();
    assert_eq!(t.s().outbox().len(), 1);
    assert_eq!(t.s().conflicts().len(), 1, "{:?}", t.s().conflicts());
    assert_eq!(t.s().dismiss_conflicts(None).unwrap(), 1);
    wait_until("the row to go", || t.s().outbox().is_empty());
}

// ---- every write leaves the outbox (`outbox::exit`) -----------------------------------

const TOO_LARGE: BErr = BErr::TooLarge;

fn refusal() -> BErr {
    BErr::Fatal("no such thing here".into())
}

/// What grows when something has no way out: `(name, count)`.
fn counts(t: &T) -> Vec<(&'static str, i64)> {
    let dir = t.tmp.path().join("cloud/s");
    let files = |d: &str| std::fs::read_dir(dir.join(d)).unwrap().count() as i64;
    vec![
        ("ops", t.s().outbox().len() as i64),
        ("outbox rows", t.rows("SELECT COUNT(*) FROM outbox")),
        ("outbox files", files("outbox")),
        ("staging files", files("staging")),
        ("submission files", files("submissions")),
        ("local rows", t.rows("SELECT COUNT(*) FROM local_row")),
        ("echoes", t.s().echoes_waiting() as i64),
        ("conflicts", t.s().conflicts().len() as i64),
        ("outbox bytes", t.s().outbox_disk_bytes() as i64),
    ]
}

/// One round of everything that ends a write, over the same few names.
fn churn(t: &T, round: usize) {
    let new = |o| deferred(o, Mode::CreateNew);
    let any = |o| deferred(o, Mode::Replace { base: None });
    // Every round's bytes are others of the same length.
    let body = |what: &str| format!("{what} {round:04}").into_bytes();
    let refused = |e: BErr, rel: &str, w: WriteIntent| {
        t.fake.fail_next(FakeOp::Upload, e);
        t.publish(rel, &body(rel), w);
        t.idle();
    };
    // Landed: overtaken, the same bytes again, moved, deleted.
    fs::write(t.abs("S/v.cbz"), body("one")).unwrap();
    fs::write(t.abs("S/v.cbz"), body("two")).unwrap();
    fs::write(t.abs("S/v.cbz"), body("two")).unwrap();
    fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap();
    fs::remove_file(t.abs("S/w.cbz")).unwrap();
    // A folder with writes under way in it, deleted.
    fs::create_dir(t.abs("R")).unwrap();
    fs::write(t.abs("R/a.cbz"), body("a")).unwrap();
    t.gate(false);
    t.publish("R/a.mokuro", &body("a"), new(ocr()));
    t.publish("R/a.webp", &body("a"), new(Origin::Thumbs));
    t.publish("R/series.json", &body("a"), any(Origin::Compiler));
    fs::remove_dir_all(t.abs("R")).unwrap();
    // A result whose archive a reader deletes, and one whose sidecar a reader makes.
    t.fake
        .reader_put(&format!("{FOLDER}/S/gone.cbz"), &body("g"));
    t.sync_feed();
    t.publish("S/gone.mokuro", &body("g"), new(ocr()));
    t.publish("S/theirs.mokuro", &body("o"), new(ocr()));
    t.fake.reader_delete(&format!("{FOLDER}/S/gone.cbz"));
    t.fake
        .reader_put(&format!("{FOLDER}/S/theirs.mokuro"), &body("t"));
    t.gate(true);
    t.idle();
    t.fake.reader_delete(&format!("{FOLDER}/S/theirs.mokuro"));
    t.sync_feed();
    // Refused for good: a client's upload, a result, a cover, a compiled file.
    t.fake.fail_next(FakeOp::Upload, TOO_LARGE);
    fs::write(t.abs("S/big.cbz"), body("big")).unwrap_err();
    refused(refusal(), "S/r.mokuro", new(ocr()));
    refused(BErr::NameConflict, "S/r.mokuro", new(ocr()));
    refused(refusal(), "S/r.webp", new(Origin::Thumbs));
    refused(refusal(), "S/series.json", any(Origin::Compiler));
    // A folder takes the name of a compiled file.
    t.gate(false);
    t.publish("Q/series.json", &body("q"), any(Origin::Compiler));
    t.fake.reader_mkdir(&format!("{FOLDER}/Q/series.json"));
    t.gate(true);
    t.idle();
    t.fake.reader_delete(&format!("{FOLDER}/Q/series.json"));
}

/// Nothing a write leaves behind grows with the number of writes: a mix of everything
/// that ends one leaves as much after three times the rounds.
#[test]
fn three_times_the_writes_leave_no_more_behind() {
    on_every_provider_tuned(
        |c| {
            prune_often(c);
            no_grace(c);
        },
        |what, t| {
            t.fake.reader_mkdir(&format!("{FOLDER}/Q"));
            t.sync_feed();
            let settled = |t: &T| {
                t.sync_feed();
                wait_until(&format!("{what}: the landed writes to settle"), || {
                    t.s().outbox().iter().all(|o| o.state != "COMMITTED")
                        && t.s().echoes_waiting() == 0
                });
                counts(t)
            };
            (0..3).for_each(|i| churn(&t, i));
            let first = settled(&t);
            (3..9).for_each(|i| churn(&t, i));
            let then = settled(&t);
            assert_eq!(first, then, "{what}: {:?}", t.s().outbox());
            // What stays: the refused cover and compiled file, one each, and the compile
            // that gave up on the folder.
            let mut left: Vec<_> = t
                .s()
                .outbox()
                .into_iter()
                .map(|o| (o.dest, o.state))
                .collect();
            left.sort_unstable();
            let want = [
                ("Q/series.json", "CONFLICT"),
                ("S/r.webp", "FAILED"),
                ("S/series.json", "FAILED"),
            ];
            let left: Vec<_> = left.iter().map(|(d, s)| (d.as_str(), *s)).collect();
            assert_eq!(left, want, "{what}");
        },
    );
}

#[test]
fn an_upload_refused_for_good_leaves_nothing() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    for e in [TOO_LARGE, refusal(), BErr::InvalidName] {
        t.fake.fail_next(FakeOp::Upload, e);
        fs::write(t.abs("S/v.cbz"), vec![1u8; 1 << 20]).unwrap_err();
        assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0));
    }
    // The client had the error: nothing for the admin to read.
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    t.stop();
    t.start();
    assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0));
}

/// The bytes a write was given go back when the write cannot be recorded (a full disk).
#[test]
fn a_write_that_cannot_be_recorded_leaves_the_bytes_with_its_writer() {
    let t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let index = rusqlite::Connection::open(t.tmp.path().join("cloud/s/index.sqlite")).unwrap();
    index.busy_timeout(WAIT).unwrap();
    let fail = |table: &str| {
        format!(
            "CREATE TRIGGER full BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL, 'full'); END"
        )
    };
    let sync = WriteIntent::new(Mode::CreateNew, Origin::Admin, Durability::Sync);
    let late = deferred(ocr(), Mode::CreateNew);
    for (db, table, w) in [
        (t.state_db(), "outbox", &sync),
        (t.state_db(), "outbox", &late),
        (index, "entry", &late),
    ] {
        db.execute_batch(&fail(table)).unwrap();
        let src = t.local("result", b"an hour of work");
        fs::publish(&src, t.abs("S/v.mokuro"), w).unwrap_err();
        assert_eq!(std::fs::read(&src).unwrap(), b"an hour of work", "{table}");
        assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0), "{table}");
        assert_eq!(t.rows("SELECT COUNT(*) FROM outbox"), 0, "{table}");
        db.execute_batch("DROP TRIGGER full").unwrap();
    }
    let src = t.local("result", b"an hour of work");
    fs::publish(&src, t.abs("S/v.mokuro"), &late).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/v.mokuro").unwrap(), b"an hour of work");
}

/// A result that was taken and never lands is told to the server, which redoes the volume
/// at its own pace. Nothing of it stays.
#[test]
fn a_result_the_provider_refuses_is_told_and_forgotten() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    // Refused outright, and a name taken by something no listing shows.
    for (n, e) in [refusal(), TOO_LARGE, BErr::NameConflict]
        .into_iter()
        .enumerate()
    {
        t.fake.fail_next(FakeOp::Upload, e);
        t.publish("S/v.mokuro", b"ocr", deferred(ocr(), Mode::CreateNew));
        t.idle();
        wait_until("word of it", || t.hooks.failed.lock().len() == n + 1);
        assert_eq!(t.hooks.failed.lock()[n].0, t.abs("S/v.mokuro"));
        assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0));
        assert!(!fs::exists(t.abs("S/v.mokuro")));
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    }
}

/// A refused status file is written again when due, so it leaves neither its bytes nor a
/// report, which would be back seconds after it was dismissed.
#[test]
fn a_refused_status_file_leaves_nothing() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.fake.fail_next(FakeOp::Upload, refusal());
    let queue = deferred(Origin::Status, Mode::Replace { base: None });
    t.publish("S/.mokuro-series-queue.json", b"{}", queue);
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 1);
    assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0));
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
}

/// What older builds kept: a start lets it go, but for the newest refusal of a file that
/// is still of use, and an upload's bytes: they may be the only copy, so they stay until
/// the admin has read of them.
#[test]
fn a_start_drops_the_dead_writes_of_older_builds() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    t.stop();
    {
        let db = t.state_db();
        let rows = [
            ("S/v.mokuro", "ocr:c1", "deferred", "FAILED"),
            ("S/v.mokuro", "ocr:c2", "deferred", "FAILED"),
            ("S/v.mokuro", "ocr:c3", "deferred", "CONFLICT"),
            ("S/v.cbz", "dav:u", "sync", "FAILED"),
            ("S/v.cbz", "dav:u", "sync", "CONFLICT"),
            ("S/v.webp", "thumbs", "deferred", "FAILED"),
            ("S/v.webp", "thumbs", "deferred", "FAILED"),
            ("S/series.json", "compiler", "deferred", "CONFLICT"),
        ];
        for (i, (dest, origin, durability, state)) in rows.into_iter().enumerate() {
            let id = 1000 + i as i64;
            db.execute(
                "INSERT INTO outbox(op_id, seq, kind, dest, mode, origin, durability, staged, sha256, \
                 size, state, created_at) VALUES(?1, ?2, 'put', ?3, 'create', ?4, ?5, ?1, ?6, 3, ?7, 1)",
                rusqlite::params![
                    id.to_string(),
                    id,
                    dest,
                    origin,
                    durability,
                    "0".repeat(64),
                    state
                ],
            )
            .unwrap();
            if state == "FAILED" {
                std::fs::write(t.tmp.path().join(format!("cloud/s/outbox/{id}")), b"old").unwrap();
                db.execute(
                    "INSERT INTO conflict(kind, path, detail, first_seen) VALUES('failed-op', ?1, 'no', 1)",
                    [dest],
                )
                .unwrap();
            }
        }
    }
    let told = |t: &T, path: &str| {
        let c = t.s().conflict_page(9).1.into_iter();
        c.filter(|c| c.path == path)
            .map(|c| c.id)
            .collect::<Vec<_>>()
    };
    for _ in 0..2 {
        t.start();
        let ob = t.s().outbox();
        let left: Vec<_> = ob.iter().map(|o| (o.id, o.dest.as_str())).collect();
        assert_eq!(left, [(1003, "S/v.cbz"), (1006, "S/v.webp")]);
        assert_eq!(t.outbox_files(), 2);
        // The cover's alone counts against what may be written now.
        assert_eq!(t.s().outbox_disk_bytes(), 3);
        assert_eq!(told(&t, "S/v.cbz").len(), 1);
        assert_eq!(t.s().conflicts().len(), 3, "{:?}", t.s().conflicts());
        t.stop();
    }
    // One an older build did not tell of is told of now.
    t.state_db()
        .execute(
            "UPDATE conflict SET resolved = 1 WHERE path = 'S/v.cbz'",
            [],
        )
        .unwrap();
    t.start();
    // The file goes up after all: that is the end of it.
    let w = deferred(Origin::Thumbs, Mode::CreateNew);
    t.publish("S/v.webp", b"old", w);
    t.idle();
    assert_eq!(t.remote_bytes("S/v.webp").unwrap(), b"old");
    assert_eq!(t.s().conflicts().len(), 1, "{:?}", t.s().conflicts());
    let kept = t.tmp.path().join("cloud/s/outbox/1003");
    assert_eq!(std::fs::read(&kept).unwrap(), b"old");
    assert!(!t.s().refused_paths().contains("S/v.cbz"), "not sent again");
    let out = t.tmp.path().join("out");
    assert_eq!(t.s().export_outbox(&out).unwrap(), [out.join("S/v.cbz")]);
    let id = told(&t, "S/v.cbz")[0];
    assert_eq!(t.s().dismiss_conflicts(Some(id)).unwrap(), 1);
    assert!(!kept.exists());
    t.assert_outbox_empties("the cover landed");
}

/// The provider refuses a cover or a compiled file for good: the same bytes are not sent
/// over and over, one row and one report stand for the file, and the admin can send it
/// again or be done with it.
#[test]
fn a_refused_file_is_sent_again_only_when_it_changes_or_is_asked_for() {
    let mut t = T::with(
        FakeBackend::drive_like(),
        &[("S/v.cbz", b"zip")],
        prune_often,
    );
    t.wait_steady();
    let w = deferred(Origin::Compiler, Mode::Replace { base: None });
    let uploads = |t: &T| t.fake.calls(FakeOp::Upload);
    let one = |t: &T| {
        let (ob, told) = (t.s().outbox(), t.s().conflicts());
        assert_eq!((ob.len(), t.outbox_files(), told.len()), (1, 1, 1));
        assert_eq!((ob[0].state, told[0].0.as_str()), ("FAILED", "failed-op"));
    };
    for _ in 0..3 {
        t.fake.fail_next(FakeOp::Upload, refusal());
        t.publish("S/series.json", b"{\"a\":1}", w.clone());
        t.idle();
        one(&t);
        assert_eq!(uploads(&t), 1);
    }
    // Other bytes are worth a try.
    t.publish("S/series.json", b"{\"a\":2}", w.clone());
    t.idle();
    assert_eq!(uploads(&t), 2);
    one(&t);
    // The admin asks: refused once more, then taken.
    let id = |t: &T| t.s().conflict_page(9).1[0].id;
    assert!(t.s().refused_paths().contains("S/series.json"));
    t.s().retry_conflict(id(&t)).unwrap();
    t.idle();
    assert_eq!(uploads(&t), 3);
    one(&t);
    t.s().retry_conflict(id(&t)).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/series.json").unwrap(), b"{\"a\":2}");
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    t.assert_outbox_empties("it landed");
    // Dismissed, it is forgotten: the next write of it is a new one.
    t.fake.fail_next(FakeOp::Upload, refusal());
    t.publish("S/v.webp", b"cover", deferred(Origin::Thumbs, w.mode));
    t.idle();
    one(&t);
    assert_eq!(t.s().dismiss_conflicts(Some(id(&t))).unwrap(), 1);
    assert_eq!((t.outbox_files(), t.s().outbox().len()), (0, 0));
    assert!(t.s().conflicts().is_empty());
    // A restart gives the file another chance; with its folder gone it goes too.
    let any = deferred(Origin::Thumbs, Mode::Replace { base: None });
    t.fake.fail_next(FakeOp::Upload, refusal());
    t.publish("S/v.webp", b"cover", any.clone());
    t.idle();
    t.stop();
    t.start();
    t.wait_steady();
    one(&t);
    let n = uploads(&t);
    t.fake.fail_next(FakeOp::Upload, refusal());
    t.publish("S/v.webp", b"cover", any);
    t.idle();
    assert_eq!(uploads(&t), n + 1);
    one(&t);
    fs::remove_dir_all(t.abs("S")).unwrap();
    t.sync_feed();
    wait_until("the cover to go with its folder", || {
        t.s().outbox().is_empty() && t.s().conflicts().is_empty()
    });
    assert_eq!(t.outbox_files(), 0);
}

// ---- an OCR result and its archive ----------------------------------------------------

/// The archive goes while the result waits: the waiting write is dropped, though nothing
/// may be sent yet.
#[test]
fn a_waiting_result_goes_with_its_archive() {
    on_every_provider_tuned(no_grace, |what, t| {
        for v in ["v", "kept"] {
            t.fake
                .reader_put(&format!("{FOLDER}/S/{v}.cbz"), v.as_bytes());
        }
        t.sync_feed();
        t.gate(false);
        for v in ["v", "kept"] {
            let rel = format!("S/{v}.mokuro");
            t.publish(&rel, b"ocr", deferred(ocr(), Mode::CreateNew));
        }
        t.fake.reader_delete(&format!("{FOLDER}/S/v.cbz"));
        t.sync_feed();
        wait_until(&format!("{what}: the result to go"), || {
            t.s().outbox().len() == 1
        });
        assert_eq!(t.outbox_files(), 1, "{what}");
        assert!(!fs::exists(t.abs("S/v.mokuro")), "{what}");
        t.gate(true);
        t.idle();
        assert_eq!(t.remote_bytes("S/kept.mokuro").unwrap(), b"ocr", "{what}");
        assert!(t.remote_bytes("S/v.mokuro").is_none(), "{what}");
        assert!(t.s().conflicts().is_empty(), "{what}");
        assert!(t.hooks.failed.lock().is_empty(), "{what}");
    });
}

/// The archive went while Bunko was away: the outbox and the feed start together, and the
/// result must not be sent before the feed has told.
#[test]
fn a_result_is_not_sent_before_the_feed_has_caught_up() {
    for (what, fake) in every_provider() {
        let mut t = T::with(fake, &[("S/v.cbz", b"zip")], no_grace);
        t.wait_steady();
        t.gate(false);
        t.publish("S/v.mokuro", b"ocr", deferred(ocr(), Mode::CreateNew));
        t.stop();
        // Its worker still asks the gate until it has ended.
        wait_until("the first store's end", || Arc::strong_count(&t.open) == 1);
        t.fake.reader_delete(&format!("{FOLDER}/S/v.cbz"));
        t.gate(true);
        let open = Arc::new(AtomicBool::new(false));
        let gate = open.clone();
        t.fake.set_call_hook(Some(Arc::new(move |op: FakeOp| {
            let t0 = Instant::now();
            while op == FakeOp::Changes && !gate.load(Ordering::Acquire) && t0.elapsed() < WAIT {
                std::thread::sleep(Duration::from_millis(5));
            }
        })));
        t.start();
        t.rounds();
        assert_eq!(t.fake.calls(FakeOp::Upload), 0, "{what}");
        assert_eq!(t.s().outbox().len(), 1, "{what}: it waits");
        open.store(true, Ordering::Release);
        t.fake.set_call_hook(None);
        wait_until(&format!("{what}: the result to go"), || {
            t.s().outbox().is_empty()
        });
        assert_eq!(t.fake.calls(FakeOp::Upload), 0, "{what}");
        assert!(t.remote_bytes("S/v.mokuro").is_none(), "{what}");
    }
}

/// An archive that is away for a moment (a rename: the sidecar's follows) costs no result.
#[test]
fn a_result_waits_for_an_archive_that_comes_back() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    t.publish("S/v.mokuro", b"ocr", deferred(ocr(), Mode::CreateNew));
    fs::rename(t.abs("S/v.cbz"), t.abs("S/w.cbz")).unwrap();
    t.gate(true);
    t.rounds();
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    assert_eq!(t.s().outbox().len(), 1);
    fs::rename(t.abs("S/w.cbz"), t.abs("S/v.cbz")).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/v.mokuro").unwrap(), b"ocr");
}

// ---- records and strays ---------------------------------------------------------------

/// Where a replace makes a new node, the version before is deleted for good only if the
/// ledger still says Bunko wrote it: pruning keeps that row however old it is.
#[test]
fn a_pruned_ledger_still_knows_the_version_a_replace_removes() {
    let t = T::with(
        FakeBackend::mega_like().replace_keeps_old().without_push(),
        &[("S/", b"")],
        prune_often,
    );
    t.wait_steady();
    let status = format!("S/{QUEUE_FILE}");
    let mut old = Vec::new();
    for i in 0..3 {
        let w = deferred(Origin::Status, Mode::Replace { base: None });
        t.publish(&status, format!("{{\"v\":{i}}}").as_bytes(), w);
        t.idle();
        wait_until("the version before to go", || {
            t.fake.deleted_log().len() + t.fake.trashed_log().len() == i
        });
        old.push(t.remote_version(&status).0);
        t.sync_feed();
        t.age_rows();
        t.age_absences();
        // Looks at rows that are old enough now.
        t.row_looks();
    }
    old.pop();
    assert_eq!(t.fake.deleted_log(), old);
    assert!(t.fake.trashed_log().is_empty());
    wait_until("the others' rows to go", || {
        t.rows("SELECT COUNT(*) FROM ledger") == 1
    });
}

/// Every file under `dir` with what it holds; a link as what it points at.
fn everything(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let mut all = std::collections::BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let (p, kind) = (e.path(), e.file_type().unwrap());
        if kind.is_symlink() {
            let to = std::fs::read_link(&p).unwrap();
            all.insert(p, to.to_string_lossy().as_bytes().to_vec());
        } else if kind.is_dir() {
            all.insert(p.clone(), Vec::new());
            all.extend(everything(&p));
        } else {
            all.insert(p.clone(), std::fs::read(&p).unwrap());
        }
    }
    all
}

/// Files no row names, which a stop left between a file and its row, are swept: by their
/// exact names, where the store makes them. Everything that only looks like one stays as
/// it is, byte for byte.
#[test]
fn strays_of_a_stop_are_swept_and_nothing_else() {
    let mut t = T::with(FakeBackend::drive_like(), &[("S/", b"")], prune_often);
    t.wait_steady();
    for i in 0..4 {
        fs::write(t.abs("S/v.mokuro"), format!("cached {i}")).unwrap();
    }
    t.assert_outbox_empties("the feed told of them");
    t.stop();
    let dir = t.tmp.path().join("cloud/s");
    let seq = t.rows("SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'outbox_seq'");
    assert!(seq >= 4, "{seq}");
    let old = std::time::SystemTime::now() - Duration::from_secs(7200);
    let put = |rel: &str, bytes: &[u8], old: Option<std::time::SystemTime>| {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        if let Some(at) = old {
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(at).unwrap();
        }
        p
    };
    let sha = |b: &[u8]| hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b));
    let blob = |b: &[u8]| format!("blobs/{}/{}", &sha(b)[..2], sha(b));
    let marker = |boot: &str| format!("lease/marker-{boot}-3.json.tmp");
    let boot = "0123456789abcdef";
    let gone = [
        put(&blob(b"a stray"), b"a stray", Some(old)),
        put(&format!("{}.tmp123", blob(b"half")), b"ha", Some(old)),
        put(&blob(b"never written"), b"", Some(old)),
        put(&marker(boot), b"{", Some(old)),
        put("submissions/7.part", b"{", Some(old)),
        put("outbox/1", b"stray", None),
    ];
    let other = &sha(b"a stray")[2..];
    for (rel, at) in [
        // On their way in, for all the store knows.
        (blob(b"young"), None),
        (marker("fedcba9876543210"), None),
        ("submissions/8.part".into(), None),
        // Other bytes than the name says, another folder, other names.
        (blob(b"other bytes"), Some(old)),
        (format!("blobs/zz/{}", sha(b"a stray")), Some(old)),
        (format!("blobs/00/ff{other}"), Some(old)),
        ("blobs/ab/x.tmp".into(), Some(old)),
        ("blobs/notes.txt".into(), Some(old)),
        (format!("{}.tmpx", blob(b"half")), Some(old)),
        (marker("mine"), Some(old)),
        ("lease/marker.json".into(), Some(old)),
        (format!("submissions/{}", &marker(boot)[6..]), Some(old)),
        ("submissions/notes.part".into(), Some(old)),
        ("submissions/07.part".into(), Some(old)),
        ("submissions/9999.json".into(), Some(old)),
        ("outbox/01".into(), Some(old)),
        ("outbox/1.part".into(), Some(old)),
        ("outbox/2/keep".into(), Some(old)),
        // A number this store never gave out.
        (format!("outbox/{}", seq + 1000), Some(old)),
        ("7.part".into(), Some(old)),
    ] {
        put(&rel, rel.as_bytes(), at);
    }
    #[cfg(unix)]
    {
        let link = |to: &str, at: String| {
            std::fs::create_dir_all(dir.join(&at).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(dir.join(to), dir.join(at)).unwrap();
        };
        put("theirs/f", b"theirs", Some(old));
        link("theirs/f", "outbox/3".into());
        link("theirs/f", marker("ffffffffffffffff"));
        link("theirs/f", "submissions/9.part".into());
        link("theirs/f", blob(b"linked"));
        // A whole folder of the cache that is somewhere else.
        let far = sha(b"far");
        if !dir.join("blobs").join(&far[..2]).exists() {
            put(&format!("theirs/far/{far}"), b"far", Some(old));
            link("theirs/far", format!("blobs/{}", &far[..2]));
        }
    }
    // A write this build cannot read (a newer one's) is still owed.
    t.state_db()
        .execute(
            "INSERT INTO outbox(op_id, seq, kind, dest, mode, origin, durability, staged, size, state, \
             created_at) VALUES(?1, ?1, 'graft', 'S/v.cbz', 'create', 'dav', 'sync', ?1, 4, 'STAGED', 1)",
            [seq + 1],
        )
        .unwrap();
    put(&format!("outbox/{}", seq + 1), b"owed", Some(old));
    let mine = |dir: &Path| -> std::collections::BTreeMap<_, _> {
        let mut all = std::collections::BTreeMap::new();
        for d in ["blobs", "lease", "submissions", "outbox"] {
            all.extend(everything(&dir.join(d)));
        }
        #[cfg(unix)]
        all.extend(everything(&dir.join("theirs")));
        all
    };
    let mut want = mine(&dir);
    for g in &gone {
        assert!(want.remove(g).is_some(), "{}", g.display());
    }
    let same = |now: std::collections::BTreeMap<PathBuf, Vec<u8>>| {
        for p in want.keys().chain(now.keys()) {
            assert_eq!(now.get(p), want.get(p), "{}", p.display());
        }
    };
    t.start();
    t.wait_steady();
    // One of the blob cache's 256 folders is looked at in a round of the worker.
    wait_until("the look at every folder", || {
        t.s().outbox();
        t.s().wake_worker();
        t.s().housekeeping().0 > 257
    });
    same(mine(&dir));
    // A file that could not be deleted with its op goes while the store runs too.
    let stray = put("outbox/1", b"stray", None);
    wait_until("the stray upload to go", || !stray.exists());
    t.row_looks();
    same(mine(&dir));
    assert_eq!(std::fs::read(dir.join("7.part")).unwrap(), b"7.part");
}
