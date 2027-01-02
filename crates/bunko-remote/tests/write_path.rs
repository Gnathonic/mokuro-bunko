//! The RemoteStore write path (plan M2 task 5; spec §3.4, §5.7, §5.8, §5.10; D6, D16,
//! D20, D21, D22): FakeBackend, real temp dirs, real time, driven through
//! `bunko_store::fs` from std threads.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::status::{LeaseEvent, MARKER_NAME, Marker, MarkerState};
use bunko_remote::{
    BErr, Backend, CloudHooks, EngineState, RemoteStore, RemoteStoreConfig, SubmissionResult,
};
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
}

fn no_tune(_: &mut RemoteStoreConfig) {}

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
            let n = self.fake.change_pages();
            self.s().feed().poll_now();
            wait_until("a feed poll", || self.fake.change_pages() > n);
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
        let src = self.local(&rel.replace(['/', '?'], "_"), bytes);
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

/// While the feed fails, a folder that refuses a write still gets its tries, and none of
/// them counts: the storage status names a folder by its counted tries. The pause between
/// two of them grows all the same.
#[test]
fn tries_made_while_offline_are_not_counted_and_grow_apart() {
    let retry_base = Duration::from_millis(100);
    let t = T::with(FakeBackend::webdav_plain(), &[("S/", b"")], |c| {
        c.retry_base = Duration::from_millis(100);
    });
    t.wait_steady();
    t.fake.refuse_writes_in(&[&format!("{FOLDER}/S")]);
    for _ in 0..1000 {
        t.fake
            .fail_next(FakeOp::Changes, BErr::Transient("out".into()));
    }
    wait_until("the store to be offline", || {
        t.s().feed().poll_now();
        t.s().engine_state() == EngineState::Offline
    });
    let t0 = Instant::now();
    t.publish("S/v.mokuro", b"{}", deferred(ocr(), Mode::CreateNew));
    wait_until("more tries than name a folder", || {
        t.fake.calls(FakeOp::Upload) >= 5
    });
    // The pauses before tries 2 to 5, without their jitter.
    let pauses = retry_base * (2 + 4 + 8 + 16);
    assert!(t0.elapsed() >= pauses, "{:?}", t0.elapsed());
    assert_eq!(t.s().engine_state(), EngineState::Offline);
    let ops = t.s().outbox();
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(ops[0].attempts, 0, "{ops:?}");
    assert!(ops[0].last_error.as_deref().unwrap().contains("403"));
}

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
        // The one that arrived is committed, then dropped.
        wait_until("the outbox to be empty", || t.s().outbox().is_empty());
    }
}

// ---- preflight rules ---------------------------------------------------------------

#[test]
fn replay_never_recreates_a_missing_parent() {
    let t = T::new(FakeBackend::drive_like(), &[("S/a.cbz", b"zip")]);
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
    assert_eq!(t.s().outbox()[0].state, "CONFLICT");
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

/// Bunko stops right after the storage took a file or a folder: whoever asked for it heard
/// nothing, and what Bunko knows of it is forgotten once it runs again.
#[test]
fn a_delete_that_a_stop_cut_short_is_heard_of_later() {
    let quick = |cfg: &mut RemoteStoreConfig| {
        let soon = Duration::from_millis(50);
        (cfg.poll_active, cfg.poll_idle, cfg.quiet) = (soon, soon, soon);
    };
    for mk in [FakeBackend::drive_like, FakeBackend::onedrive_like] {
        for rel in ["S/V.cbz", "S/own.cbz", "S"] {
            let files: &[(&str, &[u8])] = &[("S/V.cbz", b"zip"), ("T/W.cbz", b"zip")];
            let mut t = T::with(mk(), files, quick);
            t.wait_steady();
            fs::write(t.abs("S/own.cbz"), b"mine").unwrap();
            let pid = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap().pid;
            t.s()
                .set_failpoint(Some(Arc::new(|at: &str| at == "uploaded")));
            // The feed is behind the outbox, before the stop and after it. The first page is
            // never answered: what is left of the stopped store would still apply it.
            let before = t.fake.hold_page_with(&pid);
            let r = match rel {
                "S" => fs::remove_dir_all(t.abs(rel)),
                _ => fs::remove_file(t.abs(rel)),
            };
            assert!(r.is_err(), "{rel}");
            assert!(
                t.fake.node_at(&format!("{FOLDER}/{rel}")).is_none(),
                "{rel}"
            );
            assert!(before.wait_cut(WAIT), "{rel}: the page before the stop");
            t.stop();
            let after = t.fake.hold_page_with(&pid);
            t.start();
            t.idle();
            assert!(after.wait_cut(WAIT), "{rel}: the page after it");
            assert!(t.hooks.removed.lock().is_empty(), "{rel}");
            drop(after);
            wait_until("the feed", || !t.hooks.removed.lock().is_empty());
            assert_eq!(*t.hooks.removed.lock(), [t.abs(rel)], "{rel}");
            assert!(!fs::exists(t.abs(rel)) && fs::exists(t.abs("T/W.cbz")));
            assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
        }
    }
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
        // Between names only the full fold joins (not a lowercase), the same: one entry moved.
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

    // A name the provider would refuse is no exception: nothing is asked about it (a
    // WebDAV server is asked with files in the library folder), and the answer is that
    // the library is another Bunko's.
    t.fake.refuse_in_new_names("?");
    let calls: [&dyn Fn() -> std::io::Result<()>; 6] = [
        &|| fs::writable(t.abs("S/a?.cbz")),
        &|| fs::takes_name(t.abs("S/a?.cbz")),
        &|| fs::write(t.abs("S/a?.cbz"), b"x"),
        &|| fs::rename(t.abs("S"), t.abs("S?")),
        &|| fs::create_dir(t.abs("S?")),
        &|| fs::create_dir_all(t.abs("T/a?")),
    ];
    for (i, call) in calls.iter().enumerate() {
        let e = call().expect_err("standby");
        assert!(bunko_store::is_unavailable(&e), "{i}: {e}");
    }
    assert_eq!(t.fake.calls(FakeOp::AcceptsName), 0);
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
    t.publish(
        "S/v.mokuro",
        b"ocr result",
        deferred(ocr(), Mode::CreateNew),
    );
    let outbox = t.tmp.path().join("cloud/s/outbox");
    let staged = std::fs::read_dir(&outbox)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(&staged, b"tampered!!").unwrap();
    t.gate(true);
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    assert_eq!(t.s().outbox()[0].state, "FAILED");
    assert!(t.s().conflicts().iter().any(|c| c.0 == "failed-op"));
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

/// A series that is gone from the storage and still listed here: its result is made and
/// lost again each time its job runs. One conflict says so, and one op stays with it.
#[test]
fn a_write_lost_again_and_again_is_noted_once() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.fake.reader_delete(&format!("{FOLDER}/S"));
    for n in 1..=3 {
        t.publish("S/v.mokuro", b"sidecar", deferred(ocr(), Mode::CreateNew));
        t.idle();
        assert_eq!(
            t.s().conflicts(),
            [(
                "lost-write".to_string(),
                "S/v.mokuro".to_string(),
                "the parent folder is gone".to_string()
            )],
            "try {n}"
        );
        let states: Vec<&str> = t.s().outbox().iter().map(|o| o.state).collect();
        assert_eq!(states, ["CONFLICT"], "try {n}");
        assert!(!fs::exists(t.abs("S/v.mokuro")), "try {n}");
    }
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
}

#[test]
fn a_queued_write_never_lands_in_a_replacement_folder() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"zip")]);
    t.wait_steady();
    t.gate(false);
    t.publish("S/v.mokuro", b"sidecar", deferred(ocr(), Mode::CreateNew));
    // The reader deletes the folder and makes a new one by the same name.
    t.fake.reader_delete(&format!("{FOLDER}/S"));
    t.fake.reader_mkdir(&format!("{FOLDER}/S"));
    t.sync_feed();
    t.gate(true);
    t.idle();
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
    assert_eq!(t.s().outbox()[0].state, "CONFLICT");
    assert!(t.fake.node_at(&format!("{FOLDER}/S/v.mokuro")).is_none());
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

/// A write is sent only once its writer has shown it in the library (both staging steps
/// done), and its file is no longer listed once it is removed, also after a restart.
#[test]
fn a_write_being_staged_is_not_sent_before_it_shows() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    let w = deferred(Origin::Thumbs, Mode::CreateNew);
    let cover = t.abs("S/S 1.webp");
    let half = t
        .s()
        .stage_half(&t.local("cover", b"cover"), &cover, &w)
        .unwrap();
    // The worker takes writes in order: the half staged one had its turn.
    t.publish("S/S 2.webp", b"another", w);
    wait_until("the later write", || t.remote_bytes("S/S 2.webp").is_some());
    t.s().stage_rest(half).unwrap();
    t.idle();
    assert_eq!(t.remote_bytes("S/S 1.webp").as_deref(), Some(&b"cover"[..]));
    fs::remove_file(&cover).unwrap();
    assert!(t.remote_bytes("S/S 1.webp").is_none());
    let listed = fs::exists(&cover);
    t.stop();
    t.start();
    t.wait_steady();
    assert_eq!(
        (listed, fs::exists(&cover)),
        (false, false),
        "listed after its removal, and after a restart"
    );
}

/// A pending marker whose op is gone, or has ended in a conflict, goes at the next start;
/// the marker of a write still waiting stays.
#[test]
fn a_pending_marker_without_a_waiting_op_goes_at_the_next_start() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
    t.wait_steady();
    let w = deferred(Origin::Thumbs, Mode::CreateNew);
    t.publish("S/gone.webp", b"cover", w.clone());
    t.publish("S/ended.webp", b"cover", w.clone());
    t.idle();
    t.gate(false);
    t.publish("S/other.webp", b"never sent", w.clone());
    t.publish("S/waiting.webp", b"waiting", w);
    t.stop();
    let db =
        |name: &str| rusqlite::Connection::open(t.tmp.path().join("cloud/s").join(name)).unwrap();
    let state = db("state.sqlite");
    let ended: String = state
        .query_row(
            "UPDATE outbox SET state = 'CONFLICT' WHERE name = 'other.webp' RETURNING op_id",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let index = db("index.sqlite");
    for (name, op) in [("gone.webp", "999"), ("ended.webp", ended.as_str())] {
        let marked = index
            .execute(
                "UPDATE entry SET pending_op = ?1 WHERE name = ?2",
                [op, name],
            )
            .unwrap();
        assert_eq!(marked, 1, "{name}");
    }
    drop((state, index));
    t.start();
    t.wait_steady();
    for name in ["S/gone.webp", "S/ended.webp"] {
        fs::remove_file(t.abs(name)).unwrap();
        assert!(!fs::exists(t.abs(name)), "{name}");
    }
    assert_eq!(fs::read(t.abs("S/waiting.webp")).unwrap(), b"waiting");
}

/// Several writers publish, rename and remove files of their own while the worker sends:
/// no removed file stays listed, and no pending marker is left.
#[test]
fn files_written_renamed_and_removed_at_once_leave_nothing_listed() {
    let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
    t.wait_steady();
    let until = Instant::now() + Duration::from_secs(2);
    std::thread::scope(|s| {
        for n in 0..8 {
            let t = &t;
            s.spawn(move || {
                for i in 0.. {
                    if Instant::now() > until {
                        break;
                    }
                    let (a, b) = (format!("S/{n}-{i}.webp"), format!("S/{n}-{i} b.webp"));
                    t.publish(&a, b"cover", deferred(Origin::Thumbs, Mode::CreateNew));
                    fs::rename(t.abs(&a), t.abs(&b)).unwrap();
                    fs::remove_file(t.abs(&b)).unwrap();
                    assert!(!fs::exists(t.abs(&a)), "{a} is still listed");
                    assert!(!fs::exists(t.abs(&b)), "{b} is still listed");
                }
            });
        }
    });
    t.idle();
    t.stop();
    let index = rusqlite::Connection::open(t.tmp.path().join("cloud/s/index.sqlite")).unwrap();
    let marked: i64 = index
        .query_row(
            "SELECT count(*) FROM entry WHERE pending_op IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marked, 0);
}

/// An op whose staged bytes are gone can never be sent. A Status file is dropped (its
/// writer stages it again); any other write is a lost write, reported with its path as
/// a `lost-write` conflict. None sits FAILED with attempts 0 for good.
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
    assert!(ob.iter().all(|o| o.state != "FAILED"), "{ob:?}");
    assert!(
        ob.iter().all(|o| o.dest != status),
        "the status file is dropped: {ob:?}"
    );
    let conflicts = t.s().conflicts();
    assert!(
        conflicts.iter().all(|(kind, _, _)| kind == "lost-write"),
        "{conflicts:?}"
    );
    let mut lost: Vec<&str> = conflicts.iter().map(|(_, p, _)| p.as_str()).collect();
    lost.sort_unstable();
    assert_eq!(lost, ["S/S 1.mokuro", "catalog.json"], "{conflicts:?}");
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
/// that cannot be read fails the op, which keeps it for a retry or the export.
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
    t.idle();
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ob = t.s().outbox();
    let op = ob
        .iter()
        .find(|o| o.dest == "S/S 1.mokuro")
        .expect("the op stays");
    assert_eq!(op.state, "FAILED", "{ob:?}");
    assert_eq!(
        std::fs::read(&staged).unwrap(),
        b"{\"ocr\":1}",
        "its bytes are kept"
    );
    let conflicts = t.s().conflicts();
    assert!(
        conflicts
            .iter()
            .any(|(kind, path, _)| kind == "failed-op" && path == "S/S 1.mokuro"),
        "{conflicts:?}"
    );
    assert!(
        conflicts.iter().all(|(kind, _, _)| kind != "lost-write"),
        "{conflicts:?}"
    );
    assert_eq!(t.fake.calls(FakeOp::Upload), 0);
}

/// A file the provider holds in a decomposed spelling (`Cafe\u{301}.mokuro`, which the
/// index holds as its NFC `Café.mokuro`) is that name: a replace of it is written into
/// that file, its spelling kept, never beside it as a second file of the same name
/// (which a later DELETE of the name would leave behind).
#[test]
fn a_replace_of_a_decomposed_name_writes_into_that_file() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("S/Caf\u{e9}.cbz", b"zip"),
            ("S/Cafe\u{301}.mokuro", b"old"),
        ],
    );
    t.wait_steady();
    let w = deferred(Origin::Compiler, Mode::Replace { base: None });
    t.publish("S/Caf\u{e9}.mokuro", b"new", w.clone());
    t.idle();
    let nfd = t.remote_named("S", "Cafe\u{301}.mokuro");
    assert_eq!(nfd.len(), 1);
    assert_eq!(t.fake.content(&nfd[0].pid).unwrap(), b"new");
    assert!(t.remote_named("S", "Caf\u{e9}.mokuro").is_empty());
    // Again, now that the index holds the file Bunko wrote.
    t.sync_feed();
    t.publish("S/Caf\u{e9}.mokuro", b"newer", w);
    t.idle();
    let nfd = t.remote_named("S", "Cafe\u{301}.mokuro");
    assert_eq!(nfd.len(), 1);
    assert_eq!(t.fake.content(&nfd[0].pid).unwrap(), b"newer");
    assert!(t.remote_named("S", "Caf\u{e9}.mokuro").is_empty());
}

// ---- The store closes while a write is on its way ---------------------------------

/// Regression: the store closed while the worker was about to hash a write's staged
/// file. The hashing task was cancelled, which was taken for bytes that cannot be read:
/// the write ended FAILED (a status file's was dropped) and was never sent, its bytes
/// still there. A closing store gives nothing up: the write is as it was, and the next
/// start sends it.
///
/// `drive: local file: background task failed` is what a driver reports in the same
/// moment for the file it is about to send (`tokio::fs` runs on the same tasks).
#[test]
fn a_write_is_not_given_up_because_the_store_closes() {
    let status = format!("S/{QUEUE_FILE}");
    for (at, rel, origin) in [
        ("the hash of the staged file", "S/S 1.mokuro", ocr()),
        ("a status file's hash", status.as_str(), Origin::Status),
        ("the upload", "S/S 1.mokuro", ocr()),
    ] {
        let mut t = T::new(FakeBackend::drive_like(), &[("S/S 1.cbz", b"zip")]);
        t.wait_steady();
        t.gate(false);
        let w = deferred(origin, Mode::Replace { base: None });
        t.publish(rel, b"{\"v\":1}", w);
        // The worker stops where `at` says until the store is closed.
        let (reached, wait_reached) = std::sync::mpsc::channel::<()>();
        let (closed, wait_closed) = std::sync::mpsc::channel::<()>();
        let (reached, wait_closed) = (Mutex::new(reached), Mutex::new(wait_closed));
        let hold = move || {
            let _ = reached.lock().send(());
            let _ = wait_closed.lock().recv_timeout(WAIT);
        };
        if at == "the upload" {
            t.fake.fail_next(
                FakeOp::Upload,
                bunko_remote::BErr::Fatal("drive: local file: background task failed".into()),
            );
            t.fake.set_call_hook(Some(Arc::new(move |op| {
                if op == FakeOp::Upload {
                    hold();
                }
            })));
        } else {
            t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                if p == "UPLOADING" {
                    hold();
                }
                false
            })));
        }
        t.gate(true);
        wait_reached.recv_timeout(WAIT).expect(at);
        t.stop();
        t.fake.set_call_hook(None);
        closed.send(()).unwrap();
        // The worker's last run ends within this poll of its task.
        std::thread::sleep(Duration::from_millis(300));
        let sent = t.fake.calls(FakeOp::Upload);
        t.start();
        t.wait_steady();
        t.idle();
        let outbox = t.s().outbox();
        assert_eq!(
            t.remote_bytes(rel).as_deref(),
            Some(&b"{\"v\":1}"[..]),
            "{at}: {outbox:?}"
        );
        assert_eq!(t.fake.calls(FakeOp::Upload), sent + 1, "{at}");
        assert!(outbox.iter().all(|o| o.attempts == 0), "{at}: {outbox:?}");
        assert!(
            t.s().conflicts().is_empty(),
            "{at}: {:?}",
            t.s().conflicts()
        );
    }
}

/// The same for a replaced version (MEGA: every replace makes a new node): the store
/// closed while its removal waited for a cancelled task. That was taken for a refusal:
/// the write ended, and the old file stayed beside the new one for good.
#[test]
fn a_replaced_version_is_still_removed_after_the_store_closed() {
    let mut t = T::new(
        FakeBackend::mega_like().replace_keeps_old(),
        &[("S/", b""), ("S/S 1.mokuro", b"old")],
    );
    t.wait_steady();
    let old = t.remote_named("S", "S 1.mokuro").remove(0).pid;
    let (reached, wait_reached) = std::sync::mpsc::channel::<()>();
    let (closed, wait_closed) = std::sync::mpsc::channel::<()>();
    let (reached, wait_closed) = (Mutex::new(reached), Mutex::new(wait_closed));
    t.fake.fail_next(
        FakeOp::Trash,
        bunko_remote::BErr::Fatal("mega: background task failed".into()),
    );
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Trash {
            let _ = reached.lock().send(());
            let _ = wait_closed.lock().recv_timeout(WAIT);
        }
    })));
    let w = deferred(Origin::Dav { user: None }, Mode::Replace { base: None });
    t.publish("S/S 1.mokuro", b"new", w);
    wait_reached.recv_timeout(WAIT).expect("the removal");
    t.stop();
    t.fake.set_call_hook(None);
    closed.send(()).unwrap();
    // The worker's last run ends within this poll of its task.
    std::thread::sleep(Duration::from_millis(300));
    assert!(t.fake.content(&old).is_some(), "not removed yet");
    t.start();
    t.wait_steady();
    wait_until("the replaced version removed", || {
        t.remote_named("S", "S 1.mokuro").len() == 1
    });
    assert!(t.fake.trashed_log().contains(&old));
    assert_eq!(t.remote_bytes("S/S 1.mokuro").as_deref(), Some(&b"new"[..]));
    t.idle();
}

// ---- A folder with something in it that no listing shows ----------------------------

/// A client's delete of a folder is refused while something would go with it that nobody was
/// shown: where the index shows no file in the folder or below it, and, on a storage that
/// deletes for good, where it shows some. Nothing is removed then.
#[test]
fn a_folder_is_not_deleted_with_an_unlisted_file_in_it() {
    for (name, make) in [
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("mega_like", FakeBackend::mega_like),
        ("webdav_plain", FakeBackend::webdav_plain),
        ("folder_like", FakeBackend::folder_like),
    ] {
        let t = T::new(
            make(),
            &[
                ("S/v1.cbz", b"one"),
                ("S/extras/", b""),
                ("E/", b""),
                ("T/", b""),
                ("U/sub/", b""),
                ("Plain/v1.cbz", b"one"),
                ("Onto/v1.cbz", b"one"),
            ],
        );
        let unseen = ["S/extras/a.jpg", "T/v2.cbz", "U/sub/v2.cbz"];
        for rel in unseen {
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/{rel}"), b"unseen");
        }
        t.wait_steady();
        let refused = |r: std::io::Result<()>, what: &str| {
            let e = r.expect_err(what);
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::DirectoryNotEmpty,
                "{name}: {what}: {e}"
            );
        };
        refused(fs::remove_dir(t.abs("T")), "T as empty");
        refused(fs::remove_dir_all(t.abs("T")), "T");
        refused(fs::remove_dir_all(t.abs("U")), "U, in a folder below");
        refused(fs::rename(t.abs("Onto"), t.abs("T")), "onto T");
        let last = t.fake.caps().trash_is_final;
        if last {
            refused(fs::remove_dir_all(t.abs("S")), "S");
        }
        for rel in unseen.into_iter().chain(["S/v1.cbz", "Onto/v1.cbz"]) {
            assert!(t.remote_bytes(rel).is_some(), "{name}: {rel}");
        }
        assert_eq!(t.fake.trashed_log(), Vec::<String>::new(), "{name}");
        assert_eq!(t.fake.deleted_log(), Vec::<String>::new(), "{name}");
        assert!(fs::is_dir(t.abs("S/extras")), "{name}");
        // Nothing of the kind: they go. So does S where there is a bin.
        fs::remove_dir(t.abs("E")).unwrap();
        fs::remove_dir_all(t.abs("Plain")).unwrap();
        for gone in ["E", "Plain"] {
            assert!(!fs::exists(t.abs(gone)), "{name}: {gone}");
        }
        if !last {
            fs::remove_dir_all(t.abs("S")).unwrap();
        }
    }
}

/// A file that arrived in an empty folder a moment ago, which the index does not show yet,
/// counts too. Without an answer from the storage nothing goes.
#[test]
fn a_folder_that_only_looks_empty_is_not_deleted() {
    let t = T::new(FakeBackend::webdav_plain(), &[("E/", b""), ("F/", b"")]);
    t.wait_steady();
    t.fake.reader_put(&format!("{FOLDER}/E/v1.cbz"), b"new");
    let e = fs::remove_dir(t.abs("E")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty);
    assert!(t.remote_bytes("E/v1.cbz").is_some());
    t.fake.fail_next(
        FakeOp::Contents,
        bunko_remote::BErr::Fatal("not described".into()),
    );
    fs::remove_dir(t.abs("F")).unwrap_err();
    assert!(t.fake.node_at(&format!("{FOLDER}/F")).is_some());
    fs::remove_dir(t.abs("F")).unwrap();
    assert!(t.fake.node_at(&format!("{FOLDER}/F")).is_none());
}

/// Where a delete is for good, a file the storage lists and the index does not show yet is
/// a reason to refuse too, wherever it is below the folder. Bunko looks for it at once: the
/// client sees it, and its next delete is about what it was shown.
#[test]
fn a_folder_with_a_file_the_index_does_not_show_yet_is_not_deleted_for_good() {
    let files: &[(&str, &[u8])] = &[("S/v1.cbz", b"one"), ("S/sub/v2.cbz", b"two")];
    let t = T::new(FakeBackend::webdav_plain(), files);
    t.wait_steady();
    t.fake.reader_put(&format!("{FOLDER}/S/sub/v3.cbz"), b"new");
    let e = fs::remove_dir_all(t.abs("S")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}");
    assert_eq!(t.fake.deleted_log(), Vec::<String>::new());
    assert_eq!(t.fake.trashed_log(), Vec::<String>::new());
    wait_until("the new file is shown", || {
        fs::exists(t.abs("S/sub/v3.cbz"))
    });
    fs::remove_dir_all(t.abs("S")).unwrap();
    assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none());

    // With a bin nothing is lost, and nothing is asked.
    let t = T::new(FakeBackend::drive_like(), files);
    t.wait_steady();
    t.fake.reader_put(&format!("{FOLDER}/S/sub/v3.cbz"), b"new");
    fs::remove_dir_all(t.abs("S")).unwrap();
    assert_eq!(t.fake.calls(FakeOp::Contents), 0);
}

/// Between "asked for" and "deleted" another program can put a folder in the place of a file,
/// or a file in that of a folder: it stays, whether the feed has brought it into the library
/// by then or not, whoever wrote what was there, and also where there is a bin.
#[test]
fn a_delete_never_takes_what_came_in_its_place_as_the_other_kind() {
    type Mk = fn() -> FakeBackend;
    let storages: [(&str, Mk); 3] = [
        ("webdav", FakeBackend::webdav_plain),
        ("webdav with if-match", FakeBackend::webdav_cas),
        ("folder", FakeBackend::folder_like),
    ];
    let extras = format!("{FOLDER}/S/extras");
    for (name, make) in storages {
        for (folder, own) in [(false, false), (false, true), (true, false)] {
            for (point, shown) in [
                ("STAGED", false),
                ("STAGED", true),
                ("UPLOADING", false),
                ("UPLOADING", true),
            ] {
                let what = format!("{name}, folder {folder}, own {own}, {point}, shown {shown}");
                // Seen after the last look of the op, only the storage itself can refuse.
                if point == "UPLOADING" && !own && !shown {
                    continue;
                }
                let t = T::new(make(), &[("S/v1.cbz", b"one")]);
                t.wait_steady();
                let (now, later) = match folder {
                    true => (format!("{extras}/v2.cbz"), extras.clone()),
                    false => (extras.clone(), format!("{extras}/sub/v9.cbz")),
                };
                if own {
                    let how = WriteIntent::new(Mode::CreateNew, Origin::Admin, Durability::Sync);
                    t.publish("S/extras", b"before", how);
                } else {
                    t.fake.reader_put(&now, b"before");
                }
                let here = |path: &str| t.abs(path.strip_prefix(FOLDER).unwrap());
                t.sync_feed();
                wait_until(&what, || fs::is_file(here(&now)));
                let (fake, new) = (t.fake.clone(), here(&later));
                let (store, gone, put) = (Arc::downgrade(t.s()), extras.clone(), later.clone());
                let once = AtomicBool::new(false);
                t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                    if p == point && !once.swap(true, Ordering::AcqRel) {
                        fake.reader_delete(&gone);
                        fake.reader_put(&put, b"nine");
                        if shown {
                            store.upgrade().unwrap().feed().poll_now();
                            wait_until("the new one is shown", || fs::is_file(&new));
                        }
                    }
                    false
                })));
                let e = match folder {
                    true => fs::remove_dir_all(t.abs("S/extras")),
                    false => fs::remove_file(t.abs("S/extras")),
                }
                .expect_err(&what);
                // Bunko's look at a folder's contents can also meet the file first.
                let unseen = folder && e.kind() == std::io::ErrorKind::DirectoryNotEmpty;
                assert!(bunko_store::is_conflict(&e) || unseen, "{what}: {e}");
                let left = t.fake.node_at(&later).expect(&what);
                assert_eq!(t.fake.content(&left.pid).unwrap(), b"nine"[..], "{what}");
                // Whoever asks for what is there now gets it deleted.
                t.s().set_failpoint(None);
                wait_until(&what, || fs::is_file(here(&later)));
                match folder {
                    true => fs::remove_file(t.abs("S/extras")),
                    false => fs::remove_dir_all(t.abs("S/extras")),
                }
                .expect(&what);
                assert!(t.fake.node_at(&extras).is_none(), "{what}");
            }
        }
    }
}

/// Nor does a rename move it: a file is asked for under the new name, not a folder.
#[test]
fn a_rename_never_moves_what_came_in_its_place_as_the_other_kind() {
    type Mk = fn() -> FakeBackend;
    let storages: [(&str, Mk); 2] = [
        ("webdav", FakeBackend::webdav_plain),
        ("folder", FakeBackend::folder_like),
    ];
    let extras = format!("{FOLDER}/S/extras");
    for (name, make) in storages {
        for folder in [false, true] {
            for (point, shown) in [("STAGED", false), ("STAGED", true), ("UPLOADING", true)] {
                let what = format!("{name}, folder {folder}, {point}, shown {shown}");
                let t = T::new(make(), &[("S/v1.cbz", b"one")]);
                t.wait_steady();
                let (now, later) = match folder {
                    true => (format!("{extras}/v2.cbz"), extras.clone()),
                    false => (extras.clone(), format!("{extras}/v9.cbz")),
                };
                let here = |path: &str| t.abs(path.strip_prefix(FOLDER).unwrap());
                t.fake.reader_put(&now, b"before");
                t.sync_feed();
                wait_until(&what, || fs::is_file(here(&now)));
                let (fake, new) = (t.fake.clone(), here(&later));
                let (store, gone, put) = (Arc::downgrade(t.s()), extras.clone(), later.clone());
                let once = AtomicBool::new(false);
                t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                    if p == point && !once.swap(true, Ordering::AcqRel) {
                        fake.reader_delete(&gone);
                        fake.reader_put(&put, b"nine");
                        if shown {
                            store.upgrade().unwrap().feed().poll_now();
                            wait_until("the new one is shown", || fs::is_file(&new));
                        }
                    }
                    false
                })));
                let (from, to) = (t.abs("S/extras"), t.abs("S/more"));
                let e = fs::rename(&from, &to).expect_err(&what);
                assert!(bunko_store::is_conflict(&e), "{what}: {e}");
                let left = t.fake.node_at(&later).expect(&what);
                assert_eq!(t.fake.content(&left.pid).unwrap(), b"nine"[..], "{what}");
                assert!(!fs::exists(&to), "{what}");
                // Whoever asks for what is there now gets it moved.
                t.s().set_failpoint(None);
                wait_until(&what, || fs::is_file(here(&later)));
                fs::rename(&from, &to).expect(&what);
                let moved = later.replace("/extras", "/more");
                assert!(t.fake.node_at(&moved).is_some(), "{what}");
                assert!(t.fake.node_at(&extras).is_none(), "{what}");
            }
        }
    }
}

/// A rename that the storage would refuse, as what it is about is gone there or is another
/// thing by now, leaves what has the new name.
#[test]
fn a_refused_rename_leaves_what_has_the_new_name() {
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    let files: &[(&str, &[u8])] = &[
        ("S/a.cbz", b"one"),
        ("S/b.cbz", b"two"),
        ("From/v.cbz", b"three"),
        ("To/v.cbz", b"four"),
    ];
    for (name, mk) in path_id_profiles().into_iter().chain([drive]) {
        for another in [false, true] {
            if another && name == "drive_like" {
                continue; // an id is one thing for ever there
            }
            let t = T::new(mk(), files);
            t.wait_steady();
            // The feed has not brought it when the rename is asked for.
            let (a, from) = (format!("{FOLDER}/S/a.cbz"), format!("{FOLDER}/From"));
            let held = [&a, &from].map(|p| t.fake.hold_page_with(&t.fake.node_at(p).unwrap().pid));
            t.fake.reader_delete(&a);
            t.fake.reader_delete(&from);
            if another {
                t.fake.reader_put(&format!("{a}/x.cbz"), b"in a folder");
                t.fake.reader_put(&from, b"a file");
            }
            let what = format!("{name}, another {another}");
            for (from, to) in [("S/a.cbz", "S/b.cbz"), ("From", "To")] {
                let e = fs::rename(t.abs(from), t.abs(to)).expect_err(&what);
                assert!(bunko_store::is_conflict(&e), "{what}: {from}: {e}");
            }
            for (rel, bytes) in [("S/b.cbz", &b"two"[..]), ("To/v.cbz", b"four")] {
                assert_eq!(t.remote_bytes(rel).as_deref(), Some(bytes), "{what}");
                assert_eq!(fs::read(t.abs(rel)).unwrap(), bytes, "{what}: {rel}");
            }
            assert_eq!(t.fake.trashed_log(), Vec::<String>::new(), "{what}");
            assert_eq!(t.fake.deleted_log(), Vec::<String>::new(), "{what}");
            // Bunko looks at what is there now, unasked.
            drop(held);
            wait_until(&what, || {
                !fs::is_file(t.abs("S/a.cbz")) && !fs::is_dir(t.abs("From"))
            });
        }
    }
}

/// The feed can bring such a file while the delete still waits for Bunko's own writes. The
/// client was not shown it, so the folder stays all the same, and the next delete takes it.
#[test]
fn a_file_the_feed_brings_during_a_delete_keeps_the_folder() {
    let files: &[(&str, &[u8])] = &[("S/v1.cbz", b"one"), ("S/sub/v2.cbz", b"two")];
    let t = T::new(FakeBackend::webdav_plain(), files);
    t.wait_steady();
    let new = t.abs("S/sub/v3.cbz");
    let shown = Arc::new(AtomicBool::new(false));
    let seen = shown.clone();
    t.s().set_failpoint(Some(Arc::new(move |p: &str| {
        if p == "settle" {
            wait_until("the new file is shown", || fs::exists(&new));
            seen.store(true, Ordering::Release);
        }
        false
    })));
    t.fake.reader_put(&format!("{FOLDER}/S/sub/v3.cbz"), b"new");
    let e = fs::remove_dir_all(t.abs("S")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}");
    assert!(shown.load(Ordering::Acquire));
    assert_eq!(t.fake.deleted_log(), Vec::<String>::new());
    t.s().set_failpoint(None);
    fs::remove_dir_all(t.abs("S")).unwrap();
    assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none());
}

/// A write of Bunko's own that has landed and is not in the index yet is no such file: the
/// folder goes with it.
#[test]
fn a_folder_is_deleted_while_an_own_write_lands_in_it() {
    let t = T::new(FakeBackend::webdav_plain(), &[("S/v1.cbz", b"one")]);
    t.wait_steady();
    let (reached, wait_reached) = std::sync::mpsc::channel::<()>();
    let (go, wait_go) = std::sync::mpsc::channel::<()>();
    let (reached, wait_go) = (Mutex::new(reached), Mutex::new(wait_go));
    let go = Mutex::new(go);
    let held = AtomicBool::new(false);
    t.s().set_failpoint(Some(Arc::new(move |p: &str| {
        match p {
            "uploaded" if !held.swap(true, Ordering::AcqRel) => {
                let _ = reached.lock().send(());
                let _ = wait_go.lock().recv_timeout(WAIT);
            }
            // The delete waits for the write now: let it end.
            "settle" => {
                let _ = go.lock().send(());
            }
            _ => {}
        }
        false
    })));
    let w = deferred(Origin::Dav { user: None }, Mode::CreateNew);
    t.publish("S/v1.mokuro", b"{}", w);
    wait_reached.recv_timeout(WAIT).expect("the write landed");
    assert!(t.remote_bytes("S/v1.mokuro").is_some());
    fs::remove_dir_all(t.abs("S")).unwrap();
    assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none());
}

/// A delete can wait for a write elsewhere before it is sent: the storage is asked again
/// after the wait. A file the feed has brought by then stops it too: whoever asked for the
/// delete had not seen it.
#[test]
fn a_file_that_arrives_while_the_delete_waits_stops_it() {
    let (series, empty) = ([("S/v1.cbz", &b"one"[..])], [("S/", &b""[..])]);
    for (files, brought) in [
        (&series, false),
        (&empty, false),
        (&series, true),
        (&empty, true),
    ] {
        let t = T::new(FakeBackend::webdav_plain(), files);
        t.wait_steady();
        let (reached, wait_reached) = std::sync::mpsc::channel::<()>();
        let (go, wait_go) = std::sync::mpsc::channel::<()>();
        let (reached, wait_go) = (Mutex::new(reached), Mutex::new(wait_go));
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Upload {
                let _ = reached.lock().send(());
                let _ = wait_go.lock().recv_timeout(WAIT);
            }
        })));
        let w = deferred(Origin::Dav { user: None }, Mode::CreateNew);
        t.publish("Other 1.cbz", b"elsewhere", w);
        wait_reached.recv_timeout(WAIT).expect("the upload");
        let asked = t.fake.calls(FakeOp::Contents);
        std::thread::scope(|s| {
            let delete = s.spawn(|| fs::remove_dir_all(t.abs("S")));
            wait_until("the first look", || t.fake.calls(FakeOp::Contents) > asked);
            std::thread::sleep(Duration::from_millis(200));
            t.fake.reader_put(&format!("{FOLDER}/S/v2.cbz"), b"new");
            if brought {
                t.s().feed().poll_now();
                wait_until("the file is shown", || fs::exists(t.abs("S/v2.cbz")));
            }
            go.send(()).unwrap();
            let e = delete.join().unwrap().unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}");
        });
        t.fake.set_call_hook(None);
        assert_eq!(t.remote_bytes("S/v2.cbz").as_deref(), Some(&b"new"[..]));
        assert!(fs::is_dir(t.abs("S")));
        t.idle();
    }
}

/// The same when the folder was removed elsewhere during the wait and another one, not listed
/// yet, has its path (which is its id): the storage is asked about that one, and it stays.
#[test]
fn a_folder_made_anew_while_the_delete_waits_stays() {
    let t = T::new(FakeBackend::webdav_plain(), &[("S/v1.cbz", b"one")]);
    t.wait_steady();
    let (reached, wait_reached) = std::sync::mpsc::channel::<()>();
    let (go, wait_go) = std::sync::mpsc::channel::<()>();
    let (reached, wait_go) = (Mutex::new(reached), Mutex::new(wait_go));
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Upload {
            let _ = reached.lock().send(());
            let _ = wait_go.lock().recv_timeout(WAIT);
        }
    })));
    let w = deferred(Origin::Dav { user: None }, Mode::CreateNew);
    t.publish("Other 1.cbz", b"elsewhere", w);
    wait_reached.recv_timeout(WAIT).expect("the upload");
    let asked = t.fake.calls(FakeOp::Contents);
    std::thread::scope(|s| {
        let delete = s.spawn(|| fs::remove_dir_all(t.abs("S")));
        wait_until("the first look", || t.fake.calls(FakeOp::Contents) > asked);
        std::thread::sleep(Duration::from_millis(200));
        t.fake.reader_delete(&format!("{FOLDER}/S"));
        t.s().feed().poll_now();
        wait_until("the folder is gone", || !fs::exists(t.abs("S")));
        t.fake.reader_put(&format!("{FOLDER}/S/v2.cbz"), b"new");
        go.send(()).unwrap();
        let e = delete.join().unwrap().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{e}");
    });
    t.fake.set_call_hook(None);
    assert_eq!(t.remote_bytes("S/v2.cbz").as_deref(), Some(&b"new"[..]));
    t.idle();
}

// ---- A folder deleted and made again (where the path is the id) ------------------

/// The providers whose ids are paths: a new folder has the id of the deleted one.
fn path_id_profiles() -> [Profile; 4] {
    [
        ("webdav_cas", FakeBackend::webdav_cas),
        ("webdav_plain", FakeBackend::webdav_plain),
        ("folder_like", FakeBackend::folder_like),
        ("folder_like_ci", FakeBackend::folder_like_ci),
    ]
}

/// Whether the storage has a file at this moment is asked of the storage, whatever its ids
/// are, and what the library lists says nothing about it. It costs a listing of each folder on
/// the way, once. Only where a listing says that it left something out, and the ids are paths,
/// is each path asked for too.
#[test]
fn whether_the_storage_has_a_file_is_asked_of_the_storage() {
    let by_id: [Profile; 3] = [
        ("drive_like", FakeBackend::drive_like),
        ("onedrive_like", FakeBackend::onedrive_like),
        ("mega_like", FakeBackend::mega_like),
    ];
    for (name, mk) in path_id_profiles().into_iter().chain(by_id) {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
        t.wait_steady();
        let has = |rels: &[&str]| {
            let paths: Vec<PathBuf> = rels.iter().map(|rel| t.abs(rel)).collect();
            fs::has_any(&paths)
        };
        t.fake.reader_delete(&format!("{FOLDER}/S/v.cbz"));
        assert!(
            !has(&["S/v.cbz", "S/x.cbz", "T", "T/v.cbz"]).unwrap(),
            "{name}"
        );
        t.fake.reader_put(&format!("{FOLDER}/S/v.cbz"), b"again");
        t.fake
            .reader_put(&format!("{FOLDER}/T/\u{304b}\u{3099}.cbz"), b"zip");
        for rel in ["S/v.cbz", "s/V.cbz", "T", "T/\u{304c}.cbz"] {
            assert!(has(&[rel]).unwrap(), "{name}: {rel}");
        }
        t.settle_feed();
        let calls = || (t.fake.calls(FakeOp::Contents), t.fake.calls(FakeOp::Stat));
        let cost = |rels: &[&str], what: &str| {
            let before = calls();
            assert!(!has(rels).unwrap(), "{name}, {what}");
            (calls().0 - before.0, calls().1 - before.1)
        };
        let missing = ["S/x.cbz", "S/y.cbz", "S/z.cbz"];
        assert_eq!(cost(&missing, "all is listed"), (2, 0), "{name}");
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/S/odd.cbz"), b"zip");
        let each = if t.fake.caps().path_ids { 3 } else { 0 };
        assert_eq!(cost(&missing, "one is left out"), (2, each), "{name}");
        if each > 0 {
            assert!(has(&["S/odd.cbz"]).unwrap(), "{name}");
        }
        t.fake
            .fail_next(FakeOp::Contents, BErr::Fatal("no answer".into()));
        assert!(has(&["S/x.cbz"]).is_err(), "{name}");
    }
}

/// As long as Bunko has not found the library folder, nobody can say what is in it.
#[test]
fn whether_a_storage_without_its_library_folder_has_a_file_is_not_known() {
    let fake = FakeBackend::webdav_plain();
    fake.throttle_for(Duration::from_secs(3600));
    let t = T::new(fake, &[("S/v.cbz", b"zip")]);
    for rel in ["S/v.cbz", "S/none.cbz", "None"] {
        assert!(fs::has_any(&[t.abs(rel)]).is_err(), "{rel}");
    }
}

/// Every name the store lists in the folder `rel`, sorted.
fn listed_in(t: &T, rel: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(t.abs(rel))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A folder deleted and made again before the storage's changes are read is empty: what
/// was in the deleted one is not listed, read or announced, and a file of an old name is a
/// new file there. Folders whose names begin alike keep what they have.
#[test]
fn a_folder_made_again_after_its_delete_is_empty() {
    for (name, mk) in path_id_profiles() {
        let t = T::new(
            mk(),
            &[
                ("S/v.cbz", b"old zip"),
                ("S/v.mokuro", b"old ocr"),
                ("S/sub/w.cbz", b"deeper"),
                ("S 2/v.cbz", b"other"),
                ("S.x/v.cbz", b"other"),
            ],
        );
        t.wait_steady();
        assert_eq!(fs::read(t.abs("S/v.cbz")).unwrap(), b"old zip");
        t.events();
        let gone = t.fake.node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
        let held = t.fake.hold_page_with(&gone);
        fs::remove_dir_all(t.abs("S")).unwrap();
        fs::create_dir(t.abs("S")).unwrap();

        assert_eq!(listed_in(&t, "S"), Vec::<String>::new(), "{name}");
        for old in ["S/v.cbz", "S/v.mokuro", "S/sub", "S/sub/w.cbz"] {
            assert!(!fs::exists(t.abs(old)), "{name}: {old}");
        }
        let e = fs::read(t.abs("S/v.cbz")).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{name}: {e}");
        let ev = t.events();
        assert!(!ev.contains(&added(t.abs("S/v.cbz"))), "{name}: {ev:?}");

        let new = WriteIntent::new(
            Mode::CreateNew,
            Origin::Dav { user: None },
            Durability::Sync,
        );
        t.publish("S/v.cbz", b"new zip", new);
        assert_eq!(listed_in(&t, "S"), ["v.cbz"], "{name}");
        held.release();
        t.sync_feed();
        assert_eq!(listed_in(&t, "S"), ["v.cbz"], "{name}");
        assert_eq!(fs::read(t.abs("S/v.cbz")).unwrap(), b"new zip", "{name}");
        for kept in ["S 2/v.cbz", "S.x/v.cbz"] {
            assert_eq!(fs::read(t.abs(kept)).unwrap(), b"other", "{name}: {kept}");
        }
        assert!(t.hooks.removed.lock().is_empty(), "{name}: own deletes");
        assert_eq!(t.s().health(), Health::Online, "{name}");
    }
}

/// A folder renamed to the path of one deleted a moment ago shows its own files.
#[test]
fn a_folder_renamed_to_a_deleted_ones_path_shows_its_own_files() {
    for (name, mk) in path_id_profiles() {
        let t = T::new(
            mk(),
            &[
                ("T/v.cbz", b"deleted"),
                ("T/w.cbz", b"deleted"),
                ("S/v.cbz", b"renamed"),
            ],
        );
        t.wait_steady();
        let gone = t.fake.node_at(&format!("{FOLDER}/T/v.cbz")).unwrap().pid;
        let held = t.fake.hold_page_with(&gone);
        fs::remove_dir_all(t.abs("T")).unwrap();
        fs::rename(t.abs("S"), t.abs("T")).unwrap();
        assert!(!fs::exists(t.abs("S")), "{name}");
        assert_eq!(listed_in(&t, "T"), ["v.cbz"], "{name}");
        assert_eq!(fs::read(t.abs("T/v.cbz")).unwrap(), b"renamed", "{name}");
        held.release();
        t.sync_feed();
        assert_eq!(listed_in(&t, "T"), ["v.cbz"], "{name}");
        assert_eq!(fs::read(t.abs("T/v.cbz")).unwrap(), b"renamed", "{name}");
    }
}

/// A new folder is empty, also where the index still knows files of an older one at its
/// path without showing them (a listing begun before the delete brings them after it).
#[test]
fn a_new_folder_shows_nothing_the_index_kept_of_an_older_one() {
    for (name, mk) in path_id_profiles() {
        let t = T::new(mk(), &[("S/v.cbz", b"zip")]);
        t.wait_steady();
        let parent = t.fake.node_at(FOLDER).unwrap().pid;
        // The store's own connection sees the row too.
        let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/index.sqlite")).unwrap();
        db.execute(
            "INSERT INTO node(pid, parent_pid, eid, name_raw, kind, size, base_mtime_ms, \
             created_ms, version, cver, role, seen_gen) \
             VALUES(?1 || '/New/old.cbz', ?1 || '/New', NULL, CAST('old.cbz' AS BLOB), 0, 3, 1, \
             1, 'v', 'v', 0, 1)",
            [&parent],
        )
        .unwrap();
        // The feed brings the new folder after it.
        let held = t.fake.hold_page_with(&format!("{parent}/New"));
        fs::create_dir(t.abs("New")).unwrap();
        held.release();
        assert_eq!(listed_in(&t, "New"), Vec::<String>::new(), "{name}");
        assert_eq!(listed_in(&t, "S"), ["v.cbz"], "{name}");
    }
}

/// A cover whose upload broke off waits for its next try when its series is deleted. The
/// write is over with the folder: it never lands in one made again at that path.
#[test]
fn a_waiting_write_never_lands_in_a_folder_made_again() {
    for (name, mk) in path_id_profiles() {
        let t = T::with(
            mk(),
            &[("S/v.cbz", b"zip"), ("S 2/v.cbz", b"zip")],
            slow_retries,
        );
        t.wait_steady();
        for rel in ["S/v.webp", "S 2/v.webp"] {
            t.fake
                .fail_next(FakeOp::Upload, BErr::Transient("cut off".into()));
            t.publish(rel, b"a cover", deferred(Origin::Thumbs, Mode::CreateNew));
            wait_until("the upload broke off", || {
                t.s()
                    .outbox()
                    .iter()
                    .any(|o| o.dest == rel && o.state == "UPLOADING" && o.last_error.is_some())
            });
        }
        fs::remove_dir_all(t.abs("S")).unwrap();
        fs::create_dir(t.abs("S")).unwrap();
        let waiting: Vec<String> = t.s().outbox().into_iter().map(|o| o.dest).collect();
        assert_eq!(waiting, ["S 2/v.webp"], "{name}: another folder's stays");
        assert_eq!(listed_in(&t, "S"), Vec::<String>::new(), "{name}");
        assert_eq!(
            t.s().conflicts(),
            [(
                "lost-write".to_string(),
                "S/v.webp".to_string(),
                "its destination was deleted before it was uploaded".to_string()
            )],
            "{name}"
        );
    }
}

/// Too many folders went from the storage at once, and the library shows them until it is
/// confirmed. What Bunko writes there waits meanwhile and asks the storage nothing, and the
/// rest of the library is written as ever.
#[test]
fn a_write_into_a_folder_whose_removal_is_held_back_waits() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 3;
    }
    let files: Vec<String> = (0..5).map(|i| format!("S/sub/v{i}.cbz")).collect();
    let mut files: Vec<(&str, &[u8])> = files.iter().map(|f| (f.as_str(), &b"zip"[..])).collect();
    files.push(("S 2/v.cbz", b"zip"));
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    let all = path_id_profiles().into_iter().chain([drive]);
    let runs = all.map(|p| (p, false));
    for ((name, mk), back) in runs.chain(path_id_profiles().map(|p| (p, true))) {
        let t = T::with(mk(), &files, tune);
        t.wait_steady();
        wait_until("adoption", || t.s().adopted());
        t.fake.reader_delete(&format!("{FOLDER}/S"));
        t.s().feed().poll_now();
        wait_until("the removals are held back", || {
            t.s().health() == Health::Suspect
        });
        let by_bunko = || deferred(Origin::Compiler, Mode::Replace { base: None });
        let lookups = t.fake.calls(FakeOp::FindNamed);
        t.publish("S/series.json", b"{}", by_bunko());
        t.publish(
            "S/sub/v1.webp",
            b"cover",
            deferred(Origin::Thumbs, Mode::CreateNew),
        );
        t.publish("catalog.json", b"{}", by_bunko());
        wait_until("the catalog is written", || {
            t.fake.node_at(&format!("{FOLDER}/catalog.json")).is_some()
        });
        assert_eq!(t.fake.calls(FakeOp::FindNamed), lookups + 1, "{name}");
        let waiting = |rel: &str| {
            t.s()
                .outbox()
                .iter()
                .any(|o| o.dest == rel && o.attempts == 0)
        };
        assert!(
            waiting("S/series.json") && waiting("S/sub/v1.webp"),
            "{name}"
        );
        assert!(t.s().conflicts().is_empty(), "{name}");

        if back {
            // It was away for a while (a share that was not mounted).
            t.fake.reader_put(&format!("{FOLDER}/S/sub/v0.cbz"), b"zip");
            t.s().feed().poll_now();
            wait_until("the waiting writes land", || {
                ["S/series.json", "S/sub/v1.webp"]
                    .iter()
                    .all(|f| t.fake.node_at(&format!("{FOLDER}/{f}")).is_some())
            });
            continue;
        }
        t.s().feed().confirm_suspect();
        wait_until("the folder is gone", || !fs::exists(t.abs("S/sub/v1.cbz")));
        assert!(t.s().wait_outbox_idle(WAIT), "{name}: {:?}", t.s().outbox());
        assert!(!fs::exists(t.abs("S")), "{name}");
        assert!(t.fake.node_at(&format!("{FOLDER}/S")).is_none(), "{name}");
        t.publish("S 2/series.json", b"{}", by_bunko());
        assert!(t.s().wait_outbox_idle(WAIT), "{name}: {:?}", t.s().outbox());
    }
}

fn suspect_early(c: &mut RemoteStoreConfig) {
    c.suspect_min_removals = 3;
}

/// Six volumes of `S`, five of them in the folder `S/sub`, and a series next to it.
fn a_series_with_a_folder() -> Vec<(String, &'static [u8])> {
    let sub = (0..5).map(|i| format!("S/sub/v{i}.cbz"));
    sub.chain(["S/v.cbz".into(), "S 2/v.cbz".into()])
        .map(|f| (f, &b"zip"[..]))
        .collect()
}

fn as_files<'a>(files: &'a [(String, &'static [u8])]) -> Vec<(&'a str, &'static [u8])> {
    files.iter().map(|(f, b)| (f.as_str(), *b)).collect()
}

/// `rel` went from the storage, and its removal is held back, whether a change says so or
/// (`listed`) the listing of a store that has lost its place in the changes.
fn hold_back(t: &mut T, rel: &str, listed: bool) {
    if listed {
        t.stop();
    }
    t.fake.reader_delete(&format!("{FOLDER}/{rel}"));
    if listed {
        t.fake.lose_cursor();
        t.start();
    } else {
        t.s().feed().poll_now();
    }
    wait_until("the removals are held back", || {
        t.s().health() == Health::Suspect
    });
}

/// The writes that are not over, each with its tries. A file is in the storage a moment
/// before its write is.
fn unsent(t: &T) -> Vec<(String, u32)> {
    let ops = t.s().outbox().into_iter();
    ops.filter(|o| o.state != "COMMITTED")
        .map(|o| (o.dest, o.attempts))
        .collect()
}

/// Where only a folder inside a series is gone, what waits to be written into it holds up
/// neither the series' own files nor the catalog.
#[test]
fn a_held_back_folder_inside_a_series_holds_up_nothing_else() {
    let files = a_series_with_a_folder();
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    let runs = path_id_profiles().into_iter().chain([drive]);
    for ((name, mk), listed) in runs.flat_map(|p| [(p, false), (p, true)]) {
        let mut t = T::with(mk(), &as_files(&files), suspect_early);
        t.wait_steady();
        wait_until("adoption", || t.s().adopted());
        hold_back(&mut t, "S/sub", listed);
        let by_bunko = || deferred(Origin::Compiler, Mode::Replace { base: None });
        let queue = "S/.mokuro-series-queue.json";
        t.publish("S/sub/v1.mokuro", b"ocr", deferred(ocr(), Mode::CreateNew));
        t.publish("S/series.json", b"{}", by_bunko());
        t.publish("catalog.json", b"{}", by_bunko());
        t.publish(
            queue,
            b"{}",
            deferred(Origin::Status, Mode::Replace { base: None }),
        );
        for rel in ["S/series.json", "catalog.json", queue] {
            wait_until(rel, || t.remote_bytes(rel).is_some());
        }
        wait_until("only one waits", || unsent(&t).len() == 1);
        let one = [("S/sub/v1.mokuro".to_string(), 0)];
        assert_eq!(unsent(&t), one, "{name}, listed {listed}");
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
        assert_eq!(t.s().health(), Health::Suspect, "{name}");
    }
}

/// A folder whose removal is held back is deleted through Bunko, where a folder has an id of
/// its own, or the removal is confirmed, and it is made again: that one is another, and what
/// is written into it goes at once.
#[test]
fn a_folder_made_again_while_its_removal_is_held_back_is_written_to() {
    let files = a_series_with_a_folder();
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    for (name, mk) in path_id_profiles().into_iter().chain([drive]) {
        let mut t = T::with(mk(), &as_files(&files), suspect_early);
        t.wait_steady();
        hold_back(&mut t, "S", false);
        let r = fs::remove_dir_all(t.abs("S"));
        if name == "drive_like" {
            r.unwrap();
        } else {
            let e = r.expect_err(name);
            assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
            t.s().feed().confirm_suspect();
            wait_until("the folder is gone", || !fs::exists(t.abs("S")));
        }
        fs::create_dir(t.abs("S")).unwrap();
        t.publish("S/v.webp", b"a cover", cover());
        wait_until(name, || t.remote_bytes("S/v.webp").is_some());
        assert_eq!(listed_in(&t, "S"), ["v.webp"], "{name}");
    }
}

/// Bunko is started again while removals are held back: they stay so, what goes into such a
/// folder waits, and the rest of the library is written as ever, by clients too.
#[test]
fn a_restart_while_removals_are_held_back_leaves_the_library_writable() {
    fn tune(c: &mut RemoteStoreConfig) {
        suspect_early(c);
        lease_quick(c);
    }
    let files = a_series_with_a_folder();
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    for (name, mk) in path_id_profiles().into_iter().chain([drive]) {
        let mut t = T::with(mk(), &as_files(&files), tune);
        t.wait_steady();
        wait_holder(t.s());
        hold_back(&mut t, "S", false);
        t.stop();
        t.start();
        wait_holder(t.s());
        assert_eq!(t.s().health(), Health::Suspect, "{name}");
        t.publish("S/sub/v1.webp", b"a cover", cover());
        let by_client = WriteIntent::new(
            Mode::CreateNew,
            Origin::Dav { user: None },
            Durability::Sync,
        );
        t.publish("S 2/w.cbz", b"zip", by_client);
        assert_eq!(t.remote_bytes("S 2/w.cbz").unwrap(), b"zip", "{name}");
        t.publish("S 2/w.webp", b"a cover", cover());
        wait_until(name, || t.remote_bytes("S 2/w.webp").is_some());
        wait_until("only one waits", || unsent(&t).len() == 1);
        assert_eq!(unsent(&t), [("S/sub/v1.webp".to_string(), 0)], "{name}");
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
        assert_eq!(t.s().health(), Health::Suspect, "{name}");
        assert!(fs::exists(t.abs("S/sub/v1.cbz")), "{name}: still shown");
    }
}

/// The next try of a write that broke off is far away.
fn slow_retries(c: &mut RemoteStoreConfig) {
    c.retry_base = Duration::from_secs(600);
}

/// `bytes` are written to `rel` and the upload breaks off: the write waits for its next try
/// ([`slow_retries`]), and whether it landed is in doubt.
fn broken_off(t: &T, rel: &str, bytes: &[u8], w: WriteIntent) {
    let tried = || {
        let ops = t.s().outbox().into_iter();
        ops.filter(|o| o.dest == rel && o.last_error.is_some())
            .count()
    };
    let before = tried();
    t.fake
        .fail_next(FakeOp::Upload, BErr::Transient("cut off".into()));
    t.publish(rel, bytes, w);
    wait_until("the upload broke off", || tried() > before);
}

fn cover() -> WriteIntent {
    deferred(Origin::Thumbs, Mode::CreateNew)
}

/// A new file whose upload broke off is deleted: with nothing of it in the storage the write
/// is over. One that landed all the same, and that the feed has not brought yet, is there:
/// the delete is an error, and the next one takes it.
#[test]
fn a_waiting_write_of_a_deleted_file_is_over_unless_it_landed() {
    for (name, mk) in path_id_profiles() {
        for landed in [false, true] {
            let t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
            t.wait_steady();
            broken_off(&t, "S/v.webp", b"a cover", cover());
            let folder = t.fake.node_at(&format!("{FOLDER}/S")).unwrap().pid;
            let held = t.fake.hold_page_with(&format!("{folder}/v.webp"));
            if landed {
                t.fake.reader_put(&format!("{FOLDER}/S/v.webp"), b"a cover");
            }
            let r = fs::remove_file(t.abs("S/v.webp"));
            assert_eq!(r.is_err(), landed, "{name}: {r:?}");
            assert_eq!(t.s().outbox().len(), usize::from(landed), "{name}");
            let there = t.fake.node_at(&format!("{FOLDER}/S/v.webp"));
            assert_eq!(there.is_some(), landed, "{name}: nothing is removed");
            assert_eq!(fs::exists(t.abs("S/v.webp")), landed, "{name}");
            drop(held);
            if let Err(e) = r {
                assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
                t.settle_feed();
                fs::remove_file(t.abs("S/v.webp")).unwrap();
                assert!(t.remote_bytes("S/v.webp").is_none(), "{name}");
                assert!(!fs::exists(t.abs("S/v.webp")), "{name}");
            }
        }
    }
}

/// Nobody can say now whether the upload landed: the delete is an error, and both the file
/// and its write stay. So it is while the storage gives no answer, and while its library
/// folder is away.
#[test]
fn a_waiting_write_of_a_deleted_file_stays_while_the_storage_is_away() {
    for (name, mk) in path_id_profiles() {
        for away in [false, true] {
            let t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
            t.wait_steady();
            broken_off(&t, "S/v.webp", b"a cover", cover());
            let held = t.fake.hold_page_with(&t.fake.node_at(FOLDER).unwrap().pid);
            if away {
                t.fake.reader_delete(FOLDER);
            } else {
                t.fake.throttle_for(Duration::from_secs(3));
            }
            let e = fs::remove_file(t.abs("S/v.webp")).unwrap_err();
            assert!(bunko_store::is_unavailable(&e), "{name}, {away}: {e}");
            assert_eq!(t.s().outbox().len(), 1, "{name}, {away}");
            assert!(fs::exists(t.abs("S/v.webp")), "{name}, {away}");
            drop(held);
        }
    }
}

/// Every kind of storage.
fn all_profiles() -> [Profile; 7] {
    let [a, b, c, d] = path_id_profiles();
    [
        a,
        b,
        c,
        d,
        ("drive_like", FakeBackend::drive_like),
        ("onedrive_like", FakeBackend::onedrive_like),
        ("mega_like", FakeBackend::mega_like),
    ]
}

/// A library of a foreign volume `S/v.cbz` and one that Bunko uploaded, `S/own.cbz`.
fn with_an_own_file(mk: fn() -> FakeBackend) -> T {
    let t = T::with(mk(), &[("S/v.cbz", b"zip")], lease_quick);
    t.wait_steady();
    wait_holder(t.s());
    let by_client = WriteIntent::new(
        Mode::CreateNew,
        Origin::Dav { user: None },
        Durability::Sync,
    );
    t.publish("S/own.cbz", b"own zip", by_client);
    t.idle();
    t.settle_feed();
    t
}

/// The library folder is gone from the account, and every id in it with it: that says
/// nothing about the volume somebody wants deleted.
#[test]
fn a_delete_without_the_library_folder_is_an_error() {
    for (name, mk) in all_profiles() {
        for rel in ["S/v.cbz", "S/own.cbz", "S"] {
            let t = with_an_own_file(mk);
            let root = t.fake.node_at(FOLDER).unwrap().pid;
            // The feed does not say it meanwhile.
            let held = t.fake.hold_page_with(&root);
            t.fake.reader_delete_pid(&root);
            let r = match rel {
                "S" => fs::remove_dir_all(t.abs(rel)),
                _ => fs::remove_file(t.abs(rel)),
            };
            let e = r.expect_err(&format!("{name}: {rel}"));
            assert!(bunko_store::is_unavailable(&e), "{name}: {rel}: {e}");
            assert!(fs::exists(t.abs(rel)), "{name}: {rel}");
            drop(held);
        }
    }
}

/// A volume of a series goes from the storage, and the feed says so while the DELETE of the
/// series is on its way: its caller still took it for listed. Nothing is deleted. Where a file
/// has an id of its own, somebody deleted it, and the rest goes.
#[test]
fn a_series_that_loses_a_volume_during_its_delete_stays() {
    for (name, mk) in all_profiles() {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
        t.wait_steady();
        let by_path = t.fake.caps().path_ids;
        let pid = t.fake.node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
        let held = Mutex::new(Some(t.fake.hold_page_with(&pid)));
        t.fake.reader_delete_pid(&pid);
        let (store, gone) = (Arc::downgrade(t.s()), t.abs("S/v.cbz"));
        t.s().set_failpoint(Some(Arc::new(move |at: &str| {
            if at == "STAGED" && held.lock().take().is_some() {
                store.upgrade().unwrap().feed().poll_now();
                wait_until("the feed", || !fs::exists(&gone));
            }
            false
        })));
        let r = fs::remove_dir_all(t.abs("S"));
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        t.s().set_failpoint(None);
        assert_eq!(r.is_err(), by_path, "{name}: {r:?}");
        assert_eq!(t.remote_bytes("S/w.cbz").is_some(), by_path, "{name}");
        if let Err(e) = r {
            assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
            // The same for a caller that saw it a moment before it went.
            let e = fs::remove_dir_with(t.abs("S"), &[t.abs("S/v.cbz")]).unwrap_err();
            assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
            assert!(t.remote_bytes("S/w.cbz").is_some(), "{name}");
            fs::remove_dir_with(t.abs("S"), &[t.abs("S/w.cbz")]).unwrap();
            assert!(t.remote_bytes("S/w.cbz").is_none(), "{name}");
        }
    }
    // The same for a caller that saw it a moment before it went.
    for (name, mk) in all_profiles().into_iter().skip(4) {
        let t = T::new(mk(), &[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
        t.wait_steady();
        t.fake.reader_delete(&format!("{FOLDER}/S/v.cbz"));
        t.settle_feed();
        assert!(!fs::exists(t.abs("S/v.cbz")), "{name}");
        fs::remove_dir_with(t.abs("S"), &[t.abs("S/v.cbz"), t.abs("S/w.cbz")]).unwrap();
        assert!(t.remote_bytes("S/w.cbz").is_none(), "{name}");
        assert!(!fs::exists(t.abs("S")), "{name}");
    }
}

/// Two folders whose names differ only in their Unicode form are one series here, and a
/// delete takes one of them. That is no yes while its caller saw a volume in the other one,
/// whether the storage still lists that one or not.
#[test]
fn a_series_in_two_folders_is_not_deleted_with_one_of_them() {
    let dirs = ["Caf\u{e9}", "Cafe\u{301}"];
    let volumes = ["Caf\u{e9}/v.cbz", "Caf\u{e9}/w.cbz"];
    for (name, mk) in path_id_profiles().into_iter().take(3) {
        for at in ["STAGED", "UPLOADING", "TRASHING"] {
            for away in [Some(0), Some(1), None] {
                let what = format!("{name}, {at}: {away:?} goes");
                let files = [format!("{}/v.cbz", dirs[0]), format!("{}/w.cbz", dirs[1])];
                let t = T::new(mk(), &[(&files[0], b"zip"), (&files[1], b"zip")]);
                t.wait_steady();
                assert_eq!(listed_in(&t, dirs[0]), ["v.cbz", "w.cbz"], "{what}");
                let saw = volumes.map(|rel| t.abs(rel));
                let (fake, store) = (t.fake.clone(), Arc::downgrade(t.s()));
                let (gone, first) = (saw.clone(), AtomicBool::new(true));
                t.s().set_failpoint(Some(Arc::new(move |here: &str| {
                    if let Some(k) = away
                        && here == at
                        && first.swap(false, Ordering::SeqCst)
                    {
                        fake.reader_delete(&format!("{FOLDER}/{}", dirs[k]));
                        if at != "TRASHING" {
                            store.upgrade().unwrap().feed().poll_now();
                            wait_until("the feed", || !fs::exists(&gone[k]));
                        }
                    }
                    false
                })));
                let r = fs::remove_dir_with(t.abs(dirs[0]), &saw);
                t.s().set_failpoint(None);
                let e = r.expect_err(&what);
                assert!(
                    bunko_store::is_unavailable(&e) || bunko_store::is_conflict(&e),
                    "{what}: {e}"
                );
                if away.is_none() {
                    assert!(bunko_store::is_conflict(&e), "{what}: {e}");
                    assert_eq!(listed_in(&t, dirs[0]).len(), 1, "{what}");
                    let left = saw.iter().filter(|p| fs::exists(p)).cloned();
                    let left = left.collect::<Vec<_>>();
                    fs::remove_dir_with(t.abs(dirs[0]), &left).unwrap();
                    assert!(!fs::exists(t.abs(dirs[0])), "{what}");
                } else if at != "TRASHING" {
                    assert!(bunko_store::is_unavailable(&e), "{what}: {e}");
                }
            }
        }
    }
}

/// Somebody deletes again and again what is listed and not there: the feed rests between
/// the looks that the refusals ask for.
#[test]
fn refused_deletes_do_not_keep_the_storage_being_listed() {
    let names: Vec<String> = (0..5).map(|n| format!("S/{n}.cbz")).collect();
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (&**n, &b"zip"[..])).collect();
    let t = T::with(FakeBackend::webdav_plain(), &files, suspect_early);
    t.wait_steady();
    for rel in &names[1..] {
        t.fake.reader_delete(&format!("{FOLDER}/{rel}"));
    }
    t.s().feed().poll_now();
    // So many at once are held back, and still listed.
    wait_until("the removals", || {
        matches!(t.s().engine_state(), EngineState::Suspect { .. })
    });
    let before = t.fake.calls(FakeOp::Changes);
    let start = Instant::now();
    for _ in 0..40 {
        let e = fs::remove_file(t.abs(&names[1])).unwrap_err();
        assert!(bunko_store::is_unavailable(&e), "{e}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let looks = t.fake.calls(FakeOp::Changes) - before;
    let most = 2 + start.elapsed().as_secs() / 5;
    assert!(looks as u64 <= most, "{looks} looks, at most {most}");
}

/// The library folder is in the provider's bin, and everything in it reads as if it were
/// too. Whoever takes it out again has all of it back: only a file that is in the bin by
/// itself is deleted.
#[test]
fn a_delete_in_a_library_folder_that_is_in_the_bin_is_an_error() {
    let t = with_an_own_file(FakeBackend::drive_like);
    let held = t.fake.hold_page_with(&t.fake.node_at(FOLDER).unwrap().pid);
    t.fake.reader_delete(FOLDER);
    let e = fs::remove_file(t.abs("S/own.cbz")).unwrap_err();
    assert!(bunko_store::is_unavailable(&e), "{e}");
    assert!(fs::exists(t.abs("S/own.cbz")));
    // Asked for by its id, the provider puts this one into the bin.
    if fs::remove_file(t.abs("S/v.cbz")).is_ok() {
        assert_eq!(t.fake.trashed_log().len(), 1);
    } else {
        assert!(fs::exists(t.abs("S/v.cbz")));
    }
    drop(held);
}

/// Somebody else deleted it a moment ago, and the library folder is there: a storage with ids
/// of its own can say so, and that is what was asked for.
#[test]
fn what_is_gone_already_is_deleted_while_the_storage_is_there() {
    let own_ids = all_profiles().into_iter().skip(4);
    for (name, mk) in own_ids {
        for rel in ["S/v.cbz", "S/own.cbz", "S"] {
            let t = with_an_own_file(mk);
            let node = t.fake.node_at(&format!("{FOLDER}/{rel}")).unwrap();
            let held = t.fake.hold_page_with(&node.pid);
            t.fake.reader_delete_pid(&node.pid);
            match rel {
                "S" => fs::remove_dir_all(t.abs(rel)),
                _ => fs::remove_file(t.abs(rel)),
            }
            .unwrap_or_else(|e| panic!("{name}: {rel}: {e}"));
            assert!(!fs::exists(t.abs(rel)), "{name}: {rel}");
            drop(held);
        }
    }
}

/// No answer: an error, everything stays, and the next try works.
#[test]
fn a_delete_the_storage_does_not_answer_is_an_error() {
    for (name, mk) in all_profiles() {
        let t = with_an_own_file(mk);
        for rel in ["S/v.cbz", "S/own.cbz"] {
            // More often than one request tries.
            for _ in 0..5 {
                for op in [FakeOp::Trash, FakeOp::DeletePermanent] {
                    t.fake.fail_next(op, BErr::Transient("no answer".into()));
                }
            }
            let e = fs::remove_file(t.abs(rel)).unwrap_err();
            assert!(bunko_store::is_unavailable(&e), "{name}: {rel}: {e}");
            assert!(fs::exists(t.abs(rel)), "{name}: {rel}");
            assert!(t.remote_bytes(rel).is_some(), "{name}: {rel}");
            wait_until("the storage answers", || {
                fs::remove_file(t.abs(rel)).is_ok()
            });
        }
        assert_eq!(listed_in(&t, "S"), Vec::<String>::new(), "{name}");
        assert!(t.remote_bytes("S/v.cbz").is_none(), "{name}");
    }
}

/// A file that was never sent is only on this computer: it goes whatever the storage does.
#[test]
fn an_upload_that_was_never_sent_is_deleted_while_the_storage_is_away() {
    for (name, mk) in all_profiles() {
        let t = T::new(mk(), &[("S/v.cbz", b"zip")]);
        t.wait_steady();
        t.gate(false);
        t.publish("S/v.webp", b"a cover", cover());
        t.fake.throttle_for(Duration::from_secs(5));
        fs::remove_file(t.abs("S/v.webp")).unwrap();
        assert!(!fs::exists(t.abs("S/v.webp")), "{name}");
        assert_eq!(t.s().outbox().len(), 0, "{name}");
    }
}

/// Without the folder of the file the storage can be away: the write stays.
#[test]
fn a_waiting_write_of_a_deleted_file_stays_where_its_folder_is_not_found() {
    for (name, mk) in path_id_profiles() {
        let t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
        t.wait_steady();
        broken_off(&t, "S/v.webp", b"a cover", cover());
        let folder = t.fake.node_at(&format!("{FOLDER}/S")).unwrap().pid;
        let held = t.fake.hold_page_with(&folder);
        t.fake.reader_delete(&format!("{FOLDER}/S"));
        let e = fs::remove_file(t.abs("S/v.webp")).unwrap_err();
        assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
        assert_eq!(t.s().outbox().len(), 1, "{name}: {:?}", t.s().outbox());
        assert!(fs::exists(t.abs("S/v.webp")), "{name}");
        drop(held);
    }
}

/// Where the feed has listed the file while the write still waited, the delete takes the file
/// and ends the write: the next try would bring the file back.
#[test]
fn a_waiting_write_is_over_with_its_file_once_that_is_listed() {
    let drive: Profile = ("drive_like", FakeBackend::drive_like);
    for (name, mk) in path_id_profiles().into_iter().chain([drive]) {
        let t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
        t.wait_steady();
        broken_off(&t, "S/v.webp", b"a cover", cover());
        broken_off(&t, "S/w.webp", b"a cover", cover());
        t.fake.reader_put(&format!("{FOLDER}/S/v.webp"), b"a cover");
        t.settle_feed();
        fs::remove_file(t.abs("S/v.webp")).unwrap();
        let waiting: Vec<String> = t.s().outbox().into_iter().map(|o| o.dest).collect();
        assert_eq!(waiting, ["S/w.webp"], "{name}: another file's stays");
        assert!(t.remote_bytes("S/v.webp").is_none(), "{name}");
        assert!(!fs::exists(t.abs("S/v.webp")), "{name}");
    }
}

/// Every write of the file that waits is over with it, not only the first.
#[test]
fn every_waiting_write_of_a_deleted_file_is_over() {
    let by_bunko = || deferred(Origin::Compiler, Mode::Replace { base: None });
    for (name, mk) in path_id_profiles() {
        let t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
        t.wait_steady();
        wait_until("adoption", || t.s().adopted());
        broken_off(&t, "S/series.json", b"{}", by_bunko());
        broken_off(&t, "S/series.json", b"{\"a\":1}", by_bunko());
        assert_eq!(t.s().outbox().len(), 2, "{name}: {:?}", t.s().outbox());
        fs::remove_file(t.abs("S/series.json")).unwrap();
        assert_eq!(t.s().outbox().len(), 0, "{name}: {:?}", t.s().outbox());
        assert!(!fs::exists(t.abs("S/series.json")), "{name}");
    }
}

/// The folder was deleted in the storage while Bunko's delete of it began, and the feed has
/// taken it out of the index by then: Bunko did not delete it. A write that waits in it finds
/// no folder at its next try, and is over then.
#[test]
fn a_waiting_write_is_over_with_a_folder_that_went_by_itself() {
    for (name, mk) in path_id_profiles() {
        let mut t = T::with(mk(), &[("S/v.cbz", b"zip")], slow_retries);
        t.wait_steady();
        t.fake
            .fail_next(FakeOp::Upload, BErr::Transient("cut off".into()));
        t.publish(
            "S/v.webp",
            b"a cover",
            deferred(Origin::Thumbs, Mode::CreateNew),
        );
        wait_until("the upload broke off", || {
            t.s().outbox().iter().any(|o| o.last_error.is_some())
        });
        let (fake, volume) = (t.fake.clone(), t.abs("S/v.cbz"));
        let store = Arc::downgrade(t.s());
        t.s().set_failpoint(Some(Arc::new(move |p: &str| {
            if p == "STAGED" {
                fake.reader_delete(&format!("{FOLDER}/S"));
                store.upgrade().unwrap().feed().poll_now();
                wait_until("the folder is gone", || !fs::exists(&volume));
            }
            false
        })));
        let e = fs::remove_dir_all(t.abs("S")).unwrap_err();
        assert!(bunko_store::is_unavailable(&e), "{name}: {e}");
        t.s().set_failpoint(None);
        assert_eq!(t.s().outbox().len(), 1, "{name}: {:?}", t.s().outbox());
        // A start tries it at once.
        t.stop();
        t.start();
        wait_until("the write is over", || !fs::exists(t.abs("S")));
        t.idle();
        fs::create_dir(t.abs("S")).unwrap();
        assert_eq!(listed_in(&t, "S"), Vec::<String>::new(), "{name}");
    }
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
        // The rename itself looks once where the id is the path.
        let stats = t.fake.calls(FakeOp::Stat) + usize::from(t.fake.caps().path_ids);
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

// ---- the outbox folder ------------------------------------------------------------------

impl T {
    fn outbox_dir(&self) -> PathBuf {
        self.tmp.path().join("cloud/s/outbox")
    }

    fn outbox_names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.outbox_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

/// The outbox figure is of every file in the folder: an uploaded write's, whose echo has not
/// been applied, and a refused one's.
#[test]
fn the_disk_report_counts_the_outbox_files_that_are_there() {
    let t = T::new(FakeBackend::drive_like(), &[("S/v.cbz", b"before")]);
    t.wait_steady();
    // No page that names the file is applied until this lets go.
    let pid = t.fake.node_at(&format!("{FOLDER}/S/v.cbz")).unwrap().pid;
    let echo = t.fake.hold_page_with(&pid);
    fs::write(t.abs("S/v.cbz"), [7; 1000]).unwrap();
    t.fake
        .fail_next(FakeOp::Upload, BErr::Fatal("no such thing here".into()));
    let w = deferred(Origin::Dav { user: None }, Mode::CreateNew);
    t.publish("S/v.webp", &[7; 500], w);
    t.idle();
    t.s().feed().poll_now();
    assert!(echo.wait_cut(WAIT), "the page with the echo");
    assert_eq!(t.s().disk_report().outbox.bytes, 1500);
    // What waits for the provider is another figure: nothing does.
    assert_eq!(t.s().disk_report().outbox_waiting, 0);
    echo.release();
    wait_until("the echo", || t.s().disk_report().outbox.bytes == 500);
    // One that waits is in both.
    t.gate(false);
    let w = deferred(Origin::Thumbs, Mode::CreateNew);
    t.publish("S/w.webp", &[7; 200], w);
    let r = t.s().disk_report();
    assert_eq!((r.outbox.bytes, r.outbox_waiting), (700, 200));
}

/// With a row unread nobody knows which files no write names: the start skips the sweep of
/// files no row names. What the readable rows decide happens as ever: an uploaded write's
/// bytes go, the waiting ones stay.
#[test]
fn a_start_that_cannot_read_every_row_skips_the_sweep_of_files_no_row_names() {
    // A row of a later version, and one the table cannot give at all.
    for damage in ["state = 'LATER'", "size = 'many'"] {
        let mut t = T::new(FakeBackend::drive_like(), &[("S/", b"")]);
        t.wait_steady();
        // The provider takes no call from here on: no write leaves, whatever the worker
        // does at a start before its gate is set, and no echo comes.
        t.gate(false);
        t.fake.throttle_for(Duration::from_secs(3600));
        let stop = |t: &mut T| {
            t.stop();
            // Its worker may still be saving a row: the store is gone when nothing of it
            // holds the provider any more.
            wait_until("the store to be gone", || Arc::strong_count(&t.fake) == 1);
        };
        let [a, b, c] = ["a", "b", "c"].map(|name| {
            let w = deferred(ocr(), Mode::CreateNew);
            let p = t.publish(&format!("S/{name}.mokuro"), name.as_bytes(), w);
            p.op.unwrap().0.to_string()
        });
        stop(&mut t);
        let sql = |sql: &str| {
            let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
            db.busy_timeout(WAIT).unwrap();
            assert_eq!(db.execute(sql, []).unwrap(), 1, "{sql}");
        };
        sql("UPDATE outbox SET state = 'COMMITTED' WHERE dest = 'S/c.mokuro'");
        sql(&format!(
            "UPDATE outbox SET {damage} WHERE dest = 'S/a.mokuro'"
        ));
        std::fs::write(t.outbox_dir().join("9999"), b"no row").unwrap();
        // A row of a later version is passed over, and the others are read: the uploaded
        // write's bytes go. A row the table cannot give stops the reading: none goes.
        let mut want = vec![a, b.clone(), "9999".to_string()];
        if damage.starts_with("size") {
            want.push(c);
        }
        want.sort();
        t.start();
        assert_eq!(t.outbox_names(), want, "{damage}");
        stop(&mut t);
        // Read in full again, the start sweeps as ever.
        let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        db.busy_timeout(WAIT).unwrap();
        db.execute("DELETE FROM outbox WHERE dest = 'S/a.mokuro'", [])
            .unwrap();
        drop(db);
        t.start();
        assert_eq!(t.outbox_names(), [b], "{damage}");
    }
}

// ---- a name the provider refuses ----------------------------------------------------------

fn berr(e: &std::io::Error) -> Option<&BErr> {
    e.get_ref()?.downcast_ref::<BErr>()
}

/// A new name the provider would refuse is an `InvalidName` before a byte is taken for
/// it, whoever writes and however; what is listed under such a name stays usable.
#[test]
fn a_new_name_the_provider_refuses_is_refused_before_anything_is_staged() {
    let t = T::new(
        FakeBackend::onedrive_like(),
        &[
            ("S/Vol 1.cbz", b"one"),
            ("S/Who?.cbz", b"listed"),
            ("Other/", b""),
        ],
    );
    t.wait_steady();
    t.fake.refuse_in_new_names("?");
    t.fake.reset_calls();
    let refused = |what: &str, r: std::io::Result<()>| {
        let e = r.expect_err(what);
        assert_eq!(berr(&e), Some(&BErr::InvalidName), "{what}: {e}");
    };
    let new = t.abs("S/New?.cbz");
    refused("asked before an upload", fs::writable(&new));
    let src = t.local("new", b"new bytes");
    refused(
        "publish",
        fs::publish(&src, &new, &WriteIntent::default_publish()).map(drop),
    );
    let kept = std::fs::read(&src).unwrap();
    assert_eq!(kept, b"new bytes", "the caller keeps its bytes");
    refused("write", fs::write(&new, b"x"));
    refused("copy", fs::copy(t.abs("S/Vol 1.cbz"), &new).map(drop));
    refused("rename", fs::rename(t.abs("S/Vol 1.cbz"), &new));
    refused("folder", fs::create_dir(t.abs("Why?")));
    // No half of a new path is made either.
    refused("folders", fs::create_dir_all(t.abs("New/Why?/Sub")));
    assert!(!fs::exists(t.abs("New")));
    for op in [
        FakeOp::Upload,
        FakeOp::Mkdir,
        FakeOp::Update,
        FakeOp::Copy,
        FakeOp::FindNamed,
    ] {
        assert_eq!(t.fake.calls(op), 0, "{op:?}");
    }
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    assert!(t.s().staging_rows().is_empty());
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());

    // The listed one is written, read, moved to another folder and removed.
    let who = t.abs("S/Who?.cbz");
    fs::writable(&who).unwrap();
    t.publish("S/Who?.cbz", b"again", WriteIntent::default_publish());
    assert_eq!(fs::read(&who).unwrap(), b"again");
    fs::rename(&who, t.abs("Other/Who?.cbz")).unwrap();
    assert_eq!(t.remote_bytes("Other/Who?.cbz").unwrap(), b"again");
    fs::remove_file(t.abs("Other/Who?.cbz")).unwrap();
    assert!(t.remote_bytes("Other/Who?.cbz").is_none());
    // Another entry does not get the name of a listed one, and that one is not removed
    // for it first.
    t.fake
        .reader_put(&format!("{FOLDER}/Other/Why?.cbz"), b"stays");
    t.fake.reader_mkdir(&format!("{FOLDER}/Empty?"));
    t.sync_feed();
    assert!(fs::exists(t.abs("Other/Why?.cbz")) && fs::exists(t.abs("Empty?")));
    t.fake.reset_calls();
    refused(
        "over a file",
        fs::rename(t.abs("S/Vol 1.cbz"), t.abs("Other/Why?.cbz")),
    );
    refused("over a folder", fs::rename(t.abs("Other"), t.abs("Empty?")));
    assert_eq!(t.fake.calls(FakeOp::Trash), 0);
    assert_eq!(t.fake.calls(FakeOp::DeletePermanent), 0);
    assert_eq!(t.remote_bytes("Other/Why?.cbz").unwrap(), b"stays");
    assert_eq!(t.remote_bytes("S/Vol 1.cbz").unwrap(), b"one");
    assert!(fs::exists(t.abs("Empty?")));
    // Any other name goes as ever.
    t.publish("S/Vol 2.cbz", b"two", WriteIntent::default_publish());
    assert_eq!(t.remote_bytes("S/Vol 2.cbz").unwrap(), b"two");

    // Nobody waits for a Deferred write: it is refused when it is sent, and says so.
    t.publish("S/New?.mokuro", b"{}", deferred(ocr(), Mode::CreateNew));
    t.idle();
    assert!(!fs::exists(t.abs("S/New?.mokuro")));
    let ops = t.s().outbox();
    assert!(ops.iter().all(|o| o.dest != "S/New?.mokuro"), "{ops:?}");
    let c = t.s().conflicts();
    assert!(
        c.len() == 1 && c[0].0 == "failed-op" && c[0].1 == "S/New?.mokuro",
        "{c:?}"
    );
}

/// The provider could not be asked about the name now: that is no refusal.
#[test]
fn a_name_that_could_not_be_asked_about_is_not_refused_for_good() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/", b"")]);
    t.wait_steady();
    let p = t.abs("S/v.cbz");
    t.fake
        .fail_next(FakeOp::AcceptsName, BErr::Transient("down".into()));
    let e = fs::writable(&p).unwrap_err();
    assert_eq!(berr(&e), Some(&BErr::Transient("down".into())));
    fs::writable(&p).unwrap();
}

/// Whether a file can go is asked for as patiently as it is removed, and nothing goes by it.
#[test]
fn whether_a_file_can_go_is_asked_a_few_times() {
    let t = T::new(FakeBackend::webdav_cas(), &[("S/V.cbz", b"one")]);
    t.wait_steady();
    let p = t.abs("S/V.cbz");
    let busy = BErr::Transient("in use".into());
    for (times, asked) in [(0, 1), (2, 3), (3, 3)] {
        for _ in 0..times {
            t.fake.fail_next(FakeOp::Removable, busy.clone());
        }
        let before = t.fake.calls(FakeOp::Removable);
        let answer = fs::removable(&p);
        let why = answer.as_ref().err().map(|e| berr(e).unwrap());
        assert_eq!(why, (times == 3).then_some(&busy), "{times}");
        assert_eq!(t.fake.calls(FakeOp::Removable) - before, asked, "{times}");
    }
    // One that is not there is no question for the storage.
    fs::removable(t.abs("S/None.cbz")).unwrap();
    assert_eq!(t.fake.calls(FakeOp::Removable), 7);
    assert_eq!(t.fake.trashed_log(), [""; 0]);
    assert_eq!(fs::read(&p).unwrap(), b"one");
}

/// A write whose caller waits ends with that caller: it gets the provider's own error,
/// and nothing of the write stays behind. (A Deferred write has no caller left to tell: one
/// that Bunko does not make again keeps its bytes and leaves a conflict entry.)
#[test]
fn a_write_whose_caller_waits_leaves_nothing_when_it_is_refused() {
    let t = T::new(
        FakeBackend::onedrive_like(),
        &[("S/Vol 1.cbz", b"one"), ("Other/", b"")],
    );
    t.wait_steady();
    let write = |rel: &str| {
        let src = t.local("src", b"new bytes");
        fs::publish(&src, t.abs(rel), &WriteIntent::default_publish()).map(drop)
    };
    let new = || write("S/New.cbz");
    let replace = || write("S/Vol 1.cbz");
    let rename = || fs::rename(t.abs("S/Vol 1.cbz"), t.abs("Other/Vol 1.cbz"));
    let folder = || fs::create_dir(t.abs("More"));
    let remove = || fs::remove_file(t.abs("S/Vol 1.cbz"));
    let calls: [(FakeOp, &dyn Fn() -> std::io::Result<()>); 5] = [
        (FakeOp::Upload, &new),
        (FakeOp::Upload, &replace),
        (FakeOp::Update, &rename),
        (FakeOp::Mkdir, &folder),
        (FakeOp::Trash, &remove),
    ];
    for (i, (op, call)) in calls.iter().enumerate() {
        for e in [
            BErr::InvalidName,
            BErr::TooLarge,
            BErr::Fatal("not here".into()),
        ] {
            t.fake.fail_next(*op, e.clone());
            let got = call().expect_err("refused");
            assert_eq!(berr(&got), Some(&e), "{i}: {got}");
            assert!(t.s().outbox().is_empty(), "{i}: {:?}", t.s().outbox());
            assert!(t.outbox_names().is_empty(), "{i}: {:?}", t.outbox_names());
            assert!(t.s().conflicts().is_empty(), "{i}: {:?}", t.s().conflicts());
        }
    }
    assert_eq!(t.remote_bytes("S/Vol 1.cbz").unwrap(), b"one");
    t.fake.fail_next(FakeOp::Upload, BErr::TooLarge);
    let w = deferred(Origin::Dav { user: None }, Mode::CreateNew);
    t.publish("S/New.mokuro", b"{}", w);
    t.idle();
    let ops = t.s().outbox();
    assert!(
        ops.iter()
            .any(|o| o.dest == "S/New.mokuro" && o.state == "FAILED"),
        "{ops:?}"
    );
    assert_eq!(t.outbox_names().len(), 1, "its bytes are kept");
    let c = t.s().conflicts();
    assert!(c.len() == 1 && c[0].0 == "failed-op", "{c:?}");

    // Taken when it is tried again.
    new().unwrap();
    assert_eq!(t.remote_bytes("S/New.cbz").unwrap(), b"new bytes");
}

/// A new OCR result or an upgrade that the provider refuses for good: only Bunko waited
/// for it, and makes the same one again when its job runs again. Its bytes go, and the
/// conflicts name the file, once however often it is refused.
#[test]
fn a_refused_result_nobody_waits_for_is_noted_once() {
    let t = T::new(
        FakeBackend::onedrive_like(),
        &[("S/Vol 1.cbz", b"one"), ("S/Vol 1.mokuro", b"old")],
    );
    t.wait_steady();
    t.fake.refuse_in_new_names("?");
    let write = |rel: &str, mode: Mode, origin: Origin| {
        let src = t.local("src", b"new");
        let e = fs::publish(
            &src,
            t.abs(rel),
            &WriteIntent::new(mode, origin, Durability::Sync),
        )
        .expect_err("refused");
        berr(&e).cloned()
    };
    for origin in [ocr(), ocr(), Origin::Upgrade] {
        t.fake.fail_next(FakeOp::Upload, BErr::TooLarge);
        let got = write("S/Vol 1.mokuro", Mode::Replace { base: None }, origin);
        assert_eq!(got, Some(BErr::TooLarge));
    }
    // A new file is no different.
    for _ in 0..2 {
        let got = write("S/Who?.mokuro", Mode::CreateNew, Origin::Upgrade);
        assert_eq!(got, Some(BErr::InvalidName));
    }
    let c = t.s().conflicts();
    let c: Vec<_> = c.iter().map(|c| (c.0.as_str(), c.1.as_str())).collect();
    assert_eq!(
        c,
        [
            ("failed-op", "S/Vol 1.mokuro"),
            ("failed-op", "S/Who?.mokuro")
        ]
    );
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    assert!(t.outbox_names().is_empty(), "{:?}", t.outbox_names());
    assert_eq!(t.remote_bytes("S/Vol 1.mokuro").unwrap(), b"old");
}

/// The same for the results that are handed over and sent later (a volume's first OCR result,
/// a cover). Their bytes go and one entry stays per file. From then on an OCR result there is
/// sent while its job waits, after a restart too: the job hears the refusal, and the volume
/// is not read again for nothing. Once the provider takes the file, the entry goes.
#[test]
fn a_refused_result_that_was_handed_over_is_noted_once_and_its_job_hears_the_next() {
    let mut t = T::new(FakeBackend::folder_like(), &[("S/Vol 1.cbz", b"one")]);
    t.wait_steady();
    // Refused where the file is made: the names themselves pass.
    let refuse = |t: &T| {
        let fake = Arc::downgrade(&t.fake);
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Upload
                && let Some(f) = fake.upgrade()
            {
                f.fail_next(op, BErr::InvalidName);
            }
        })));
    };
    refuse(&t);
    let publish = |t: &T, rel: &str, origin: Origin| {
        let src = t.local("src", b"new");
        fs::publish(&src, t.abs(rel), &deferred(origin, Mode::CreateNew)).map(drop)
    };
    let noted = |t: &T, files: &[&str]| {
        let c = t.s().conflicts();
        let c: Vec<_> = c.iter().map(|c| (c.0.as_str(), c.1.as_str())).collect();
        let want: Vec<_> = files.iter().map(|f| ("failed-op", *f)).collect();
        assert_eq!(c, want);
        let waits: Vec<_> = t.s().outbox();
        assert!(waits.iter().all(|o| o.state == "COMMITTED"), "{waits:?}");
        if !files.is_empty() {
            assert!(t.outbox_names().is_empty(), "{:?}", t.outbox_names());
        }
    };
    let (result, cover) = ("S/Vol 1.mokuro", "S/Vol 1.webp");
    publish(&t, result, ocr()).unwrap();
    t.idle();
    noted(&t, &[result]);
    for _ in 0..3 {
        publish(&t, cover, Origin::Thumbs).unwrap();
        t.idle();
        noted(&t, &[result, cover]);
    }
    for _ in 0..2 {
        let e = publish(&t, result, ocr()).expect_err("the job hears it");
        assert_eq!(berr(&e), Some(&BErr::InvalidName), "{e}");
        noted(&t, &[result, cover]);
        t.stop();
        t.start();
        t.wait_steady();
    }
    t.fake.set_call_hook(None);
    publish(&t, result, ocr()).unwrap();
    assert_eq!(t.remote_bytes(result).unwrap(), b"new");
    publish(&t, cover, Origin::Thumbs).unwrap();
    t.idle();
    noted(&t, &[]);
}

/// The export's files carry names the disk takes: on Windows, what it refuses is written
/// another way that can be read back (`bunko_core::local_names`).
#[test]
fn the_export_uses_names_windows_takes() {
    bunko_core::local_names::use_windows_rules();
    let t = T::new(FakeBackend::drive_like(), &[("Wait.../", b"")]);
    t.wait_steady();
    t.fake.throttle_for(Duration::from_secs(3600));
    t.publish(
        "Wait.../Who?.mokuro",
        b"result",
        deferred(ocr(), Mode::CreateNew),
    );
    let id = t.s().outbox()[0].id;
    let to = t.local("export", b"").with_file_name("exported");
    let at = |name: &str| to.join("Wait..␛046").join(name);
    let first = t.s().export_outbox(&to).unwrap();
    assert_eq!(first, [at("Who␛063.mokuro")]);
    // A name that is taken gets the op's number, as ever.
    let second = t.s().export_outbox(&to).unwrap();
    assert_eq!(second, [at(&format!("Who␛063 ({id}).mokuro"))]);
    for file in [&first[0], &second[0]] {
        assert_eq!(std::fs::read(file).unwrap(), b"result");
    }
}

// ---- An operation cut off by a stop, and what waits behind it ---------------------

/// Every kind of storage: those whose ids are paths, and those with ids of their own.
fn every_profile() -> Vec<Profile> {
    let mut all = path_id_profiles().to_vec();
    all.extend([
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("onedrive_like", FakeBackend::onedrive_like),
        ("mega_like", FakeBackend::mega_like),
    ]);
    all
}

/// Runs `test` on each of `profiles` at once, then fails naming every one it failed on.
fn each_profile(
    profiles: &[Profile],
    test: impl Fn(&'static str, fn() -> FakeBackend) + Send + Sync,
) {
    let test = &test;
    let failed: Vec<&str> = std::thread::scope(|s| {
        let runs: Vec<_> = profiles
            .iter()
            .map(|&(name, mk)| (name, s.spawn(move || test(name, mk))))
            .collect();
        let ended = runs.into_iter().map(|(name, run)| (name, run.join()));
        ended.filter(|(_, r)| r.is_err()).map(|(n, _)| n).collect()
    });
    assert!(failed.is_empty(), "failed on {failed:?}");
}

/// `op` is cut off at `point`, and the store is gone. Its feed ends as the op is sent: a
/// program that stops brings nothing more into the index.
fn cut_off(t: &mut T, point: &'static str, op: impl FnOnce(&T) -> std::io::Result<()>) {
    let sent = Arc::new(AtomicBool::new(false));
    let feed_ends = sent.clone();
    t.s().feed().set_page_hook(Some(Arc::new(move |_| {
        assert!(!feed_ends.load(Ordering::SeqCst), "the feed ends here");
    })));
    t.s().set_failpoint(Some(Arc::new(move |at: &str| {
        sent.fetch_or(at == "UPLOADING", Ordering::SeqCst);
        at == point
    })));
    assert!(op(t).is_err(), "cut off at {point}");
    t.stop();
    wait_until("the store to be gone", || Arc::strong_count(&t.fake) == 1);
}

/// A cover written now reaches the storage: nothing stands in its way.
fn a_later_write_is_sent(t: &T, what: &str) {
    t.publish("T/later.webp", b"later", cover());
    let t0 = Instant::now();
    while t.remote_bytes("T/later.webp").is_none() {
        let waits = || t.s().outbox();
        assert!(t0.elapsed() < WAIT, "{what}: not sent: {:?}", waits());
        std::thread::sleep(Duration::from_millis(5));
    }
    t.idle();
}

/// An operation that was cut off holds up no later write, whether its folder is gone since or
/// not. A move that the storage had carried out shows under the new name.
#[test]
fn an_operation_cut_off_holds_up_nothing() {
    each_profile(&every_profile(), |name, mk| {
        for op in ["put", "mkdir", "remove", "remove folder", "move"] {
            for (point, gone) in [
                ("UPLOADING", true),
                ("uploaded", true),
                ("UPLOADING", false),
                ("uploaded", false),
            ] {
                let what = format!("{name}, {op}, {point}, folder gone {gone}");
                let mut t = T::new(
                    mk(),
                    &[
                        ("S/v.cbz", b"zip"),
                        ("S/sub/w.cbz", b"deeper"),
                        ("T/a.cbz", b"other"),
                    ],
                );
                t.wait_steady();
                cut_off(&mut t, point, |t| match op {
                    "put" => fs::rename(t.local("new", b"new"), t.abs("S/new.cbz")),
                    "mkdir" => fs::create_dir(t.abs("S/new")),
                    "remove" => fs::remove_file(t.abs("S/v.cbz")),
                    "remove folder" => fs::remove_dir_all(t.abs("S/sub")),
                    _ => fs::rename(t.abs("S/v.cbz"), t.abs("S/x.cbz")),
                });
                if gone {
                    t.fake.reader_delete(&format!("{FOLDER}/S"));
                }
                t.start();
                t.wait_steady();
                t.idle();
                a_later_write_is_sent(&t, &what);
                t.sync_feed();
                if gone {
                    assert!(!fs::exists(t.abs("S")), "{what}");
                    let made_again = t.fake.node_at(&format!("{FOLDER}/S")).is_some();
                    assert!(!made_again, "{what}");
                } else if op == "move" {
                    let (is, was) = match point {
                        "uploaded" => ("S/x.cbz", "S/v.cbz"),
                        _ => ("S/v.cbz", "S/x.cbz"),
                    };
                    assert_eq!(fs::read(t.abs(is)).unwrap(), b"zip", "{what}");
                    assert!(!fs::exists(t.abs(was)), "{what}");
                }
            }
        }
    });
}

/// The rows an earlier version left, in every state: the ended ones stay as they are, the
/// ones that were cut off end, and writes are sent past them all.
#[test]
fn rows_of_an_earlier_version_hold_up_nothing() {
    each_profile(&every_profile(), |name, mk| {
        for state in ["CONFLICT", "FAILED", "UPLOADING"] {
            let what = format!("{name}, {state}");
            let mut t = T::new(mk(), &[("S/v.cbz", b"zip"), ("T/a.cbz", b"other")]);
            t.wait_steady();
            t.stop();
            wait_until("the store to be gone", || Arc::strong_count(&t.fake) == 1);
            let db = rusqlite::Connection::open(t.tmp.path().join("cloud/s/state.sqlite")).unwrap();
            // The columns as 0.8.0-beta.4 fills them, for things that are not there.
            let rows = [
                ("put", "Gone/v.cbz", None, None),
                ("mkdir", "Gone/new", None, None),
                ("move", "Gone/w.cbz", Some("Gone/v.cbz"), Some("gone-1")),
                ("move", "T/w.cbz", Some("T/v.cbz"), Some("gone-2")),
                ("trash", "Gone/x.cbz", None, Some("gone-3")),
                ("delete", "Gone/y.json", None, Some("gone-4")),
            ];
            for (i, (kind, dest, src, target)) in rows.iter().enumerate() {
                let next_at = if i % 2 == 0 { 0 } else { i64::MAX };
                db.execute(
                    "INSERT INTO outbox(op_id, seq, kind, dest, src, mode, origin, durability, \
                     target_pid, parent_pid, name, size, state, attempts, next_at, last_error, \
                     created_at) VALUES(?1, ?1, ?2, ?3, ?4, 'replace', 'admin', 'sync', ?5, \
                     'gone', 'v', 0, ?6, 1, ?7, 'the source is gone', 1)",
                    rusqlite::params![i as i64 + 1, kind, dest, src, target, state, next_at],
                )
                .unwrap();
            }
            drop(db);
            t.start();
            t.wait_steady();
            t.idle();
            a_later_write_is_sent(&t, &what);
            let ended = t
                .s()
                .outbox()
                .into_iter()
                .filter(|o| o.dest != "T/later.webp");
            let ended: Vec<&str> = ended.map(|o| o.state).collect();
            match state {
                // What was to be deleted is gone: those two are done.
                "UPLOADING" => assert_eq!(ended, ["CONFLICT"; 4], "{what}"),
                _ => assert_eq!(ended, [state; 6], "{what}: as they were"),
            }
        }
    });
}
