//! The automatic case merge (spec §5.9 "The merge (owner decision)", §13 case-merge
//! cases): FakeBackend profiles Drive-like, MEGA-like and plain (case-sensitive)
//! WebDAV, real temp dirs, real time, a store driven from std threads.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::{
    BErr, Backend, CaseMergePolicy, CloudHooks, MergeChoice, MergeRecord, OpCtx, RemoteStore,
    RemoteStoreConfig, ResolveChoice, SubmissionResult, UploadSource, UploadTarget,
};
use bunko_store::{Health, LibraryStore, MountGuard, WatchEvent, fs};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_millis(300);

type Store = RemoteStore<FakeBackend>;

// ---- the server's side, recorded --------------------------------------------------

#[derive(Default)]
struct Rec {
    merged: Mutex<Vec<(String, String, bool)>>,
    removed: Mutex<Vec<(String, bool)>>,
    moved: Mutex<Vec<(String, String)>>,
    submissions: Mutex<Vec<(String, Vec<u8>)>>,
    root: Mutex<PathBuf>,
}

impl Rec {
    fn rel(&self, p: &Path) -> String {
        p.strip_prefix(&*self.root.lock())
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| p.display().to_string())
    }
}

impl CloudHooks for Rec {
    fn moved(&self, from: &Path, to: &Path, _is_dir: bool) {
        self.moved.lock().push((self.rel(from), self.rel(to)));
    }
    fn removed(&self, path: &Path, is_dir: bool) {
        self.removed.lock().push((self.rel(path), is_dir));
    }
    fn sidecar_overwritten(&self, _path: &Path) {}
    fn series_submission(&self, dir: &Path, bytes: &[u8]) -> SubmissionResult {
        self.submissions
            .lock()
            .push((self.rel(dir), bytes.to_vec()));
        SubmissionResult::Applied
    }
    fn ocr_discarded(&self, _path: &Path) {}
    fn merged(&self, from: &Path, to: &Path, is_dir: bool) {
        self.merged
            .lock()
            .push((self.rel(from), self.rel(to), is_dir));
    }
}

struct Policy {
    choice: Mutex<MergeChoice>,
    busy: Mutex<Vec<PathBuf>>,
    audits: Mutex<Vec<MergeRecord>>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            choice: Mutex::new(MergeChoice::Block),
            busy: Mutex::default(),
            audits: Mutex::default(),
        }
    }
}

impl CaseMergePolicy for Policy {
    fn prefer_main(&self, _a: &Path, _b: &Path) -> MergeChoice {
        *self.choice.lock()
    }
    fn busy(&self, path: &Path) -> bool {
        self.busy
            .lock()
            .iter()
            .any(|b| b == path || b.starts_with(path))
    }
    fn audit(&self, m: &MergeRecord) {
        self.audits.lock().push(m.clone());
    }
}

// ---- the harness ------------------------------------------------------------------

struct T {
    tmp: TempDir,
    root: PathBuf,
    fake: Arc<FakeBackend>,
    store: Option<Arc<Store>>,
    mount: Option<MountGuard>,
    hooks: Arc<Rec>,
    policy: Arc<Policy>,
    open: Arc<AtomicBool>,
    tune: fn(&mut RemoteStoreConfig),
}

fn no_tune(_: &mut RemoteStoreConfig) {}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

impl T {
    /// A store over `fake` whose reader folder holds `files` (created in order, so
    /// earlier entries are older: the first spelling of a folder wins).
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
            hooks: Arc::default(),
            policy: Arc::default(),
            open: Arc::new(AtomicBool::new(true)),
            tune,
        };
        *t.hooks.root.lock() = t.root.clone();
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
        cfg.quiet = QUIET;
        cfg.merge_interval = Duration::from_millis(50);
        (self.tune)(&mut cfg);
        cfg
    }

    fn start(&mut self) {
        let store = RemoteStore::open_shared(self.cfg(), self.fake.clone()).unwrap();
        let open = self.open.clone();
        store.set_lease_gate(Arc::new(move || open.load(Ordering::Acquire)));
        store.set_hooks(self.hooks.clone());
        self.mount = Some(bunko_store::mount(store.clone() as Arc<dyn LibraryStore>));
        self.store = Some(store);
    }

    fn policy(&self) {
        self.s().set_case_merge_policy(self.policy.clone());
    }

    /// A crash: the store goes, nothing more is written.
    fn stop(&mut self) {
        self.mount = None;
        self.store = None;
    }

    fn s(&self) -> &Arc<Store> {
        self.store.as_ref().unwrap()
    }

    fn steady(&self) {
        assert!(self.s().wait_steady(WAIT), "{:?}", self.s().engine_state());
        wait_until("adoption", || self.s().adopted());
    }

    fn abs(&self, rel: &str) -> PathBuf {
        let mut p = self.root.clone();
        for s in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(s);
        }
        p
    }

    fn at(&self, rel: &str) -> Option<bunko_remote::RNode> {
        self.fake.node_at(&format!("{FOLDER}/{rel}"))
    }

    fn bytes(&self, rel: &str) -> Option<Vec<u8>> {
        self.at(rel).and_then(|n| self.fake.content(&n.pid))
    }

    /// Names of the live children of a cloud folder, sorted.
    fn names(&self, rel: &str) -> Vec<String> {
        let Some(dir) = self.at(rel) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        rt().block_on(self.fake.list_dir(&dir.pid, &mut |n| {
            out.push(String::from_utf8_lossy(&n.name_raw).into_owned())
        }))
        .unwrap();
        out.sort();
        out
    }

    fn done_merges(&self) -> usize {
        self.s()
            .recent_merges()
            .iter()
            .filter(|m| m.state == "done")
            .count()
    }

    fn wait_merges(&self, n: usize) {
        wait_until(&format!("{n} finished merge(s)"), || {
            self.done_merges() >= n
        });
    }

    fn blocked(&self) -> Vec<bunko_remote::Conflict> {
        self.s()
            .conflict_rows()
            .into_iter()
            .filter(|c| c.kind == "case-merge-blocked")
            .collect()
    }

    /// One more feed cycle, delivered.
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
}

type Profile = (&'static str, fn() -> FakeBackend);

fn profiles() -> Vec<Profile> {
    vec![
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("mega_like", FakeBackend::mega_like),
        ("webdav_plain", FakeBackend::webdav_plain),
        // A local folder on a case-sensitive filesystem. Its case-folding sibling
        // (`folder_like_ci`) cannot hold two spellings, so there is nothing to merge.
        ("folder_like", FakeBackend::folder_like),
    ]
}

// ---- the basic merge, every profile -----------------------------------------------

#[test]
fn case_variants_merge_into_the_oldest_spelling() {
    for (name, make) in profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("kingdom/Vol 2.cbz", b"two"),
                ("kingdom/Vol 2.mokuro", b"{\"pages\":[]}"),
            ],
        );
        t.steady();
        assert!(t.at("kingdom").is_some(), "{name}: two variants before");
        t.policy();
        t.wait_merges(1);
        assert_eq!(
            t.names("Kingdom"),
            ["Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"],
            "{name}"
        );
        assert!(t.at("kingdom").is_none(), "{name}: the loser is trashed");
        assert_eq!(t.bytes("Kingdom/Vol 2.cbz").unwrap(), b"two", "{name}");
        // The index follows at COMMITTED; the hooks ran once per file.
        assert!(fs::is_file(t.abs("Kingdom/Vol 2.cbz")), "{name}");
        assert!(!fs::exists(t.abs("kingdom")), "{name}");
        let mut merged = t.hooks.merged.lock().clone();
        merged.sort();
        assert_eq!(
            merged,
            [
                (
                    "kingdom/Vol 2.cbz".to_string(),
                    "Kingdom/Vol 2.cbz".to_string(),
                    false
                ),
                (
                    "kingdom/Vol 2.mokuro".to_string(),
                    "Kingdom/Vol 2.mokuro".to_string(),
                    false
                ),
            ],
            "{name}"
        );
        // The feed's echo runs no hooks and counts toward nothing.
        t.sync_feed();
        assert!(
            t.hooks.moved.lock().is_empty(),
            "{name}: echoes run no hooks"
        );
        assert!(t.hooks.removed.lock().is_empty(), "{name}");
        assert_eq!(t.s().health(), Health::Online, "{name}");
        let rec = &t.s().recent_merges()[0];
        assert_eq!(
            (
                rec.winner.as_str(),
                rec.losers.clone(),
                rec.moved,
                rec.origin.as_str()
            ),
            ("Kingdom", vec!["kingdom".to_string()], 2, "auto"),
            "{name}"
        );
        assert_eq!(t.policy.audits.lock().len(), 1, "{name}: audited");
        assert!(
            t.s().conflicts().is_empty(),
            "{name}: {:?}",
            t.s().conflicts()
        );
    }
}

#[test]
fn a_feed_poll_between_a_merge_step_and_its_commit_still_sees_an_own_echo() {
    // Every merge move and trash answers slowly: the change is already at the
    // provider (MEGA's push wakes the feed at once) and the feed polls it before
    // the step's COMMITTED rewrite of the ledger and the index.
    for (name, make) in profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("kingdom/Vol 2.cbz", b"two"),
                ("kingdom/Vol 2.mokuro", b"{\"pages\":[]}"),
            ],
        );
        t.steady();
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
        t.policy();
        t.wait_merges(1);
        t.fake.set_after_hook(None);
        t.fake.set_call_hook(None);
        assert!(
            raced.load(Ordering::SeqCst) >= 1,
            "{name}: a poll ran between a step's provider call and its commit"
        );
        t.sync_feed();
        assert_eq!(
            t.names("Kingdom"),
            ["Vol 1.cbz", "Vol 2.cbz", "Vol 2.mokuro"],
            "{name}"
        );
        assert!(t.at("kingdom").is_none(), "{name}");
        assert!(fs::is_file(t.abs("Kingdom/Vol 2.mokuro")), "{name}");
        assert!(!fs::exists(t.abs("kingdom")), "{name}");
        let mut merged = t.hooks.merged.lock().clone();
        merged.sort();
        assert_eq!(
            merged,
            [
                (
                    "kingdom/Vol 2.cbz".to_string(),
                    "Kingdom/Vol 2.cbz".to_string(),
                    false
                ),
                (
                    "kingdom/Vol 2.mokuro".to_string(),
                    "Kingdom/Vol 2.mokuro".to_string(),
                    false
                ),
            ],
            "{name}: once per file"
        );
        assert!(
            t.hooks.moved.lock().is_empty(),
            "{name}: echoes run no hooks: {:?}",
            t.hooks.moved.lock()
        );
        assert!(t.hooks.removed.lock().is_empty(), "{name}");
        assert_eq!(t.s().health(), Health::Online, "{name}");
    }
}

#[test]
fn folders_merge_recursively() {
    for (name, make) in profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Extras/a.jpg", b"a"),
                ("kingdom/extras/b.jpg", b"b"),
                ("kingdom/Other/c.jpg", b"c"),
            ],
        );
        t.steady();
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.names("Kingdom"), ["Extras", "Other"], "{name}");
        assert_eq!(t.names("Kingdom/Extras"), ["a.jpg", "b.jpg"], "{name}");
        assert_eq!(t.names("Kingdom/Other"), ["c.jpg"], "{name}");
        assert!(t.at("kingdom").is_none(), "{name}");
        // A folder only the loser had moves whole (one hook, for the folder).
        assert!(
            t.hooks
                .merged
                .lock()
                .contains(&("kingdom/Other".into(), "Kingdom/Other".into(), true)),
            "{name}: {:?}",
            t.hooks.merged.lock()
        );
    }
}

#[test]
fn an_identical_copy_in_the_loser_goes_to_the_trash() {
    for (name, make) in profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"same"),
                ("kingdom/Vol 1.cbz", b"same"),
            ],
        );
        t.steady();
        let loser = t.at("kingdom/Vol 1.cbz").unwrap().pid;
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz"], "{name}");
        assert!(t.at("kingdom").is_none(), "{name}");
        assert!(t.fake.trashed_log().contains(&loser), "{name}");
        assert!(t.fake.deleted_log().is_empty(), "{name}: never deleted");
        assert_eq!(
            *t.hooks.removed.lock(),
            [("kingdom/Vol 1.cbz".to_string(), false)],
            "{name}"
        );
    }
}

/// A step in a folder that refuses writes: the merge stays open under the recent merges,
/// with no conflict, and ends once the folder takes writes.
#[test]
fn a_merge_that_waits_for_a_refusing_folder_stays_open() {
    let t = T::new(
        FakeBackend::webdav_plain(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.cbz", b"same"),
        ],
    );
    t.steady();
    t.fake.refuse_writes_in(&[&format!("{FOLDER}/kingdom")]);
    t.policy();
    wait_until("the step to be tried again", || {
        t.fake.calls(FakeOp::Trash) >= 3
    });
    let merges = t.s().recent_merges();
    assert_eq!(merges.len(), 1, "{merges:?}");
    assert_eq!(merges[0].state, "open", "{merges:?}");
    assert!(t.blocked().is_empty());
    assert_eq!(t.names("kingdom"), ["Vol 1.cbz"]);
    t.fake.refuse_writes_in(&[]);
    t.wait_merges(1);
    assert!(t.at("kingdom").is_none());
}

#[test]
fn a_different_copy_blocks_its_group_and_keeps_the_loser() {
    for (name, make) in profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"winner"),
                ("kingdom/Vol 1.cbz", b"loser!"),
                ("kingdom/Vol 1.mokuro", b"{}"),
                ("kingdom/Vol 2.cbz", b"two"),
            ],
        );
        t.steady();
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz"], "{name}");
        // The whole group stays in the loser; the folder is not trashed.
        assert_eq!(t.names("kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"], "{name}");
        let b = t.blocked();
        assert_eq!(b.len(), 1, "{name}: {b:?}");
        assert_eq!(b[0].path, "kingdom/Vol 1.cbz", "{name}");
        assert_eq!(
            b[0].this,
            ["kingdom/Vol 1.cbz", "kingdom/Vol 1.mokuro"],
            "{name}"
        );
        assert_eq!(b[0].that, ["Kingdom/Vol 1.cbz"], "{name}");
        // The next passes do not record it again.
        std::thread::sleep(QUIET * 2);
        assert_eq!(t.blocked().len(), 1, "{name}");
    }
}

// ---- when ---------------------------------------------------------------------------

#[test]
fn a_variant_still_changing_is_left_alone_until_quiet() {
    // The quiet period runs from when the store notes a change, which trails the
    // reader's upload by the feed's latency (a second or more under load): with the
    // usual QUIET two arrivals could be noted farther apart than it, and the merge
    // rightly started mid-loop. A longer one here, each arrival waited for until the
    // merge has noted it, and a check that no two came farther apart than it.
    const LONG: Duration = Duration::from_secs(5);
    fn tune(c: &mut RemoteStoreConfig) {
        c.quiet = LONG;
    }
    let t = T::with(
        FakeBackend::drive_like(),
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
        tune,
    );
    t.steady();
    // The merge's own sink was registered first, so it has noted what this one sees.
    let seen: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let s2 = seen.clone();
    let _watch = t
        .s()
        .watch(Arc::new(move |e: WatchEvent| {
            if let WatchEvent::Added { path, .. } = e {
                s2.lock().push(path);
            }
        }))
        .unwrap();
    // A reader keeps uploading into the loser: each arrival resets its quiet period.
    let arrive = |i: usize| -> Instant {
        let put = Instant::now();
        t.fake
            .reader_put(&format!("{FOLDER}/kingdom/extra {i}.jpg"), b"x");
        t.s().feed().poll_now();
        let p = t.abs(&format!("kingdom/extra {i}.jpg"));
        wait_until(&format!("extra {i} noted"), || seen.lock().contains(&p));
        put
    };
    let mut prev = arrive(0);
    // The policy goes in once a change is fresh (the adoption's may be old already).
    t.policy();
    for i in 1..8 {
        let put = arrive(i);
        let merges = t.s().recent_merges();
        // Every pass so far saw a change noted after `prev`'s upload began.
        let gap = prev.elapsed();
        assert!(
            gap < LONG,
            "the harness fell behind: {gap:?} between arrivals"
        );
        assert!(merges.is_empty(), "still uploading: {merges:?}");
        prev = put;
    }
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom").len(), 10);
    assert!(t.at("kingdom").is_none());
}

#[test]
fn no_merge_while_suspect() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 3;
    }
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("Kingdom/Vol 1.cbz".into(), b"one".to_vec()),
        ("kingdom/Vol 2.cbz".into(), b"two".to_vec()),
    ];
    for i in 0..10 {
        files.push((format!("Other/f{i}.jpg"), b"x".to_vec()));
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_slice()))
        .collect();
    let t = T::with(FakeBackend::drive_like(), &refs, tune);
    t.steady();
    for i in 0..10 {
        t.fake.reader_delete(&format!("{FOLDER}/Other/f{i}.jpg"));
    }
    t.sync_feed();
    wait_until("suspect", || t.s().health() == Health::Suspect);
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0, "no merge while Suspect");
    assert!(t.at("kingdom").is_some());
    t.s().feed().confirm_suspect();
    t.sync_feed();
    t.wait_merges(1);
    assert!(t.at("kingdom").is_none());
}

#[test]
fn no_merge_in_standby() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.lease = true;
    }
    let fake = FakeBackend::drive_like();
    let marker = serde_json::json!({
        "version": 1, "kind": "mokuro-bunko", "instance_id": "other-install",
        "boot_id": "b", "instance_name": "nas", "epoch": 5,
        "claimed_at": "2026-10-12T10:00:00Z", "ttl_s": 900, "state": "active"
    });
    fake.reader_mkdir(FOLDER);
    fake.reader_put(
        &format!("{FOLDER}/.mokuro-bunko.json"),
        &serde_json::to_vec(&marker).unwrap(),
    );
    let t = T::with(
        fake,
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
        tune,
    );
    t.steady();
    wait_until("standby", || {
        t.s().health() == Health::LeaseHeld { by: "nas".into() }
    });
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0);
    assert!(t.at("kingdom").is_some());
    assert_eq!(t.fake.calls(FakeOp::Update), 0);
}

#[test]
fn no_merge_while_an_ocr_claim_or_an_upgrade_runs_under_a_variant() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
    );
    t.steady();
    // The scheduler holds a claim on (or spools, or the census judges) a loser volume.
    t.policy.busy.lock().push(t.abs("kingdom/Vol 2.cbz"));
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0);
    assert!(!t.s().merge_busy(&t.abs("kingdom/Vol 2.cbz")));
    t.policy.busy.lock().clear();
    t.s().merge_now();
    t.wait_merges(1);
}

// ---- safety -------------------------------------------------------------------------

#[test]
fn a_crash_mid_merge_resumes_after_restart() {
    let mut t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"one"),
            ("kingdom/Vol 2.cbz", b"two"),
            ("kingdom/Vol 3.cbz", b"three"),
        ],
    );
    t.steady();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    t.s().set_failpoint(Some(Arc::new(move |p: &str| {
        p == "MERGE_MOVED" && n2.fetch_add(1, Ordering::SeqCst) == 0
    })));
    t.policy();
    wait_until("the crash", || t.s().crashed());
    assert_eq!(t.s().recent_merges()[0].state, "open");
    t.stop();
    // The move reached the provider; nothing was recorded after it.
    t.start();
    t.steady();
    assert!(
        t.s().merge_busy(&t.abs("kingdom/Vol 3.cbz")),
        "the open group is busy again at once"
    );
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz", "Vol 3.cbz"]);
    assert!(t.at("kingdom").is_none());
    assert!(!t.s().merge_busy(&t.abs("Kingdom/Vol 3.cbz")));
}

#[test]
fn a_reader_upload_into_the_loser_during_the_merge_is_merged_next_pass() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
    );
    t.steady();
    let fake = t.fake.clone();
    let once = Arc::new(AtomicBool::new(false));
    let o2 = once.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
            fake.reader_put(&format!("{FOLDER}/kingdom/Vol 3.cbz"), b"three");
        }
    })));
    t.policy();
    t.wait_merges(1);
    // The finish saw Vol 3 in the loser: not trashed.
    assert_eq!(t.names("kingdom"), ["Vol 3.cbz"]);
    t.fake.set_call_hook(None);
    t.sync_feed();
    t.wait_merges(2);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz", "Vol 3.cbz"]);
    assert!(t.at("kingdom").is_none());
}

#[test]
fn a_merge_past_the_d19_threshold_is_not_suspect_and_hooks_run_once_per_file() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 3;
    }
    let mut files: Vec<(String, Vec<u8>)> = vec![("Kingdom/Vol 0.cbz".into(), b"zero".to_vec())];
    for i in 1..=20 {
        files.push((format!("kingdom/Vol {i}.cbz"), format!("v{i}").into_bytes()));
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_slice()))
        .collect();
    let t = T::with(FakeBackend::drive_like(), &refs, tune);
    t.steady();
    t.policy();
    t.wait_merges(1);
    t.sync_feed();
    t.sync_feed();
    assert_eq!(
        t.s().health(),
        Health::Online,
        "moves and trashes are own echoes"
    );
    assert_eq!(t.names("Kingdom").len(), 21);
    assert_eq!(t.hooks.merged.lock().len(), 20, "once per file");
    assert!(t.hooks.moved.lock().is_empty());
}

#[test]
fn suspect_mid_merge_pauses_and_resumes_from_the_journal() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 3;
    }
    let mut files: Vec<(String, Vec<u8>)> = vec![("Kingdom/Vol 0.cbz".into(), b"zero".to_vec())];
    for i in 1..=4 {
        files.push((format!("kingdom/Vol {i}.cbz"), format!("v{i}").into_bytes()));
    }
    for i in 0..10 {
        files.push((format!("Other/f{i}.jpg"), b"x".to_vec()));
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_slice()))
        .collect();
    let t = T::with(FakeBackend::drive_like(), &refs, tune);
    t.steady();
    // As the second move starts (its stat; no feed page applies during the provider
    // call itself, the commit window), the reader removes a lot elsewhere and the
    // feed sees it.
    let fake = t.fake.clone();
    let store = Arc::downgrade(t.s());
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    let fired = Arc::new(AtomicBool::new(false));
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update {
            n2.fetch_add(1, Ordering::SeqCst);
        }
        if op == FakeOp::Stat
            && n2.load(Ordering::SeqCst) == 1
            && !fired.swap(true, Ordering::SeqCst)
        {
            for i in 0..10 {
                fake.reader_delete(&format!("{FOLDER}/Other/f{i}.jpg"));
            }
            if let Some(s) = store.upgrade() {
                s.feed().poll_now();
                let t0 = Instant::now();
                while s.health() != Health::Suspect && t0.elapsed() < WAIT {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    })));
    t.policy();
    wait_until("suspect", || t.s().health() == Health::Suspect);
    // The second move was past its gate check when the hook ran: it goes on to its
    // provider call and COMMITTED (several state-db writes, which can take seconds
    // under load) before the group can pause. Then give a merge that wrongly went on
    // the time to take a third step.
    wait_until("the second move", || {
        t.s().recent_merges().first().is_some_and(|m| m.moved >= 2)
    });
    std::thread::sleep(QUIET * 2);
    let rec = t.s().recent_merges()[0].clone();
    assert_eq!(rec.state, "open", "paused, not finished");
    assert_eq!(rec.moved, 2);
    assert!(t.s().merge_busy(&t.abs("kingdom/Vol 4.cbz")));
    assert_eq!(t.names("kingdom").len(), 2);
    t.fake.set_call_hook(None);
    t.s().feed().confirm_suspect();
    t.sync_feed();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom").len(), 5);
    assert!(t.at("kingdom").is_none());
}

// ---- volume groups ------------------------------------------------------------------

fn mokuro(text: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"version": "0.2.1", "pages": [], "note": text})).unwrap()
}

/// The picked main stays; the other goes to the provider's trash, with no layer written
/// (owner decision, 2026-11-01).
#[test]
fn differing_main_sidecars_keep_the_one_matching_the_primary_recipe() {
    // The winner's matches: the loser's is trashed, no copy kept.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.mokuro", &mokuro("winner")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.mokuro", &mokuro("loser")),
        ],
    );
    t.steady();
    let loser_main = t.at("kingdom/Vol 1.mokuro").unwrap().pid;
    let uploads = t.fake.upload_log().len();
    *t.policy.choice.lock() = MergeChoice::A;
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"]);
    assert_eq!(t.bytes("Kingdom/Vol 1.mokuro").unwrap(), mokuro("winner"));
    assert!(t.at("kingdom").is_none());
    assert!(
        t.fake.trashed_log().contains(&loser_main),
        "the loser's main is in the provider's trash"
    );
    assert!(t.fake.deleted_log().is_empty(), "nothing deleted for good");
    assert_eq!(t.fake.upload_log().len(), uploads, "no layer written");

    // The loser's matches: its main replaces the winner's in place, no copy kept.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.mokuro", &mokuro("winner")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.mokuro", &mokuro("loser")),
        ],
    );
    t.steady();
    *t.policy.choice.lock() = MergeChoice::B;
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.bytes("Kingdom/Vol 1.mokuro").unwrap(), mokuro("loser"));
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"]);

    // Upgrades off, or neither (or both) matching: the group is blocked.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.mokuro", &mokuro("winner")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.mokuro", &mokuro("loser")),
        ],
    );
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    assert_eq!(t.names("kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"]);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"]);
}

fn stamped_mokuro(text: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "pages": [], "note": text, "ocr_engine": {"id": "hayai-nova", "detector": "rtdetr"}
    }))
    .unwrap()
}

/// The loser's main wins: it replaces the winner's in place, with no copy kept (stamped
/// or not); the winner's is never trashed before the replacement is in.
#[test]
fn a_winning_loser_main_replaces_the_winners_in_place_with_no_copy() {
    for (name, make) in [
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("mega_like", FakeBackend::mega_like),
        ("webdav_cas", FakeBackend::webdav_cas),
    ] {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"same"),
                ("Kingdom/Vol 1.mokuro", &stamped_mokuro("winner")),
                ("kingdom/Vol 1.cbz", b"same"),
                ("kingdom/Vol 1.mokuro", &mokuro("loser")),
            ],
        );
        t.steady();
        let old_main = t.at("Kingdom/Vol 1.mokuro").unwrap().pid;
        let loser_main = t.at("kingdom/Vol 1.mokuro").unwrap().pid;
        *t.policy.choice.lock() = MergeChoice::B;
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"], "{name}");
        assert_eq!(
            t.bytes("Kingdom/Vol 1.mokuro").unwrap(),
            mokuro("loser"),
            "{name}"
        );
        assert!(t.at("kingdom").is_none(), "{name}");
        let trashed = t.fake.trashed_log();
        assert!(
            trashed.contains(&loser_main),
            "{name}: the loser's copy is trashed"
        );
        if name == "mega_like" {
            // A replace there is a new node: the old one leaves after the commit.
            assert_ne!(
                t.at("Kingdom/Vol 1.mokuro").unwrap().pid,
                old_main,
                "{name}"
            );
        } else {
            // Replaced in place: same node, new version.
            assert_eq!(
                t.at("Kingdom/Vol 1.mokuro").unwrap().pid,
                old_main,
                "{name}"
            );
        }
        assert!(t.fake.deleted_log().is_empty(), "{name}: nothing deleted");
        assert!(
            t.s().conflicts().is_empty(),
            "{name}: {:?}",
            t.s().conflicts()
        );
        // The DB hooks: the loser's OCR row now names the winner's main.
        assert!(
            t.hooks.merged.lock().contains(&(
                "kingdom/Vol 1.mokuro".into(),
                "Kingdom/Vol 1.mokuro".into(),
                false
            )),
            "{name}: {:?}",
            t.hooks.merged.lock()
        );
    }
}

#[test]
fn a_refused_replace_leaves_the_winners_main_and_blocks_the_group() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.mokuro", &mokuro("winner")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.mokuro", &mokuro("loser")),
        ],
    );
    t.steady();
    // The replace, the group's only upload, gets a 412.
    let fake = t.fake.clone();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Upload && n2.fetch_add(1, Ordering::SeqCst) == 0 {
            fake.fail_next(FakeOp::Upload, BErr::PreconditionFailed);
        }
    })));
    *t.policy.choice.lock() = MergeChoice::B;
    t.policy();
    t.wait_merges(1);
    assert_eq!(n.load(Ordering::SeqCst), 1, "only the refused replace");
    assert_eq!(t.bytes("Kingdom/Vol 1.mokuro").unwrap(), mokuro("winner"));
    assert_eq!(t.names("kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"]);
    assert!(
        t.fake.trashed_log().is_empty(),
        "nothing of the group is trashed"
    );
    let b = t.blocked();
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].this, ["kingdom/Vol 1.mokuro"]);
    assert_eq!(b[0].that, ["Kingdom/Vol 1.mokuro"]);
}

#[test]
fn identical_archives_move_a_loser_only_layer_in_under_the_winners_stem() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("kingdom/vol 1.cbz", b"same"),
            ("kingdom/vol 1.edit.mokuro", &mokuro("edit")),
            ("kingdom/vol 1.webp", b"cover"),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(
        t.names("Kingdom"),
        ["Vol 1.cbz", "Vol 1.edit.mokuro", "Vol 1.webp"]
    );
    assert!(t.at("kingdom").is_none());
    assert!(t.hooks.merged.lock().contains(&(
        "kingdom/vol 1.edit.mokuro".into(),
        "Kingdom/Vol 1.edit.mokuro".into(),
        false
    )));
}

/// Rule 2: with no `vol 1.5.cbz` listed, `vol 1.5.mokuro` is layer `5` of `vol 1`
/// (all-digit ids are layers when the listing says so), and moves in with it.
#[test]
fn a_digit_only_layer_id_groups_as_a_layer() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("kingdom/vol 1.cbz", b"same"),
            ("kingdom/vol 1.5.mokuro", &mokuro("five")),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom"), ["Vol 1.5.mokuro", "Vol 1.cbz"]);
    assert!(t.at("kingdom").is_none());
}

/// Rule 2 reads layer ids folded: the loser's `Vol 1.GCV.mokuro` is the winner's layer
/// `gcv`, so an identical copy merges as one layer (the loser's goes to the trash).
#[test]
fn a_miscased_layer_id_merges_as_the_same_layer() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.gcv.mokuro", &mokuro("layer")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.GCV.mokuro", &mokuro("layer")),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.gcv.mokuro"]);
    assert_eq!(
        t.bytes("Kingdom/Vol 1.gcv.mokuro").unwrap(),
        mokuro("layer")
    );
    assert!(t.at("kingdom").is_none());
}

#[test]
fn an_unstamped_layer_whose_id_the_winner_uses_moves_in_as_the_next_free_id() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.edit.mokuro", &mokuro("mine")),
            ("Kingdom/Vol 1.webp", b"cover-w"),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.edit.mokuro", &mokuro("theirs")),
            ("kingdom/Vol 1.webp", b"cover-l"),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(
        t.names("Kingdom"),
        [
            "Vol 1.cbz",
            "Vol 1.edit-2.mokuro",
            "Vol 1.edit.mokuro",
            "Vol 1.webp"
        ]
    );
    assert_eq!(
        t.bytes("Kingdom/Vol 1.edit-2.mokuro").unwrap(),
        mokuro("theirs")
    );
    // The winner has a cover: the loser's is trashed.
    assert_eq!(t.bytes("Kingdom/Vol 1.webp").unwrap(), b"cover-w");
    assert!(t.at("kingdom").is_none());
}

#[test]
fn a_differing_curated_layer_moves_in_as_curated_2() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("Kingdom/Vol 1.curated.mokuro", &mokuro("ours")),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.curated.mokuro", &mokuro("theirs")),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(
        t.names("Kingdom"),
        [
            "Vol 1.cbz",
            "Vol 1.curated-2.mokuro",
            "Vol 1.curated.mokuro"
        ]
    );
    assert_eq!(
        t.bytes("Kingdom/Vol 1.curated-2.mokuro").unwrap(),
        mokuro("theirs")
    );
    assert!(t.at("kingdom").is_none());
}

#[test]
fn unstamped_layer_ids_are_read_folded() {
    use bunko_remote::merge::is_unstamped_layer_id;
    // Ids are read folded (sidecar names rule 2): `EDIT` is `edit`.
    for id in ["edit", "edit-2", "curated", "curated-3", "EDIT", "Curated"] {
        assert!(is_unstamped_layer_id(id), "{id}");
    }
    // `pre-upgrade` and `previous-ocr` are hand-made ids like any other.
    for id in ["hayai-nova", "editor", "pre-upgrade", "previous-ocr"] {
        assert!(!is_unstamped_layer_id(id), "{id}");
    }
}

#[test]
fn the_losers_series_json_is_folded_in_as_a_submission_then_trashed() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"one"),
            ("Kingdom/series.json", b"{\"title\":\"Kingdom\"}"),
            ("kingdom/series.json", b"{\"title\":\"kingdom\",\"x\":1}"),
        ],
    );
    t.steady();
    let loser = t.at("kingdom/series.json").unwrap();
    t.policy();
    t.wait_merges(1);
    assert!(t.at("kingdom").is_none());
    assert!(t.fake.trashed_log().contains(&loser.pid));
    assert!(t.hooks.submissions.lock().contains(&(
        "Kingdom".into(),
        b"{\"title\":\"kingdom\",\"x\":1}".to_vec()
    )));
    assert!(t.s().submissions().contains(&(
        "Kingdom/series.json".into(),
        loser.cver,
        "applied".into()
    )));
    assert_eq!(
        t.bytes("Kingdom/series.json").unwrap(),
        b"{\"title\":\"Kingdom\"}"
    );
}

/// The loser's `series.json` is folded in as its facts only, as a duplicate merge's
/// losing copy is. Before the merge either spelling's file is applied whole as it
/// arrives (it is a folder of its own to readers); the merge only replays that
/// version, and its `volumes` and `spine_offset`, guarded by no time, would put back an
/// alignment the winner's file has changed since.
#[test]
fn the_losers_series_json_submits_only_its_facts() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"one"),
            ("Kingdom/series.json", b"{\"title\":\"Kingdom\"}"),
            (
                "kingdom/series.json",
                b"{\"title\":\"kingdom\",\"spine_offset\":40,\"volumes\":[{\"volume_uuid\":\"v1\",\"offset\":3}]}",
            ),
        ],
    );
    t.steady();
    // Before the merge each spelling is its own folder to readers, and first adoption
    // took each one's file whole, as the feed takes any write to either.
    let adopted = t.hooks.submissions.lock().clone();
    assert!(
        adopted.iter().any(|(dir, body)| dir == "kingdom"
            && String::from_utf8_lossy(body).contains("spine_offset")),
        "{adopted:?}"
    );
    t.policy();
    t.wait_merges(1);
    assert!(t.at("kingdom").is_none());
    // The merge's own submission replays that old version: its facts only, never its
    // untimed alignment.
    let merged = t.hooks.submissions.lock()[adopted.len()..].to_vec();
    assert_eq!(
        merged,
        [("Kingdom".to_string(), b"{\"title\":\"kingdom\"}".to_vec())]
    );
}

#[test]
fn same_folder_file_variants_merge_by_rename() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("S/Vol 1.cbz", b"same"),
            ("S/vol 1.cbz", b"same"),
            ("S/vol 1.mokuro", &mokuro("ocr")),
        ],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("S"), ["Vol 1.cbz", "Vol 1.mokuro"]);
    assert_eq!(t.bytes("S/Vol 1.mokuro").unwrap(), mokuro("ocr"));
}

#[test]
fn same_folder_variants_of_a_plain_file_merge_or_block() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("S/Cover.jpg", b"same"),
            ("S/cover.jpg", b"same"),
            ("S/Notes.txt", b"one"),
            ("S/notes.txt", b"two"),
        ],
    );
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    t.wait_merges(1);
    assert_eq!(t.names("S"), ["Cover.jpg", "Notes.txt", "notes.txt"]);
    let b = t.blocked();
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(
        (b[0].this.clone(), b[0].that.clone()),
        (
            vec!["S/notes.txt".to_string()],
            vec!["S/Notes.txt".to_string()]
        )
    );
}

// ---- moves --------------------------------------------------------------------------

#[test]
fn a_webdav_overwrite_f_412_blocks_the_group() {
    let t = T::new(
        FakeBackend::webdav_plain(),
        &[
            ("Kingdom/Vol 1.cbz", b"one"),
            ("kingdom/Vol 2.cbz", b"two"),
            ("kingdom/Vol 3.cbz", b"three"),
        ],
    );
    t.steady();
    let fake = t.fake.clone();
    let once = Arc::new(AtomicBool::new(false));
    let o2 = once.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
            // Another client takes the destination name first.
            fake.reader_put(&format!("{FOLDER}/Kingdom/Vol 2.cbz"), b"racer");
        }
    })));
    t.policy();
    t.wait_merges(1);
    assert_eq!(
        t.bytes("Kingdom/Vol 2.cbz").unwrap(),
        b"racer",
        "never overwritten"
    );
    assert_eq!(t.names("kingdom"), ["Vol 2.cbz"]);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz", "Vol 3.cbz"]);
    let b = t.blocked();
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].this, ["kingdom/Vol 2.cbz"]);
}

#[test]
fn a_drive_duplicate_after_a_move_is_a_dup_file_and_nothing_is_trashed() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 1.cbz", b"same"),
            ("kingdom/Vol 2.cbz", b"two"),
        ],
    );
    t.steady();
    let fake = t.fake.clone();
    let once = Arc::new(AtomicBool::new(false));
    let o2 = once.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
            fake.reader_put(&format!("{FOLDER}/Kingdom/Vol 2.cbz"), b"racer");
        }
    })));
    t.policy();
    t.wait_merges(1);
    let dups: Vec<_> = t
        .s()
        .conflict_rows()
        .into_iter()
        .filter(|c| c.kind == "dup-file")
        .collect();
    assert_eq!(dups.len(), 1, "{:?}", t.s().conflict_rows());
    assert_eq!(dups[0].path, "Kingdom/Vol 2.cbz");
    // Nothing trashed: the identical Vol 1 and the folder stay.
    assert!(t.fake.trashed_log().is_empty());
    assert_eq!(t.names("kingdom"), ["Vol 1.cbz"]);
}

#[test]
fn every_member_of_a_multi_member_losing_entry_is_emptied_and_trashed() {
    let fake = FakeBackend::drive_like();
    fake.reader_mkdir(FOLDER);
    fake.reader_put(&format!("{FOLDER}/Kingdom/Vol 1.cbz"), b"one");
    let root = fake.node_at(FOLDER).unwrap().pid;
    let rt = rt();
    let tmp = TempDir::new().unwrap();
    let mut losers = Vec::new();
    for (i, body) in [(2, b"two"), (3, b"thr")] {
        let dir = rt
            .block_on(fake.mkdir(&root, "kingdom", &OpCtx::default()))
            .unwrap();
        let f = tmp.path().join(format!("v{i}"));
        std::fs::write(&f, body).unwrap();
        rt.block_on(fake.upload(
            UploadTarget::New {
                parent: &dir.pid,
                name: &format!("Vol {i}.cbz"),
            },
            UploadSource::File {
                path: &f,
                size: 3,
                sha256: Sha256::digest(body).into(),
            },
            &mut OpCtx::default(),
        ))
        .unwrap();
        losers.push(dir.pid);
    }
    // The case merge's own handling of a multi-member loser (the duplicate merge
    // would fold the two `kingdom` folders first).
    fn no_dedup(c: &mut RemoteStoreConfig) {
        c.dedup = false;
    }
    let t = T::with(fake, &[], no_dedup);
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz", "Vol 3.cbz"]);
    let trashed = t.fake.trashed_log();
    for l in &losers {
        assert!(trashed.contains(l), "{l} trashed: {trashed:?}");
    }
    assert!(t.at("kingdom").is_none());
}

#[test]
fn mega_compares_by_size_then_spooled_sha256_and_defers_under_transfer_quota() {
    let big = |b: u8| vec![b; (4 << 20) + 10];
    let mut odd = big(1);
    odd[100] = 9;
    let t = T::new(
        FakeBackend::mega_like(),
        &[
            ("Kingdom/Vol 1.cbz", &big(1)),
            ("Kingdom/Vol 2.cbz", &big(2)),
            ("Kingdom/Vol 3.cbz", &big(3)),
            ("kingdom/Vol 1.cbz", &big(1)),
            ("kingdom/Vol 2.cbz", &odd),
            ("kingdom/Vol 3.cbz", b"short"),
        ],
    );
    t.steady();
    // A transfer quota on the first spool read: the merge is deferred.
    t.fake.fail_next(
        FakeOp::Read,
        BErr::TransferQuota(Some(Duration::from_millis(400))),
    );
    t.fake.reset_calls();
    t.policy();
    wait_until("a read", || t.fake.calls(FakeOp::Read) >= 1);
    std::thread::sleep(QUIET * 2);
    assert!(t.s().recent_merges().is_empty(), "deferred");
    assert_eq!(t.fake.calls(FakeOp::Update), 0);
    assert!(
        matches!(t.s().health(), Health::Blocked(_)),
        "{:?}",
        t.s().health()
    );
    // A download after the quota's delay probes it; the merge runs then.
    std::thread::sleep(Duration::from_millis(500));
    let _ = fs::read(t.abs("Kingdom/Vol 1.cbz"));
    wait_until("online", || t.s().health() == Health::Online);
    t.fake.reset_calls();
    t.wait_merges(1);
    // Vol 1 identical (spooled sha256), Vol 2 same size but other bytes, Vol 3 another
    // size (never read).
    assert_eq!(t.names("kingdom"), ["Vol 2.cbz", "Vol 3.cbz"]);
    let short = t.at("kingdom/Vol 3.cbz").unwrap().pid;
    assert!(
        !t.fake.read_log().iter().any(|r| r.pid == short),
        "sizes differ: no read"
    );
    assert_eq!(t.blocked().len(), 2);
}

// ---- the recreate loop, the admin --------------------------------------------------

#[test]
fn a_loser_recreated_more_than_three_times_in_a_day_stops_being_merged() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/a.jpg", b"a")],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    for i in 2..=5 {
        // The reader keys folders by exact name: it makes `kingdom/` again.
        t.fake
            .reader_put(&format!("{FOLDER}/kingdom/r{i}.jpg"), b"r");
        t.sync_feed();
        if i <= 4 {
            t.wait_merges(i);
        }
    }
    wait_until("the guard", || !t.blocked().is_empty());
    let b = t.blocked();
    assert_eq!(b[0].detail, "Mokuro Reader keeps recreating this folder");
    assert_eq!(b[0].path, "kingdom");
    std::thread::sleep(QUIET * 2);
    assert_eq!(t.done_merges(), 4);
    assert_eq!(t.names("kingdom"), ["r5.jpg"]);
}

#[test]
fn a_pass_never_closes_a_resolve_whose_steps_are_still_being_journaled() {
    // The admin's resolve journals its group on the caller's thread while merge
    // passes keep running: here it pauses between the group row and its steps.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"winner"),
            ("kingdom/Vol 1.cbz", b"loser!"),
        ],
    );
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    let id = t.blocked()[0].id;
    let loser = t.at("kingdom/Vol 1.cbz").unwrap().pid;
    t.s().set_failpoint(Some(Arc::new(|at: &str| {
        if at == "MERGE_GROUP" {
            std::thread::sleep(QUIET);
        }
        false
    })));
    t.s().resolve_conflict(id, ResolveChoice::KeepThat).unwrap();
    t.s().set_failpoint(None);
    // Not closed with nothing done (its trash queued forever): the step runs.
    wait_until("trashed", || t.fake.trashed_log().contains(&loser));
    t.sync_feed();
    wait_until("the loser folder goes", || t.at("kingdom").is_none());
    wait_until("no step left queued", || t.s().outbox().is_empty());
    let admin = t
        .s()
        .recent_merges()
        .into_iter()
        .find(|m| m.origin == "admin")
        .unwrap();
    assert_eq!((admin.state.as_str(), admin.trashed), ("done", 1));
}

#[test]
fn keep_this_copy_and_keep_that_copy_resolve_a_block() {
    // Keep that copy (the winner's): the loser's goes, the folder then finishes.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"winner"),
            ("kingdom/Vol 1.cbz", b"loser!"),
        ],
    );
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    let id = t.blocked()[0].id;
    let loser = t.at("kingdom/Vol 1.cbz").unwrap().pid;
    t.s().resolve_conflict(id, ResolveChoice::KeepThat).unwrap();
    wait_until("trashed", || t.fake.trashed_log().contains(&loser));
    t.sync_feed();
    wait_until("the loser folder goes", || t.at("kingdom").is_none());
    assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), b"winner");
    assert!(t.blocked().is_empty());
    assert!(t.s().recent_merges().iter().any(|m| m.origin == "admin"));

    // Keep this copy (the loser's): the winner's goes, the loser's moves in.
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"winner"),
            ("kingdom/Vol 1.cbz", b"loser!"),
        ],
    );
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    let id = t.blocked()[0].id;
    t.s().resolve_conflict(id, ResolveChoice::KeepThis).unwrap();
    t.sync_feed();
    wait_until("the loser folder goes", || t.at("kingdom").is_none());
    assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), b"loser!");
    // Only a case-merge-blocked conflict has copies.
    assert!(
        t.s()
            .resolve_conflict(9999, ResolveChoice::KeepThis)
            .is_err()
    );
}

#[test]
fn a_claim_asked_for_during_an_open_merge_is_held_until_it_ends() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", b"one"),
            ("kingdom/Vol 2.cbz", b"two"),
            ("kingdom/Vol 3.cbz", b"three"),
        ],
    );
    t.steady();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (s2, store, paths) = (
        seen.clone(),
        Arc::downgrade(t.s()),
        [
            t.abs("kingdom/Vol 3.cbz"),
            t.abs("Kingdom/Vol 1.cbz"),
            t.abs("KINGDOM/x/y.cbz"),
            t.abs("Other/Vol 1.cbz"),
        ],
    );
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update
            && let Some(s) = store.upgrade()
        {
            s2.lock()
                .push(paths.iter().map(|p| s.merge_busy(p)).collect::<Vec<_>>());
        }
    })));
    assert!(!t.s().merge_busy(&t.abs("kingdom/Vol 3.cbz")));
    t.policy();
    t.wait_merges(1);
    // During the merge both spellings (any case) were busy, other series were not.
    for b in seen.lock().iter() {
        assert_eq!(*b, [true, true, true, false]);
    }
    assert!(!seen.lock().is_empty());
    assert!(!t.s().merge_busy(&t.abs("Kingdom/Vol 3.cbz")));
}

// ---- PathCase -----------------------------------------------------------------------

#[test]
fn path_case_resolves_a_folded_request_to_the_oldest_variant() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.case_merge = false;
    }
    // The oldest spelling sorts last: `min()` would pick the other one.
    let t = T::with(
        FakeBackend::drive_like(),
        &[("kingdom/Vol 1.cbz", b"old"), ("Kingdom/Vol 2.cbz", b"new")],
        tune,
    );
    t.steady();
    assert_eq!(
        t.s().case_winner(&t.root, "KINGDOM").as_deref(),
        Some("kingdom")
    );
    let pc = bunko_dav::LibraryPathCanonicalizer::new(&t.root);
    // Every spelling, the exact spelling of the newer variant included, reaches the
    // oldest: the one the merge keeps.
    for spelling in [
        "KINGDOM/Vol 3.cbz",
        "Kingdom/Vol 3.cbz",
        "kingdom/Vol 3.cbz",
    ] {
        assert_eq!(pc.canonicalize(spelling, None), "kingdom/Vol 3.cbz");
    }

    // A local library takes the byte-smallest spelling. It is created first, so a
    // filesystem that ignores case (APFS, NTFS, casefold), where the second mkdir is
    // the first folder, gives the same answer.
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("Kingdom")).unwrap();
    std::fs::create_dir_all(dir.path().join("kingdom")).unwrap();
    let local = Arc::new(bunko_store::LocalStore::new(dir.path()));
    let _m = bunko_store::mount(local as Arc<dyn LibraryStore>);
    let pc = bunko_dav::LibraryPathCanonicalizer::new(dir.path());
    for spelling in ["KINGDOM/x", "Kingdom/x", "kingdom/x"] {
        assert_eq!(pc.canonicalize(spelling, None), "Kingdom/x");
    }
}

#[test]
fn a_write_bunko_queued_for_the_loser_lands_in_the_winner() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
    );
    t.steady();
    let src = t.tmp.path().join("local-ocr");
    std::fs::write(&src, br#"{"pages":[]}"#).unwrap();
    let dest = t.abs("kingdom/Vol 2.mokuro");
    let once = Arc::new(AtomicBool::new(false));
    let o2 = once.clone();
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
            // An OCR result for the loser's volume, queued while the merge runs.
            let w = bunko_store::WriteIntent::new(
                bunko_store::Mode::CreateNew,
                bunko_store::Origin::Ocr { claim: "c".into() },
                bunko_store::Durability::Deferred,
            );
            fs::publish(&src, &dest, &w).unwrap();
        }
    })));
    t.policy();
    t.wait_merges(1);
    t.fake.set_call_hook(None);
    t.sync_feed();
    wait_until("everything in the winner", || {
        t.at("kingdom").is_none() && t.at("Kingdom/Vol 2.mokuro").is_some()
    });
    assert_eq!(t.bytes("Kingdom/Vol 2.mokuro").unwrap(), br#"{"pages":[]}"#);
    assert!(
        t.s().conflicts().iter().all(|c| c.0 != "lost-write"),
        "{:?}",
        t.s().conflicts()
    );
}

// ---- the copy that is meant to stay ---------------------------------------------------

/// [`profiles`] and the two others a merge treats differently: WebDAV with conditional
/// requests, and MEGA's replace, which leaves the old node to Bunko.
fn all_profiles() -> Vec<Profile> {
    let mut v = profiles();
    v.push(("webdav_cas", FakeBackend::webdav_cas));
    v.push(("mega_keeps_old", || {
        FakeBackend::mega_like().replace_keeps_old()
    }));
    v
}

const ARCHIVE: &[u8] = b"same archive";
const COVER: &[u8] = b"cover";

type ToldProfile = (&'static str, fn() -> FakeBackend, bool);

/// Each profile twice: the feed brings a change before the merge goes on (`true`), or not
/// yet. (Where changes are pushed, the index may know them either way.)
fn told_or_not(v: Vec<Profile>) -> Vec<ToldProfile> {
    v.into_iter()
        .flat_map(|(name, make)| [(name, make, false), (name, make, true)])
        .collect()
}

/// One series in two spellings, alike in everything.
fn twice(make: fn() -> FakeBackend) -> T {
    let t = T::new(
        make(),
        &[
            ("Kingdom/Vol 1.cbz", ARCHIVE),
            ("Kingdom/Vol 1.mokuro", &mokuro("same")),
            ("Kingdom/Vol 1.webp", COVER),
            ("kingdom/Vol 1.cbz", ARCHIVE),
            ("kingdom/Vol 1.mokuro", &mokuro("same")),
            ("kingdom/Vol 1.webp", COVER),
        ],
    );
    t.steady();
    t
}

impl T {
    /// The merge meets an outage at its trash number `nth` (from 0), and the store is
    /// held from then on ([`T::wait_held`], [`T::go_on`]).
    fn hold_at_trash(&self, nth: usize) {
        self.hold_at(FakeOp::Trash, nth);
    }

    fn hold_at(&self, step: FakeOp, nth: usize) {
        let (fake, open, n) = (
            Arc::downgrade(&self.fake),
            self.open.clone(),
            AtomicUsize::new(0),
        );
        self.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == step
                && n.fetch_add(1, Ordering::SeqCst) == nth
                && let Some(f) = fake.upgrade()
            {
                open.store(false, Ordering::Release);
                f.fail_next(step, BErr::Transient("the provider is out".into()));
            }
        })));
    }

    fn wait_held(&self) {
        wait_until("the merge to pause at a step", || {
            !self.open.load(Ordering::Acquire)
                && self.s().outbox().iter().any(|o| o.last_error.is_some())
        });
    }

    /// Install the policy; a first plan for `kingdom` was made (and run, if it could be).
    fn first_plan(&self) {
        let lists = self.fake.calls(FakeOp::ListDir);
        self.policy();
        wait_until("a plan", || {
            self.fake.calls(FakeOp::ListDir) >= lists + 2
                && !self.s().merge_busy(&self.abs("kingdom"))
        });
    }

    fn merges_into(&self, winner: &str) -> usize {
        let m = self.s().recent_merges();
        m.iter().filter(|m| m.winner == winner).count()
    }

    fn go_on(&self) {
        self.fake.set_call_hook(None);
        self.open.store(true, Ordering::Release);
        self.s().merge_now();
    }

    fn wait_closed(&self) {
        wait_until("every merge group to close", || {
            let m = self.s().recent_merges();
            !m.is_empty() && m.iter().all(|m| m.state == "done")
        });
    }

    /// Have the merge plan what it left alone `n` more times.
    fn plan_again(&self, n: usize) {
        for _ in 0..n {
            let lists = self.fake.calls(FakeOp::ListDir);
            wait_until("another plan", || {
                self.s().expire_merge_memos();
                self.fake.calls(FakeOp::ListDir) > lists
            });
        }
    }

    /// Calls of `op` as the first merge group begins to run (set before the policy).
    fn calls_at_the_first_step(&self, op: FakeOp) -> Arc<Mutex<Option<usize>>> {
        let at = Arc::new(Mutex::new(None));
        let (a, fake) = (at.clone(), Arc::downgrade(&self.fake));
        self.s().set_failpoint(Some(Arc::new(move |p: &str| {
            if p == "MERGE_GROUP"
                && let Some(f) = fake.upgrade()
            {
                a.lock().get_or_insert_with(|| f.calls(op));
            }
            false
        })));
        at
    }

    /// Whether `bytes` are still at one of `rels` (asked twice: a merge may move them
    /// from one to the other between two looks).
    fn kept(&self, rels: &[&str], bytes: &[u8]) -> bool {
        (0..2).any(|_| rels.iter().any(|r| self.bytes(r).as_deref() == Some(bytes)))
    }

    fn reader_delete(&self, rel: &str) {
        self.fake.reader_delete(&format!("{FOLDER}/{rel}"));
    }

    fn reader_put(&self, rel: &str, bytes: &[u8]) {
        self.fake.reader_put(&format!("{FOLDER}/{rel}"), bytes);
    }

    fn reader_rename(&self, from: &str, to: &str) {
        self.fake
            .reader_rename(&format!("{FOLDER}/{from}"), &format!("{FOLDER}/{to}"));
    }

    /// A merge group that "Keep that copy" on the only conflict made, paused at its trash.
    fn keep_that_copy_and_pause(&self) {
        self.policy();
        wait_until("the block", || !self.blocked().is_empty());
        self.hold_at_trash(0);
        self.s()
            .resolve_conflict(self.blocked()[0].id, ResolveChoice::KeepThat)
            .unwrap();
        self.wait_held();
    }

    fn db(&self) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self.tmp.path().join("cloud/s/state.sqlite")).unwrap();
        c.busy_timeout(WAIT).unwrap();
        c
    }

    /// The volume's archive, sidecar and cover are still there, in either spelling.
    fn assert_volume_kept(&self, name: &str) {
        for (file, bytes) in [
            ("Vol 1.cbz", ARCHIVE.to_vec()),
            ("Vol 1.mokuro", mokuro("same")),
            ("Vol 1.webp", COVER.to_vec()),
        ] {
            assert!(
                self.kept(
                    &[&format!("Kingdom/{file}"), &format!("kingdom/{file}")],
                    &bytes
                ),
                "{name}: the last copy of {file} was trashed: {:?}",
                self.fake.trashed_log()
            );
        }
    }

    /// Everything ended in the winning spelling.
    fn wait_merged(&self, name: &str) {
        wait_until(&format!("{name}: one folder with the whole volume"), || {
            self.at("kingdom").is_none()
                && self.names("Kingdom") == ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"]
        });
        self.assert_volume_kept(name);
    }
}

/// While the merge pauses, the winner's files are deleted: the loser's are the last ones.
/// They stay, and the next plan moves them in.
fn the_staying_files_are_deleted(restart: bool) {
    for (name, make) in all_profiles() {
        let mut t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        for f in ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"] {
            t.reader_delete(&format!("Kingdom/{f}"));
        }
        t.sync_feed();
        if restart {
            t.stop();
            t.start();
            t.steady();
            t.policy();
        }
        t.go_on();
        t.wait_closed();
        t.assert_volume_kept(name);
        t.wait_merged(name);
    }
}

#[test]
fn a_loser_stays_when_its_counterparts_went_away_during_a_pause() {
    the_staying_files_are_deleted(false);
}

#[test]
fn a_loser_stays_when_its_counterparts_went_away_before_a_restart() {
    the_staying_files_are_deleted(true);
}

/// The same when the staying archive was moved out of the series, or its whole folder
/// deleted or renamed: with an id that outlives the move, or a path that is free again.
#[test]
fn a_loser_stays_when_its_counterpart_left_the_folder() {
    for (name, make, told) in told_or_not(all_profiles()) {
        let t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        t.reader_rename("Kingdom/Vol 1.cbz", "Elsewhere/Vol 1.cbz");
        if told {
            t.sync_feed();
        }
        t.go_on();
        t.wait_closed();
        let case = format!("{name}, told {told}");
        t.assert_volume_kept(&case);
        t.wait_merged(&case);
    }
    for ((name, make), renamed) in all_profiles()
        .into_iter()
        .flat_map(|p| [(p, false), (p, true)])
    {
        let t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        if renamed {
            t.fake.reader_rename(
                &format!("{FOLDER}/Kingdom"),
                &format!("{FOLDER}/Kingdom (old)"),
            );
        } else {
            t.reader_delete("Kingdom");
        }
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        t.assert_volume_kept(name);
        assert_eq!(
            t.names("kingdom"),
            ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"],
            "{name}"
        );
        assert!(t.fake.trashed_log().is_empty(), "{name}");
    }
}

/// The staying archive became another file: nothing is trashed, the volume is planned
/// again from what is there (two different archives: a block), and only once.
#[test]
fn a_loser_stays_when_its_counterpart_became_another_file() {
    for (name, make) in all_profiles() {
        let t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        t.reader_put("Kingdom/Vol 1.cbz", b"another file");
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        t.assert_volume_kept(name);
        wait_until(&format!("{name}: the block"), || !t.blocked().is_empty());
        t.plan_again(3);
        assert_eq!(t.done_merges(), 1, "{name}: no merge after merge");
        assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), b"another file");
        assert!(t.fake.trashed_log().is_empty(), "{name}");
    }
}

/// The archive's step went through before the pause; the cover's counterpart goes away
/// during it: the cover's own look keeps the cover.
#[test]
fn a_cover_stays_when_its_counterpart_went_away() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", ARCHIVE),
                ("Kingdom/Vol 1.webp", b"one cover"),
                ("kingdom/Vol 1.cbz", ARCHIVE),
                ("kingdom/Vol 1.webp", b"another cover"),
            ],
        );
        t.steady();
        t.hold_at_trash(1);
        t.policy();
        t.wait_held();
        assert_eq!(t.names("kingdom"), ["Vol 1.webp"], "{name}");
        t.reader_delete("Kingdom/Vol 1.webp");
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        assert!(
            t.kept(
                &["Kingdom/Vol 1.webp", "kingdom/Vol 1.webp"],
                b"another cover"
            ),
            "{name}: the last cover was trashed"
        );
        wait_until(&format!("{name}: one folder"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.webp"], "{name}");
    }
}

/// Same-folder variants (`Vol 1.cbz`, `vol 1.cbz`): the same look.
#[test]
fn a_same_folder_variant_stays_when_its_counterpart_went_away() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[("S/Vol 1.cbz", ARCHIVE), ("S/vol 1.cbz", ARCHIVE)],
        );
        t.steady();
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        t.reader_delete("S/Vol 1.cbz");
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        assert!(
            t.kept(&["S/Vol 1.cbz", "S/vol 1.cbz"], ARCHIVE),
            "{name}: the last copy was trashed"
        );
        assert_eq!(t.names("S").len(), 1, "{name}");
    }
}

/// A look that fails for good is no answer: nothing is trashed, and the plan is not
/// journaled in every pass. It runs when it is made again: the next look may have an
/// answer. A look that fails for now pauses the merge.
#[test]
fn a_look_without_an_answer_keeps_the_loser() {
    for (name, make) in all_profiles() {
        for (err, trashed) in [
            (BErr::Fatal("no answer".into()), false),
            (BErr::Transient("not now".into()), true),
        ] {
            let t = twice(make);
            let (fake, e) = (Arc::downgrade(&t.fake), err.clone());
            let begun = t.calls_at_the_first_step(FakeOp::Stat);
            t.fake.set_call_hook(Some(Arc::new(move |op| {
                // A step looks at the file it would trash, then at the one that stays.
                if op == FakeOp::Stat
                    && let Some(f) = fake.upgrade()
                    && begun.lock().is_some_and(|n| f.calls(FakeOp::Stat) == n + 1)
                {
                    f.fail_next(FakeOp::Stat, e.clone());
                }
            })));
            t.policy();
            t.wait_closed();
            if trashed {
                t.wait_merged(name);
                assert_eq!(t.done_merges(), 1, "{name}: the same merge went on");
                continue;
            }
            assert!(t.fake.trashed_log().is_empty(), "{name}: {err}");
            // Passes that merge another series leave this one alone.
            t.reader_put("Other/Vol 1.cbz", b"other one");
            t.reader_put("other/Vol 2.cbz", b"other two");
            t.sync_feed();
            wait_until("the other series", || t.at("other").is_none());
            assert_eq!(t.merges_into("Kingdom"), 1, "{name}: one record");
            t.assert_volume_kept(name);
            wait_until(&format!("{name}: merged after all"), || {
                t.s().expire_merge_memos();
                t.at("kingdom").is_none()
            });
            t.wait_merged(name);
            assert_eq!(t.merges_into("Kingdom"), 2, "{name}");
        }
    }
}

/// What a trash costs: a look at the file, a look at the one that stays, the trash.
#[test]
fn a_trash_looks_once_at_each_copy() {
    for (name, make) in all_profiles() {
        let t = twice(make);
        let begun = t.calls_at_the_first_step(FakeOp::Stat);
        t.policy();
        t.wait_merges(1);
        let stats = t.fake.calls(FakeOp::Stat) - begun.lock().unwrap();
        t.wait_merged(name);
        // Three files, and the emptied folder (which has no counterpart to look at). Where a
        // file's id does not tell its folder: both folders and the library's, once.
        let above = if t.fake.caps().path_ids { 0 } else { 3 };
        assert_eq!(stats, 3 * 2 + 1 + above, "{name}");
        assert_eq!(t.fake.trashed_log().len(), 4, "{name}");
        assert_eq!(t.done_merges(), 1, "{name}");
    }
}

/// What a move costs: a look at the file, and one at the folder it moves into.
#[test]
fn a_move_looks_once_at_its_folder() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
        );
        t.steady();
        let begun = t.calls_at_the_first_step(FakeOp::Stat);
        t.policy();
        t.wait_merges(1);
        let stats = t.fake.calls(FakeOp::Stat) - begun.lock().unwrap();
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz"], "{name}");
        // And one for the emptied folder; where a file's id does not tell its folder, one
        // for the folder it comes from and one for the library's.
        let above = if t.fake.caps().path_ids { 0 } else { 2 };
        assert_eq!(stats, 2 + 1 + above, "{name}");
    }
}

/// The provider lists a staying copy the feed has not brought yet: nothing is journaled,
/// and the merge runs once the feed brought it, without waiting for anything else.
#[test]
fn a_merge_waits_for_a_staying_copy_the_index_does_not_know_yet() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 2.cbz", b"two"),
                ("kingdom/Vol 1.cbz", ARCHIVE),
            ],
        );
        t.steady();
        t.sync_feed();
        t.reader_put("Kingdom/Vol 1.cbz", ARCHIVE);
        t.first_plan();
        if !t.fake.caps().push {
            assert_eq!(t.s().recent_merges().len(), 0, "{name}: nothing to journal");
            assert!(t.at("kingdom/Vol 1.cbz").is_some(), "{name}");
        }
        t.sync_feed();
        wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz"], "{name}");
        assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), ARCHIVE, "{name}");
    }
}

/// The winning folder went to the bin during a pause, and the feed has not brought it yet.
/// Drive lists such a folder as empty: the loser's files must not be moved into it.
#[test]
fn nothing_moves_into_a_folder_that_went_away_unseen() {
    for (name, make) in all_profiles() {
        let t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        let moves = t.fake.calls(FakeOp::Update);
        t.reader_delete("Kingdom");
        t.go_on();
        t.wait_closed();
        if name == "drive_like" {
            wait_until("the second plan to end", || {
                let m = t.s().recent_merges();
                m.len() > 1 && m.iter().all(|m| m.state == "done")
            });
        }
        t.assert_volume_kept(name);
        t.sync_feed();
        t.wait_closed();
        t.assert_volume_kept(name);
        assert_eq!(
            t.names("kingdom"),
            ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"],
            "{name}"
        );
        assert_eq!(t.fake.calls(FakeOp::Update), moves, "{name}: no move");
        assert!(t.fake.trashed_log().is_empty(), "{name}");
    }
}

/// The same with the moves already in the journal: none is sent, and the group ends
/// instead of holding up every merge behind it.
#[test]
fn a_planned_move_is_dropped_when_its_folder_went_away() {
    for ((name, make), seen) in all_profiles()
        .into_iter()
        .flat_map(|p| [(p, false), (p, true)])
    {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("kingdom/Vol 2.cbz", b"two"),
                ("kingdom/Vol 3.cbz", b"three"),
            ],
        );
        t.steady();
        t.hold_at(FakeOp::Update, 0);
        t.policy();
        t.wait_held();
        let moves = t.fake.calls(FakeOp::Update);
        t.reader_delete("Kingdom");
        if seen {
            t.sync_feed();
        }
        t.go_on();
        t.wait_closed();
        t.sync_feed();
        t.wait_closed();
        assert_eq!(
            t.names("kingdom"),
            ["Vol 2.cbz", "Vol 3.cbz"],
            "{name}, seen: {seen}"
        );
        assert_eq!(t.fake.calls(FakeOp::Update), moves, "{name}, seen: {seen}");
    }
}

/// "Keep that copy" on two different archives, and the other one is renamed or moved while
/// the merge pauses, or its folder is: it stays where it was put.
#[test]
fn an_unwanted_copy_that_was_put_elsewhere_stays() {
    for (name, make, told) in told_or_not(all_profiles()) {
        for (from, to, now) in [
            (
                "kingdom/Vol 1.cbz",
                "Kingdom/Vol 1 (first edition).cbz",
                "Kingdom/Vol 1 (first edition).cbz",
            ),
            (
                "kingdom/Vol 1.cbz",
                "kingdom/Vol 1 (first edition).cbz",
                "Kingdom/Vol 1 (first edition).cbz",
            ),
            ("kingdom", "First edition", "First edition/Vol 1.cbz"),
            ("kingdom", "Old/kingdom", "Old/kingdom/Vol 1.cbz"),
        ] {
            let case = format!("{name}, told {told}, {to}");
            let t = T::new(
                make(),
                &[
                    ("Kingdom/Vol 1.cbz", b"winner"),
                    ("kingdom/Vol 1.cbz", b"loser!"),
                ],
            );
            t.steady();
            t.keep_that_copy_and_pause();
            t.reader_rename(from, to);
            if told {
                t.sync_feed();
            }
            t.go_on();
            t.wait_closed();
            t.sync_feed();
            t.wait_closed();
            wait_until(&format!("{case}: the copy at {now}"), || {
                t.bytes(now).as_deref() == Some(b"loser!")
            });
            assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), b"winner", "{case}");
        }
    }
}

/// A file that was to move in is put into another folder while the merge pauses: it stays
/// there, and the other files move in.
#[test]
fn a_file_that_was_put_elsewhere_is_not_moved_in() {
    for (name, make, told) in told_or_not(all_profiles()) {
        let case = format!("{name}, told {told}");
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("kingdom/Vol 2.cbz", b"two"),
                ("kingdom/Vol 3.cbz", b"three"),
            ],
        );
        t.steady();
        t.hold_at(FakeOp::Update, 0);
        t.policy();
        t.wait_held();
        t.reader_rename("kingdom/Vol 2.cbz", "Omnibus/Vol 2.cbz");
        if told {
            t.sync_feed();
        }
        t.go_on();
        t.wait_closed();
        t.sync_feed();
        wait_until(&format!("{case}: merged"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 3.cbz"], "{case}");
        assert_eq!(t.names("Omnibus"), ["Vol 2.cbz"], "{case}");
    }
}

/// The winning main sidecar is put elsewhere before the picked one replaces it: it stays as
/// it is, and the picked one stays too.
#[test]
fn a_main_that_was_put_elsewhere_is_not_replaced() {
    for (name, make, told) in told_or_not(all_profiles()) {
        let case = format!("{name}, told {told}");
        let t = two_mains(make);
        t.hold_at(FakeOp::Upload, 0);
        t.policy();
        t.wait_held();
        t.reader_rename(MAINS[0], "Omnibus/Vol 1.mokuro");
        if told {
            t.sync_feed();
        }
        t.go_on();
        t.wait_closed();
        t.sync_feed();
        t.wait_closed();
        assert_eq!(
            t.bytes("Omnibus/Vol 1.mokuro").as_deref(),
            Some(mokuro("older!").as_slice()),
            "{case}"
        );
        assert!(t.kept(&MAINS, &mokuro("picked")), "{case}");
    }
}

/// The winning folder is taken out of the library while the merge pauses, and the feed has
/// not brought it yet: what is left in the library stays there.
#[test]
fn a_loser_stays_when_the_winning_folder_left_the_library_unseen() {
    for (name, make) in all_profiles() {
        let out = |t: &T| {
            t.fake
                .reader_rename(&format!("{FOLDER}/Kingdom"), "Backup/Kingdom");
        };
        // Copies: none is trashed for one outside the library.
        let t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        out(&t);
        t.go_on();
        t.wait_closed();
        t.sync_feed();
        t.wait_closed();
        assert_eq!(
            t.names("kingdom"),
            ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"],
            "{name}"
        );
        // Files with no copy, one folder further down: none is moved out.
        let t = T::new(
            make(),
            &[
                ("Kingdom/Extras/a.cbz", b"a"),
                ("kingdom/Extras/b.cbz", b"b"),
                ("kingdom/Extras/c.cbz", b"c"),
            ],
        );
        t.steady();
        t.hold_at(FakeOp::Update, 0);
        t.policy();
        t.wait_held();
        out(&t);
        t.go_on();
        t.wait_closed();
        t.sync_feed();
        t.wait_closed();
        assert_eq!(t.names("kingdom/Extras"), ["b.cbz", "c.cbz"], "{name}");
    }
}

/// The index still shows both spellings of a file and the provider lists only the losing
/// one: there is nothing to merge, and nothing is recorded.
#[test]
fn a_lone_same_folder_variant_is_not_merged_with_itself() {
    for (name, make) in all_profiles() {
        if make().caps().push {
            continue;
        }
        let t = T::new(
            make(),
            &[("S/Vol 1.cbz", ARCHIVE), ("S/vol 1.cbz", ARCHIVE)],
        );
        t.steady();
        t.reader_delete("S/Vol 1.cbz");
        let lists = t.fake.calls(FakeOp::ListDir);
        t.policy();
        wait_until("a plan", || t.fake.calls(FakeOp::ListDir) > lists);
        t.plan_again(2);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(t.s().recent_merges().len(), 0, "{name}");
        // The feed brings the change, and a new file of the other spelling is merged.
        t.sync_feed();
        t.reader_put("S/Vol 1.cbz", ARCHIVE);
        t.sync_feed();
        wait_until(&format!("{name}: merged"), || t.names("S").len() == 1);
        assert!(t.kept(&["S/Vol 1.cbz", "S/vol 1.cbz"], ARCHIVE), "{name}");
    }
}

/// A file moves into a new subfolder the feed has not brought yet: that is not journaled,
/// and it moves once the feed brought the folder. The rest of the series does not wait.
#[test]
fn a_move_waits_for_a_folder_the_index_does_not_know_yet() {
    for (name, make) in all_profiles() {
        if make().caps().push {
            continue;
        }
        for rest in [false, true] {
            let mut files: Vec<(&str, &[u8])> = vec![
                ("Kingdom/Vol 1.cbz", b"one"),
                ("kingdom/Extras/b.jpg", b"b"),
            ];
            if rest {
                files.push(("kingdom/Vol 2.cbz", b"two"));
            }
            let t = T::new(make(), &files);
            t.steady();
            t.sync_feed();
            t.reader_put("Kingdom/Extras/a.jpg", b"a");
            t.first_plan();
            t.plan_again(2);
            assert_eq!(t.s().recent_merges().len(), usize::from(rest), "{name}");
            assert_eq!(t.names("kingdom"), ["Extras"], "{name}");
            t.sync_feed();
            wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
            assert_eq!(t.names("Kingdom/Extras"), ["a.jpg", "b.jpg"], "{name}");
        }
    }
}

/// The staying copy is an old Drive file with two parents, which the index shows in the
/// other one: its volume waits, and the rest of the series merges.
#[test]
fn a_file_the_index_shows_elsewhere_does_not_hold_up_the_series() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Other/Vol 1.cbz", ARCHIVE),
            ("Kingdom/Vol 3.cbz", b"three"),
            ("kingdom/Vol 1.cbz", ARCHIVE),
            ("kingdom/Vol 2.cbz", b"two"),
        ],
    );
    t.steady();
    let (file, winner) = (t.at("Other/Vol 1.cbz").unwrap(), t.at("Kingdom").unwrap());
    t.fake.also_in(&file.pid, &winner.pid);
    t.policy();
    t.wait_merges(1);
    assert_eq!(
        t.names("Kingdom"),
        ["Vol 1.cbz", "Vol 2.cbz", "Vol 3.cbz"],
        "the file in both, and the one that moved in"
    );
    t.plan_again(2);
    assert_eq!(t.names("kingdom"), ["Vol 1.cbz"]);
    assert_eq!(t.names("Other"), ["Vol 1.cbz"]);
    assert_eq!(t.done_merges(), 1);
    assert!(t.fake.trashed_log().is_empty());
}

/// One Drive file with two parents, one in each spelling: it is no copy of itself. It
/// stays, a block says so, and the rest of the series merges.
#[test]
fn one_file_in_both_folders_stays() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[
            ("Kingdom/Vol 1.cbz", ARCHIVE),
            ("kingdom/Vol 2.cbz", b"two"),
        ],
    );
    t.steady();
    let (file, loser) = (t.at("Kingdom/Vol 1.cbz").unwrap(), t.at("kingdom").unwrap());
    t.fake.also_in(&file.pid, &loser.pid);
    t.policy();
    t.wait_merges(1);
    assert!(
        t.kept(&["Kingdom/Vol 1.cbz"], ARCHIVE),
        "the only file was trashed"
    );
    assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz"]);
    assert_eq!(t.blocked().len(), 1, "{:?}", t.s().conflicts());
    t.plan_again(2);
    assert_eq!(t.done_merges(), 1);
    assert!(t.fake.trashed_log().is_empty());
}

/// Apache marks a file's tag weak in its first second: `W/"x"`, later `"x"`. That is one
/// version, and the merge goes on.
#[test]
fn a_tag_that_lost_its_weak_mark_is_the_same_version() {
    for (name, make) in all_profiles() {
        if !name.starts_with("webdav") {
            continue;
        }
        let mut t = twice(make);
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        t.stop();
        t.db()
            .execute(
                "UPDATE outbox SET resume = \
                 json_set(resume, '$.stay.cver', 'W/' || json_extract(resume, '$.stay.cver')) \
                 WHERE json_extract(resume, '$.stay.cver') IS NOT NULL",
                [],
            )
            .unwrap();
        t.start();
        t.steady();
        t.policy();
        t.go_on();
        t.wait_merged(name);
        t.wait_closed();
        assert_eq!(t.done_merges(), 1, "{name}: the same merge went on");
    }
}

/// A plan journaled by an earlier version names no staying copy: its files are kept, and
/// the plan made anew merges them.
#[test]
fn a_plan_without_the_staying_copy_is_made_again() {
    for (name, make) in all_profiles() {
        for gone in [false, true] {
            let mut t = twice(make);
            let n = AtomicUsize::new(0);
            t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                p == "MERGE_TRASH" && n.fetch_add(1, Ordering::SeqCst) == 0
            })));
            t.policy();
            wait_until("the crash", || t.s().crashed());
            t.stop();
            t.db()
                .execute(
                    "UPDATE outbox SET resume = json_remove(resume, '$.stay') \
                     WHERE group_id IS NOT NULL",
                    [],
                )
                .unwrap();
            if gone {
                t.reader_delete("Kingdom/Vol 1.cbz");
            }
            t.start();
            t.steady();
            t.policy();
            t.wait_closed();
            t.assert_volume_kept(name);
            t.wait_merged(name);
        }
    }
}

fn two_mains(make: fn() -> FakeBackend) -> T {
    let t = T::new(
        make(),
        &[
            ("Kingdom/Vol 1.cbz", ARCHIVE),
            ("Kingdom/Vol 1.mokuro", &mokuro("older!")),
            ("kingdom/Vol 1.cbz", ARCHIVE),
            ("kingdom/Vol 1.mokuro", &mokuro("picked")),
        ],
    );
    t.steady();
    *t.policy.choice.lock() = MergeChoice::B;
    t
}

const MAINS: [&str; 2] = ["Kingdom/Vol 1.mokuro", "kingdom/Vol 1.mokuro"];

/// The loser's main replaced the winner's, and a reader then wrote another one there:
/// the picked one is kept.
#[test]
fn a_picked_main_stays_when_its_replacement_was_overwritten() {
    for (name, make) in all_profiles() {
        let t = two_mains(make);
        // MEGA's replaced node is trashed first.
        t.hold_at_trash(usize::from(name.starts_with("mega")));
        t.policy();
        t.wait_held();
        assert!(t.kept(&MAINS[..1], &mokuro("picked")), "{name}: replaced");
        t.reader_put(MAINS[0], &mokuro("a reader's"));
        t.sync_feed();
        // The volume's two mains now differ, and nobody may pick.
        *t.policy.choice.lock() = MergeChoice::Block;
        t.go_on();
        t.wait_closed();
        assert!(
            t.kept(&MAINS, &mokuro("picked")),
            "{name}: the picked main was trashed"
        );
        assert!(t.kept(&MAINS, &mokuro("a reader's")), "{name}");
    }
}

/// The provider says the replacement was stored, and the winner's main is still the old
/// version: the picked one stays, and a block says so.
#[test]
fn a_replacement_that_was_not_stored_blocks_the_volume() {
    for (name, make) in all_profiles() {
        let t = two_mains(make);
        t.fake.lose_replaces(1);
        t.policy();
        t.wait_closed();
        assert!(
            t.kept(&MAINS, &mokuro("picked")),
            "{name}: the picked main was trashed"
        );
        assert!(!t.blocked().is_empty(), "{name}: {:?}", t.s().conflicts());
    }
}

/// A blocked volume's steps leave the journal together. The process ends while they are
/// dropped: a trash never stays behind without the replace that had to come before it.
#[test]
fn a_stop_while_a_blocked_volume_is_dropped_leaves_all_its_steps() {
    for (name, make) in all_profiles() {
        let mut t = two_mains(make);
        let db = t.tmp.path().join("cloud/s/state.sqlite");
        let (fake, open, n) = (Arc::downgrade(&t.fake), t.open.clone(), AtomicUsize::new(0));
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Upload
                && n.fetch_add(1, Ordering::SeqCst) == 0
                && let Some(f) = fake.upgrade()
            {
                // The replace is refused, and the journal takes no delete after its own.
                let c = rusqlite::Connection::open(&db).unwrap();
                c.busy_timeout(WAIT).unwrap();
                c.execute_batch(
                    "CREATE TRIGGER ended BEFORE DELETE ON outbox WHEN OLD.kind = 'trash' \
                     BEGIN SELECT RAISE(ABORT, 'the process has ended'); END;",
                )
                .unwrap();
                open.store(false, Ordering::Release);
                f.fail_next(FakeOp::Upload, BErr::PreconditionFailed);
            }
        })));
        t.policy();
        wait_until("the block", || {
            !t.open.load(Ordering::Acquire) && t.s().outbox().iter().all(|o| o.kind != "put")
        });
        t.stop();
        let steps: Vec<String> = {
            let c = t.db();
            c.execute_batch("DROP TRIGGER ended").unwrap();
            let mut s = c.prepare("SELECT kind FROM outbox ORDER BY seq").unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(steps, ["put", "trash", "trash", "trash"], "{name}");
        t.fake.set_call_hook(None);
        t.open.store(true, Ordering::Release);
        t.start();
        t.steady();
        t.policy();
        t.wait_closed();
        assert!(t.kept(&MAINS, &mokuro("picked")), "{name}");
        wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"], "{name}");
        assert!(t.kept(&MAINS, &mokuro("picked")), "{name}");
    }
}

/// The loser's `series.json` is folded in, and then trashed for the winner's folder: that
/// one was deleted in between, so the loser's stays.
#[test]
fn a_losing_series_json_stays_when_the_winners_folder_went_away() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"one"),
                ("Kingdom/series.json", b"{\"a\":1}"),
                ("kingdom/Vol 1.cbz", b"one"),
                ("kingdom/series.json", b"{\"b\":2}"),
            ],
        );
        t.steady();
        t.hold_at_trash(0);
        t.policy();
        t.wait_held();
        t.reader_delete("Kingdom");
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        assert_eq!(t.names("kingdom"), ["Vol 1.cbz", "series.json"], "{name}");
        assert!(t.fake.trashed_log().is_empty(), "{name}");
    }
}

/// "Keep that copy": the copy the owner chose is gone when the other's turn comes.
#[test]
fn a_copy_is_not_removed_for_a_chosen_one_that_went_away() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", b"winner"),
                ("kingdom/Vol 1.cbz", b"loser!"),
            ],
        );
        t.steady();
        t.policy();
        wait_until("the block", || !t.blocked().is_empty());
        t.hold_at_trash(0);
        t.s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThat)
            .unwrap();
        t.wait_held();
        t.reader_delete("Kingdom/Vol 1.cbz");
        t.sync_feed();
        t.go_on();
        t.wait_closed();
        assert!(
            t.kept(&["Kingdom/Vol 1.cbz", "kingdom/Vol 1.cbz"], b"loser!"),
            "{name}: the last archive was trashed"
        );
        wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
        assert_eq!(t.bytes("Kingdom/Vol 1.cbz").unwrap(), b"loser!", "{name}");
    }
}

/// "Keep this copy" on a sidecar whose folder has no archive: the other folder's archive
/// is the only one, and stays.
#[test]
fn keeping_a_sidecar_does_not_remove_the_only_archive() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/Vol 1.cbz", ARCHIVE),
                ("Kingdom/Vol 1.mokuro", &mokuro("winner")),
                ("kingdom/Vol 1.mokuro", &mokuro("loser")),
            ],
        );
        t.steady();
        t.policy();
        wait_until("the block", || !t.blocked().is_empty());
        t.s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThis)
            .unwrap();
        t.wait_closed();
        t.sync_feed();
        wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 1.mokuro"], "{name}");
        assert_eq!(t.bytes(MAINS[0]).unwrap(), mokuro("loser"), "{name}");
    }
}

/// A file against a folder, "Keep that copy" (the folder): the file goes only while the
/// folder holds something.
#[test]
fn a_file_is_not_removed_for_a_folder_that_was_emptied() {
    for (name, make) in all_profiles() {
        for emptied in [false, true] {
            let t = T::new(
                make(),
                &[
                    ("Kingdom/Extras/a.jpg", b"a"),
                    ("kingdom/extras", b"a file"),
                ],
            );
            t.steady();
            t.policy();
            wait_until("the block", || !t.blocked().is_empty());
            t.hold_at_trash(0);
            t.s()
                .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThat)
                .unwrap();
            t.wait_held();
            if emptied {
                t.reader_delete("Kingdom/Extras/a.jpg");
                t.sync_feed();
            }
            t.go_on();
            t.wait_closed();
            assert_eq!(t.at("kingdom/extras").is_some(), emptied, "{name}");
        }
    }
}

/// A row 0.8.0-beta.3 recorded with the folder in the file's spelling: the next plan puts
/// the spelling right, and "Keep that copy" works. A row that names something else stays.
#[test]
fn a_folder_recorded_in_the_files_spelling_is_put_right() {
    for (recorded, now) in [
        ("Kingdom/extras", "Kingdom/Extras"),
        ("Kingdom/Bonus", "Kingdom/Bonus"),
    ] {
        let t = file_against_folder(
            FakeBackend::webdav_plain,
            &[
                ("Kingdom/Extras/a.jpg", b"a"),
                ("kingdom/extras", b"a file"),
            ],
            Some(recorded),
        );
        assert_eq!(t.blocked()[0].that, [now]);
        if recorded == now {
            continue;
        }
        t.s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThat)
            .unwrap();
        wait_until("the file to go", || t.at("kingdom/extras").is_none());
        assert_eq!(t.names("Kingdom/Extras"), ["a.jpg"]);
    }
}

/// A file and a folder of one name, blocked. `recorded`: the row names the folder so, as
/// 0.8.0-beta.3 did, and a restart plans again.
fn file_against_folder(
    make: fn() -> FakeBackend,
    files: &[(&str, &[u8])],
    recorded: Option<&str>,
) -> T {
    let mut t = T::new(make(), files);
    t.steady();
    t.policy();
    wait_until("the block", || !t.blocked().is_empty());
    if let Some(recorded) = recorded {
        t.stop();
        t.db()
            .execute(
                "UPDATE merge_block SET that = json_array(?1)",
                [recorded.to_string()],
            )
            .unwrap();
        t.start();
        t.steady();
        t.first_plan();
    }
    t
}

/// A file against a folder, the file is to stay: a folder with something in it is refused,
/// and the answer says what to do; once it is empty it goes.
#[test]
fn a_folder_with_something_in_it_is_not_removed_for_a_file() {
    use ResolveChoice::{KeepThat, KeepThis};
    let winner = [
        ("Kingdom/Extras/a.jpg", b"a" as &[u8]),
        ("kingdom/extras", b"a file"),
    ];
    let loser = [
        ("Kingdom/extras", b"a file" as &[u8]),
        ("kingdom/Extras/a.jpg", b"a"),
    ];
    for (name, make) in all_profiles() {
        for (files, choice, folder, recorded, instead) in [
            (&winner, KeepThis, "Kingdom/Extras", None, "Keep that copy"),
            (
                &winner,
                KeepThis,
                "Kingdom/Extras",
                Some("Kingdom/extras"),
                "Keep that copy",
            ),
            (&loser, KeepThat, "kingdom/Extras", None, "Keep this copy"),
        ] {
            let t = file_against_folder(make, files, recorded);
            let file = format!("{folder}/a.jpg");
            let refused = || {
                let id = t.blocked()[0].id;
                t.s().resolve_conflict(id, choice).unwrap_err().to_string()
            };
            let e = refused();
            assert!(
                e.contains(folder) && e.contains("something in it") && e.contains(instead),
                "{name}: {e}"
            );
            // Only the index shows the file (where the provider pushes its changes, the
            // index may know already), then only the provider.
            t.reader_delete(&file);
            if !t.fake.caps().push {
                assert!(refused().contains("something in it"), "{name}");
            }
            t.sync_feed();
            t.reader_put(&file, b"new");
            assert!(refused().contains("something in it"), "{name}");
            t.reader_delete(&file);
            t.sync_feed();
            // No listing is answered (a plan may be asking for one too).
            let fake = Arc::downgrade(&t.fake);
            t.fake.set_call_hook(Some(Arc::new(move |op| {
                if op == FakeOp::ListDir
                    && let Some(f) = fake.upgrade()
                {
                    f.fail_next(op, BErr::Fatal("no answer".into()));
                }
            })));
            let e = refused();
            t.fake.set_call_hook(None);
            assert!(
                e.contains("could not see") && e.contains(instead),
                "{name}: {e}"
            );
            assert!(t.at(folder).is_some(), "{name}");
            assert_eq!(t.blocked().len(), 1, "{name}: the conflict stays");

            t.s().resolve_conflict(t.blocked()[0].id, choice).unwrap();
            wait_until(&format!("{name}: merged"), || {
                t.sync_feed();
                t.at("kingdom").is_none()
            });
            assert_eq!(t.names("Kingdom"), ["extras"], "{name}");
            assert_eq!(t.bytes("Kingdom/extras").unwrap(), b"a file", "{name}");
        }
    }
}

/// The folder was empty at the click and is no longer when its turn comes.
#[test]
fn a_folder_that_was_filled_since_the_click_stays() {
    for (name, make) in all_profiles() {
        let files: [(&str, &[u8]); 2] = [("Kingdom/Extras/", b""), ("kingdom/extras", b"a file")];
        let t = file_against_folder(make, &files, None);
        t.hold_at_trash(0);
        t.s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThis)
            .unwrap();
        t.wait_held();
        t.reader_put("Kingdom/Extras/b.jpg", b"b");
        t.go_on();
        t.wait_closed();
        assert_eq!(t.names("Kingdom/Extras"), ["b.jpg"], "{name}");
        wait_until(&format!("{name}: the conflict is back"), || {
            t.sync_feed();
            !t.blocked().is_empty()
        });
        assert!(t.at("kingdom/extras").is_some(), "{name}");
    }
}

// ---- a folder with something in it that no listing shows ----------------------------

const HOUR_MS: i64 = 3_600_000;

impl T {
    /// Nothing happens although the scopes are planned again and again.
    fn settled(&self, name: &str) {
        self.wait_closed();
        let seen = || (self.s().recent_merges().len(), self.blocked().len());
        let before = seen();
        for _ in 0..3 {
            std::thread::sleep(QUIET);
            self.s().expire_merge_memos();
        }
        std::thread::sleep(QUIET);
        assert_eq!(seen(), before, "{name}: {:?}", self.s().recent_merges());
    }

    /// The names of the library folder as Bunko shows them, sorted.
    fn shown(&self) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// The storage's next `times` answers about what is in a folder say nothing about it.
    fn describes_nothing(&self, times: usize) {
        let (fake, n) = (Arc::downgrade(&self.fake), AtomicUsize::new(0));
        self.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Contents
                && n.fetch_add(1, Ordering::SeqCst) < times
                && let Some(f) = fake.upgrade()
            {
                f.fail_next(op, BErr::Fatal("not described".into()));
            }
        })));
    }

    fn nothing_removed(&self, name: &str) {
        assert_eq!(self.fake.trashed_log(), Vec::<String>::new(), "{name}");
        assert_eq!(self.fake.deleted_log(), Vec::<String>::new(), "{name}");
    }
}

/// The emptied folder still holds a file no listing shows: it is not removed. It gets a name
/// of its own, with the file in it, and the series has one spelling.
#[test]
fn a_folder_with_an_unlisted_file_is_set_aside() {
    for (name, make) in all_profiles() {
        // With something to move first, and with nothing else in it at all.
        for more in [true, false] {
            let fake = make();
            let mut files: Vec<(&str, &[u8])> = vec![("Kingdom/v1.cbz", b"one"), ("kingdom/", b"")];
            if more {
                files.push(("kingdom/v2.cbz", b"two"));
            }
            let t = T::new(fake, &files);
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
            t.steady();
            t.policy();
            t.wait_merges(1);
            let case = format!("{name}, more {more}");
            assert!(t.at("kingdom").is_none(), "{case}");
            assert_eq!(
                t.bytes("kingdom (not merged)/v3.cbz").as_deref(),
                Some(&b"unseen"[..]),
                "{case}"
            );
            t.nothing_removed(&case);
            assert_eq!(t.shown(), ["Kingdom", "kingdom (not merged)"], "{case}");
            assert_eq!(
                fs::is_file(t.abs("Kingdom/v2.cbz")),
                more,
                "{case}: the rest moved in"
            );
            let m = &t.s().recent_merges()[0];
            assert_eq!(
                (m.moved, m.trashed, m.blocked),
                (1 + u64::from(more), 0, 0),
                "{case}: a rename counts as a move"
            );
            assert!(t.blocked().is_empty(), "{case}");
            t.sync_feed();
            t.settled(&case);
            assert_eq!(t.s().health(), Health::Online, "{case}");
        }
    }
}

/// A cover on its way into the losing folder, not shown yet, while that folder is set aside:
/// it lands beside its volume in the winner, once, and can be removed there for good.
#[test]
fn a_write_being_staged_does_not_go_with_a_folder_that_is_set_aside() {
    let t = T::new(
        FakeBackend::drive_like(),
        &[("Kingdom/v1.cbz", b"one"), ("kingdom/v2.cbz", b"two")],
    );
    t.fake
        .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
    t.steady();
    let src = t.tmp.path().join("cover");
    std::fs::write(&src, b"cover").unwrap();
    let half = Arc::new(Mutex::new(None));
    let (store, dest, half2) = (
        Arc::downgrade(t.s()),
        t.abs("kingdom/v2.webp"),
        half.clone(),
    );
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        // Only its first step, while v2.cbz moves.
        if op == FakeOp::Update
            && half2.lock().is_none()
            && let Some(s) = store.upgrade()
        {
            let w = bunko_store::WriteIntent::new(
                bunko_store::Mode::CreateNew,
                bunko_store::Origin::Thumbs,
                bunko_store::Durability::Deferred,
            );
            *half2.lock() = Some(s.stage_half(&src, &dest, &w).unwrap());
        }
    })));
    t.policy();
    t.wait_merges(1);
    t.fake.set_call_hook(None);
    let half = half.lock().take().expect("staged during the merge");
    t.s().stage_rest(half).unwrap();
    wait_until("the cover beside its volume", || {
        t.bytes("Kingdom/v2.webp").as_deref() == Some(b"cover")
    });
    t.sync_feed();
    assert_eq!(t.shown(), ["Kingdom", "kingdom (not merged)"]);
    assert!(t.at("kingdom (not merged)/v2.webp").is_none());
    wait_until("nothing left to send", || t.s().outbox().is_empty());
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    let cover = t.abs("Kingdom/v2.webp");
    fs::remove_file(&cover).unwrap();
    assert!(!fs::exists(&cover), "listed after its removal");
}

/// The same one level down: the folder below is set aside, then moves into the winner with
/// what is in it, and the emptied losing folder goes.
#[test]
fn a_subfolder_with_an_unlisted_file_moves_in_under_a_name_of_its_own() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/extras/a.jpg", b"a"),
                ("kingdom/Extras/b.jpg", b"b"),
            ],
        );
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/kingdom/Extras/c.jpg"), b"unseen");
        t.steady();
        t.policy();
        wait_until(&format!("{name}: merged"), || t.at("kingdom").is_none());
        t.wait_closed();
        assert_eq!(
            t.names("Kingdom"),
            ["Extras (not merged)", "extras"],
            "{name}"
        );
        assert_eq!(t.names("Kingdom/extras"), ["a.jpg", "b.jpg"], "{name}");
        assert_eq!(
            t.bytes("Kingdom/Extras (not merged)/c.jpg").as_deref(),
            Some(&b"unseen"[..]),
            "{name}"
        );
        t.sync_feed();
        t.settled(name);
    }
}

/// The folder that stays is the one that looks empty: it stays as it is.
#[test]
fn a_winner_that_looks_empty_takes_the_other_ones_files() {
    for (name, make) in all_profiles() {
        let t = T::new(make(), &[("Kingdom/", b""), ("kingdom/v1.cbz", b"one")]);
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/Kingdom/v3.cbz"), b"unseen");
        t.steady();
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.shown(), ["Kingdom"], "{name}");
        assert_eq!(t.names("Kingdom"), ["v1.cbz"], "{name}");
        assert!(t.bytes("Kingdom/v3.cbz").is_some(), "{name}");
        assert!(t.at("kingdom").is_none(), "{name}: it was empty");
    }
}

/// A name that is taken in any capital letters is not used, and a folder that was set aside
/// before does not get the ending twice.
#[test]
fn a_set_aside_folder_takes_a_free_name() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("KINGDOM (Not Merged)/v9.cbz", b"nine"),
                ("Kingdom/v1.cbz", b"one"),
                ("kingdom/", b""),
                ("Saga (not merged)/v1.cbz", b"s"),
                ("saga (not merged)/", b""),
            ],
        );
        for dir in ["kingdom", "saga (not merged)"] {
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/{dir}/v3.cbz"), b"unseen");
        }
        t.steady();
        t.policy();
        t.wait_merges(2);
        assert_eq!(
            t.shown(),
            [
                "KINGDOM (Not Merged)",
                "Kingdom",
                "Saga (not merged)",
                "kingdom (not merged 2)",
                "saga (not merged 2)",
            ],
            "{name}"
        );
        t.nothing_removed(name);
    }
}

/// A stop before or right after the rename: the next start ends in the same state.
#[test]
fn a_stop_while_a_folder_is_set_aside_ends_the_same() {
    for (name, make) in all_profiles() {
        for at in ["MERGE_ASIDE", "MERGE_ASIDE_DONE"] {
            let case = format!("{name}, {at}");
            let mut t = T::new(
                make(),
                &[("Kingdom/v1.cbz", b"one"), ("kingdom/v2.cbz", b"two")],
            );
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
            t.steady();
            t.s().set_failpoint(Some(Arc::new(move |p: &str| p == at)));
            t.policy();
            wait_until("the crash", || t.s().crashed());
            t.stop();
            t.start();
            t.steady();
            t.policy();
            t.wait_merges(1);
            assert_eq!(t.shown(), ["Kingdom", "kingdom (not merged)"], "{case}");
            assert_eq!(t.names("Kingdom"), ["v1.cbz", "v2.cbz"], "{case}");
            assert!(t.at("kingdom").is_none(), "{case}");
            assert!(t.bytes("kingdom (not merged)/v3.cbz").is_some(), "{case}");
            t.nothing_removed(&case);
        }
    }
}

/// A storage that does not rename the folder: it stays as it is, one entry says why and
/// offers no copy to remove, and the merge is not journaled again until something changes.
/// Then it is set aside, and the entry goes.
#[test]
fn a_folder_the_storage_does_not_rename_stays() {
    for (name, make) in all_profiles() {
        for e in [
            BErr::InvalidName,
            BErr::Fatal("no".into()),
            BErr::Transient("the server refuses access (403)".into()),
        ] {
            let case = format!("{name}, {e}");
            let t = T::new(make(), &[("Kingdom/v1.cbz", b"one"), ("kingdom/", b"")]);
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
            t.steady();
            // The rename is the only change this merge asks for.
            let refusing = Arc::new(AtomicBool::new(true));
            let (r2, fake, e2) = (refusing.clone(), Arc::downgrade(&t.fake), e.clone());
            t.fake.set_call_hook(Some(Arc::new(move |op| {
                if op == FakeOp::Update
                    && r2.load(Ordering::SeqCst)
                    && let Some(f) = fake.upgrade()
                {
                    f.fail_next(op, e2.clone());
                }
            })));
            t.policy();
            t.wait_merges(1);
            assert_eq!(t.shown(), ["Kingdom", "kingdom"], "{case}");
            assert!(t.bytes("kingdom/v3.cbz").is_some(), "{case}");
            t.nothing_removed(&case);
            let rows = t.blocked();
            assert_eq!(rows.len(), 1, "{case}: {rows:?}");
            assert_eq!(rows[0].path, "kingdom", "{case}");
            assert!(
                rows[0].this.is_empty() && rows[0].that.is_empty(),
                "{case}: {rows:?}"
            );
            assert_eq!(
                t.s()
                    .resolve_conflict(rows[0].id, ResolveChoice::KeepThat)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput,
                "{case}"
            );
            if matches!(e, BErr::Transient(_)) {
                t.settled(&case); // that merge waited for a later pass first
            }
            assert_eq!(t.s().recent_merges().len(), 1, "{case}");
            // Another file arrives, and the storage renames again.
            refusing.store(false, Ordering::SeqCst);
            t.reader_put("kingdom/v2.cbz", b"two");
            t.sync_feed();
            t.wait_merges(2);
            assert_eq!(t.shown(), ["Kingdom", "kingdom (not merged)"], "{case}");
            wait_until(&format!("{case}: the entry goes"), || {
                t.blocked().is_empty()
            });
        }
    }
}

/// The entry about such a folder is there again when what it says is true again: after the
/// storage did not describe the folders for a while, and after the other one was away.
#[test]
fn the_entry_about_a_folder_that_stays_comes_back() {
    for (name, make) in all_profiles() {
        let t = T::new(make(), &[("Kingdom/v1.cbz", b"one"), ("kingdom/", b"")]);
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
        t.steady();
        let silent = Arc::new(AtomicBool::new(false));
        let (s2, fake) = (silent.clone(), Arc::downgrade(&t.fake));
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            let e = match op {
                FakeOp::Update => BErr::InvalidName,
                FakeOp::Contents if s2.load(Ordering::SeqCst) => {
                    BErr::Fatal("not described".into())
                }
                _ => return,
            };
            if let Some(f) = fake.upgrade() {
                f.fail_next(op, e);
            }
        })));
        t.policy();
        let entry = |when: &str, says: &str| {
            wait_until(
                &format!("{name}, {when}: the entry"),
                || matches!(&t.blocked()[..], [c] if c.path == "kingdom" && c.detail.contains(says)),
            );
        };
        entry("at first", "did not rename it");
        t.wait_closed();

        silent.store(true, Ordering::SeqCst);
        t.plan_again(1);
        entry("no answer", "not described");
        silent.store(false, Ordering::SeqCst);
        entry("an answer again", "did not rename it");
        t.settled(name);

        t.reader_rename("Kingdom", "Another");
        t.sync_feed();
        wait_until(&format!("{name}: the entry goes"), || {
            t.blocked().is_empty()
        });
        t.reader_rename("Another", "Kingdom");
        t.sync_feed();
        entry("both again", "did not rename it");
        t.settled(name);
        assert_eq!(t.shown(), ["Kingdom", "kingdom"], "{name}");
        t.nothing_removed(name);
    }
}

/// The same one level down, where the folder and its counterpart have two parents: the entry
/// stands as long as the folder does, and goes with the other spelling of the parent.
#[test]
fn a_subfolder_the_storage_does_not_rename_keeps_its_entry() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/v1.cbz", b"one"),
                ("Kingdom/extras/", b""),
                ("kingdom/Extras/", b""),
            ],
        );
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/kingdom/Extras/c.jpg"), b"unseen");
        t.steady();
        let fake = Arc::downgrade(&t.fake);
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Update
                && let Some(f) = fake.upgrade()
            {
                f.fail_next(op, BErr::InvalidName);
            }
        })));
        t.policy();
        wait_until(&format!("{name}: the entry"), || !t.blocked().is_empty());
        t.settled(name);
        let rows = t.blocked();
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!(rows[0].path, "kingdom/Extras", "{name}");
        assert!(t.bytes("kingdom/Extras/c.jpg").is_some(), "{name}");
        t.nothing_removed(name);
        t.reader_rename("Kingdom", "Another");
        t.sync_feed();
        t.s().expire_merge_memos();
        wait_until(&format!("{name}: the entry goes"), || {
            t.blocked().is_empty()
        });
    }
}

/// `kingdom` was made again after each merge into `Kingdom` until an entry with both as the
/// copies to choose from came of it. It holds `r5.jpg`.
fn made_again_and_again(make: fn() -> FakeBackend) -> T {
    let t = T::new(
        make(),
        &[("Kingdom/v1.cbz", b"one"), ("kingdom/r1.jpg", b"r")],
    );
    t.steady();
    t.policy();
    t.wait_merges(1);
    for i in 2..=5 {
        t.reader_put(&format!("kingdom/r{i}.jpg"), b"r");
        t.sync_feed();
        if i <= 4 {
            t.wait_merges(i);
        }
    }
    wait_until("the guard", || !t.blocked().is_empty());
    t
}

/// "Keep that copy" on two folders, on a storage that deletes for good: refused while the
/// other one holds something Bunko cannot list or does not show yet, at the click and again
/// when its turn comes. With a bin it goes there, with everything in it.
#[test]
fn a_chosen_copy_does_not_remove_a_folder_with_something_unseen_in_it() {
    for (name, make) in all_profiles() {
        let t = made_again_and_again(make);
        let sealed = || {
            t.fake
                .reader_put_sealed(&format!("{FOLDER}/kingdom/extras/v3.cbz"), b"unseen")
        };
        let keep = || {
            t.s()
                .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThat)
        };
        sealed();
        t.sync_feed();
        if !t.fake.caps().trash_is_final {
            keep().unwrap();
            wait_until(&format!("{name}: gone"), || t.at("kingdom").is_none());
            continue;
        }
        let refused = |what: &str| {
            let e = keep().expect_err(what);
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::DirectoryNotEmpty,
                "{name}, {what}: {e}"
            );
            assert_eq!(t.blocked().len(), 1, "{name}, {what}: the entry stays");
        };
        refused("cannot be listed");
        t.reader_delete("kingdom/extras/v3.cbz");
        t.reader_put("kingdom/v4.cbz", b"new");
        refused("not shown yet");
        wait_until(&format!("{name}: shown"), || {
            fs::is_file(t.abs("kingdom/v4.cbz"))
        });

        // Nothing at the click, and something when its turn comes.
        t.hold_at_trash(0);
        keep().unwrap();
        t.wait_held();
        sealed();
        t.go_on();
        t.wait_closed();
        for rel in ["r5.jpg", "v4.cbz", "extras/v3.cbz"] {
            assert!(
                t.bytes(&format!("kingdom/{rel}")).is_some(),
                "{name}: {rel}"
            );
        }
        wait_until(&format!("{name}: the entry is back"), || {
            t.sync_feed();
            !t.blocked().is_empty()
        });
        t.reader_delete("kingdom/extras/v3.cbz");
        t.sync_feed();
        keep().unwrap();
        wait_until(&format!("{name}: gone"), || t.at("kingdom").is_none());
        assert_eq!(t.bytes("Kingdom/v1.cbz").unwrap(), b"one", "{name}");
    }
}

/// An entry with two copies to choose from is there when the storage does not rename the
/// folder either: it says that from then on, and offers no copy to remove any more.
#[test]
fn an_entry_with_copies_gives_way_to_one_about_the_folder_that_stays() {
    for (name, make) in profiles().into_iter().step_by(2) {
        let mut t = made_again_and_again(make);
        let first = t.blocked().remove(0);
        assert!(!first.this.is_empty() && !first.that.is_empty(), "{name}");
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/kingdom/v3.cbz"), b"unseen");
        t.stop();
        // A day later the folder is merged again.
        t.db()
            .execute("UPDATE merge_group SET created_at = 0", [])
            .unwrap();
        let fake = Arc::downgrade(&t.fake);
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Contents
                && let Some(f) = fake.upgrade()
                && f.node_at(&format!("{FOLDER}/kingdom/r5.jpg")).is_none()
            {
                f.fail_next(FakeOp::Update, BErr::InvalidName);
            }
        })));
        t.start();
        t.steady();
        t.policy();
        wait_until(&format!("{name}: the other entry"), || {
            t.blocked()
                .iter()
                .any(|c| c.detail.contains("did not rename it"))
        });
        let rows = t.blocked();
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        assert_eq!((rows[0].id, rows[0].path.as_str()), (first.id, "kingdom"));
        assert!(
            rows[0].this.is_empty() && rows[0].that.is_empty(),
            "{name}: {rows:?}"
        );
        assert!(t.bytes("kingdom/v3.cbz").is_some(), "{name}");
        // One that moved the file, one that only finds the folder as it is.
        t.wait_merges(6);
        t.settled(name);
    }
}

/// A storage that gives no usable answer about one of the two folders, pass after pass: one
/// entry says why they are not merged and offers no copy to remove. A single failure makes
/// none. Once there is an answer the folders are merged and the entry goes, as it does when
/// the other folder is gone.
#[test]
fn folders_the_storage_does_not_describe_get_one_entry() {
    let twins = |make: fn() -> FakeBackend| {
        let t = T::new(make(), &[("Kingdom/v1.cbz", b"one"), ("kingdom/", b"")]);
        ("kingdom", t)
    };
    let duplicates = |make: fn() -> FakeBackend| {
        let t = T::new(make(), &[("Kingdom/v1.cbz", b"one")]);
        let root = t.fake.node_at(FOLDER).unwrap().pid;
        t.fake.reader_mkdir_in(&root, "Kingdom");
        t.steady();
        t.sync_feed();
        ("Kingdom", t)
    };
    for (what, (at, t)) in [
        ("webdav_plain", twins(FakeBackend::webdav_plain)),
        ("drive_like", twins(FakeBackend::drive_like)),
        ("duplicates", duplicates(FakeBackend::drive_like)),
    ] {
        t.steady();
        t.describes_nothing(usize::MAX);
        t.policy();
        wait_until(&format!("{what}: the entry"), || !t.blocked().is_empty());
        let asked = t.fake.calls(FakeOp::Contents);
        wait_until("more tries", || t.fake.calls(FakeOp::Contents) > asked + 5);
        let rows = t.blocked();
        assert_eq!(rows.len(), 1, "{what}: {rows:?}");
        assert_eq!(rows[0].path, at, "{what}");
        assert!(rows[0].detail.contains("not described"), "{what}: {rows:?}");
        assert!(
            rows[0].this.is_empty() && rows[0].that.is_empty(),
            "{what}: {rows:?}"
        );
        assert!(t.s().recent_merges().is_empty(), "{what}");
        t.nothing_removed(what);
        // The storage answers again.
        t.fake.set_call_hook(None);
        t.wait_merges(1);
        wait_until(&format!("{what}: the entry goes"), || {
            t.blocked().is_empty()
        });
        assert_eq!(t.names(""), ["Kingdom"], "{what}");
        assert_eq!(t.bytes("Kingdom/v1.cbz").unwrap(), b"one", "{what}");
    }

    // One failure is no reason for an entry.
    let (_, t) = twins(FakeBackend::webdav_plain);
    t.steady();
    t.describes_nothing(1);
    t.policy();
    t.wait_merges(1);
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());

    // The other folder goes while the entry stands.
    let (_, t) = twins(FakeBackend::webdav_plain);
    t.steady();
    t.describes_nothing(usize::MAX);
    t.policy();
    wait_until("the entry", || !t.blocked().is_empty());
    t.reader_rename("Kingdom", "Another");
    t.sync_feed();
    wait_until("the entry goes", || t.blocked().is_empty());
    assert_eq!(t.names(""), ["Another", "kingdom"]);
}

/// A file arrives in the emptied folder after the merge saw it empty: the last question
/// before the folder goes finds it. One Bunko lists is merged, another one keeps its folder.
#[test]
fn a_file_that_arrives_before_the_last_look_is_kept() {
    for (name, make) in all_profiles() {
        for sealed in [false, true] {
            let case = format!("{name}, sealed {sealed}");
            let t = T::new(
                make(),
                &[("Kingdom/v1.cbz", b"one"), ("kingdom/v2.cbz", b"two")],
            );
            t.steady();
            let once = AtomicBool::new(false);
            let fake = Arc::downgrade(&t.fake);
            t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                if p == "MERGE_TRASH"
                    && !once.swap(true, Ordering::SeqCst)
                    && let Some(f) = fake.upgrade()
                {
                    let path = format!("{FOLDER}/kingdom/v3.cbz");
                    if sealed {
                        f.reader_put_sealed(&path, b"late");
                    } else {
                        f.reader_put(&path, b"late");
                    }
                }
                false
            })));
            t.policy();
            let now = if sealed {
                "kingdom (not merged)/v3.cbz"
            } else {
                "Kingdom/v3.cbz"
            };
            wait_until(&format!("{case}: the late file at {now}"), || {
                t.s().feed().poll_now();
                t.bytes(now).as_deref() == Some(b"late")
            });
            wait_until(&case, || t.at("kingdom").is_none());
        }
    }
}

/// A leftover that is old enough goes with the emptied folder. A younger one makes the
/// folder wait, without a merge record for it. The stop of a case rename, which can be the
/// only name a file has, is no leftover, nor is one whose time says nothing.
#[test]
fn only_old_leftovers_go_with_a_folder() {
    let hours = |h: i64| -h * HOUR_MS;
    let staged = ".v1.cbz.bunko-1f.tmp";
    for (name, make) in all_profiles() {
        let mut dirs = Vec::new();
        for (i, (file, age, end)) in [
            (staged, Some(hours(25)), "gone"),
            (staged, Some(hours(23)), "waits"),
            (staged, None, "aside"),
            (staged, Some(hours(-48)), "aside"),
            ("v1.cbz.crswap", Some(hours(1)), "gone"),
            ("v1.cbz.crswap", Some(-300_000), "waits"),
            (".bunko-case-1f.tmp", Some(hours(1000)), "aside"),
        ]
        .into_iter()
        .enumerate()
        {
            dirs.push((format!("s{i}"), file, age, end));
        }
        let mut files: Vec<(String, &[u8])> = Vec::new();
        for (dir, ..) in &dirs {
            files.push((format!("{}/v1.cbz", dir.to_uppercase()), b"one"));
            files.push((format!("{dir}/"), b""));
        }
        let files: Vec<(&str, &[u8])> = files.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let t = T::new(make(), &files);
        let mut young = Vec::new();
        for (dir, file, age, end) in &dirs {
            let pid = t
                .fake
                .reader_put_sealed(&format!("{FOLDER}/{dir}/{file}"), b"half");
            let now = t.fake.now_ms();
            t.fake.set_times(&pid, now, age.map_or(0, |a| now + a));
            if *end == "waits" {
                young.push((dir.clone(), pid));
            }
        }
        t.steady();
        t.policy();
        t.wait_merges(5);
        t.settled(name);
        assert_eq!(t.s().recent_merges().len(), 5, "{name}");
        for (dir, file, _, end) in &dirs {
            let aside = format!("{dir} (not merged)/{file}");
            assert_eq!(
                (t.at(dir).is_some(), t.at(&aside).is_some()),
                (*end == "waits", *end == "aside"),
                "{name}: {dir}, {file}, {end}"
            );
        }
        // A day later.
        for (dir, pid) in young {
            t.fake.set_times(&pid, 1, t.fake.now_ms() + hours(25));
            // Asked again until it goes: a pass that looked at the folder just before its
            // file aged notes afterwards that there was nothing to do.
            wait_until(&format!("{name}: {dir} goes"), || {
                t.s().expire_merge_memos();
                t.at(&dir).is_none()
            });
        }
    }
}

/// No answer that says what is in the emptied folder is no proof that it is empty: nothing
/// is removed, the merge ends all the same, and a later pass asks again.
#[test]
fn a_folder_the_storage_does_not_describe_stays() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[("Kingdom/v1.cbz", b"one"), ("kingdom/v2.cbz", b"two")],
        );
        t.steady();
        let unclear = Arc::new(AtomicBool::new(true));
        let (u2, fake) = (unclear.clone(), Arc::downgrade(&t.fake));
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Contents
                && u2.load(Ordering::SeqCst)
                && let Some(f) = fake.upgrade()
            {
                f.fail_next(op, BErr::Fatal("not described".into()));
            }
        })));
        t.policy();
        t.wait_merges(1);
        std::thread::sleep(QUIET);
        assert_eq!(t.names("Kingdom"), ["v1.cbz", "v2.cbz"], "{name}");
        assert!(t.at("kingdom").is_some(), "{name}");
        t.nothing_removed(name);
        unclear.store(false, Ordering::SeqCst);
        wait_until(&format!("{name}: the folder goes"), || {
            t.at("kingdom").is_none()
        });
    }
}

/// What a file manager writes into every folder by itself does not keep two folders apart:
/// the one of the folder that stays is kept.
#[test]
fn files_of_a_file_manager_do_not_block_a_merge() {
    for (name, make) in all_profiles() {
        let t = T::new(
            make(),
            &[
                ("Kingdom/v1.cbz", b"one"),
                ("Kingdom/.DS_Store", b"stays"),
                ("Kingdom/Thumbs.db", b"stays"),
                ("kingdom/v2.cbz", b"two"),
                ("kingdom/.DS_Store", b"other"),
                ("kingdom/thumbs.db", b"other"),
                ("kingdom/desktop.ini", b"only"),
            ],
        );
        t.steady();
        t.policy();
        t.wait_merges(1);
        assert!(t.at("kingdom").is_none(), "{name}: {:?}", t.blocked());
        assert_eq!(
            t.names("Kingdom"),
            [".DS_Store", "Thumbs.db", "desktop.ini", "v1.cbz", "v2.cbz"],
            "{name}"
        );
        assert_eq!(t.bytes("Kingdom/.DS_Store").unwrap(), b"stays", "{name}");
        assert!(t.blocked().is_empty(), "{name}");
    }
}

/// A folder is not removed for a file while something is in it that no listing shows.
#[test]
fn a_folder_with_an_unlisted_file_is_not_removed_for_a_file() {
    for (name, make) in all_profiles() {
        let files: [(&str, &[u8]); 2] = [("Kingdom/Extras/", b""), ("kingdom/extras", b"a file")];
        let t = file_against_folder(make, &files, None);
        t.fake
            .reader_put_sealed(&format!("{FOLDER}/Kingdom/Extras/a.jpg"), b"unseen");
        let e = t
            .s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThis)
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::DirectoryNotEmpty, "{name}");
        assert!(t.bytes("Kingdom/Extras/a.jpg").is_some(), "{name}");
        t.nothing_removed(name);
    }
}

/// [`all_profiles`] whose id is the path: a folder can take the id of a file that went,
/// and the other way round.
fn path_id_profiles() -> Vec<Profile> {
    let mut v = all_profiles();
    v.retain(|(_, make)| make().caps().path_ids);
    assert!(v.len() >= 3, "WebDAV twice, and the plain folder");
    v
}

impl T {
    /// Every merge group is closed and `rel` still holds `bytes`: else a line for `missing`.
    fn still(&self, rel: &str, bytes: &[u8], case: &str, missing: &mut Vec<String>) {
        wait_until(&format!("{case}: every merge group to close"), || {
            self.s().recent_merges().iter().all(|m| m.state == "done")
        });
        if self.bytes(rel).as_deref() != Some(bytes) {
            missing.push(format!("{case}: {rel}: {:?}", self.fake.trashed_log()));
        }
    }
}

/// While the merge pauses, each losing file is replaced by a folder of its name: the plan
/// was for the files, so the folders stay with what is in them.
#[test]
fn a_folder_that_took_a_losing_files_place_stays() {
    const FILES: [&str; 3] = ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"];
    let mut missing = Vec::new();
    for (name, make) in path_id_profiles() {
        for told in [false, true] {
            let case = format!("{name}, told {told}");
            let t = twice(make);
            t.hold_at_trash(0);
            t.policy();
            t.wait_held();
            for f in FILES {
                t.reader_delete(&format!("kingdom/{f}"));
                t.reader_put(&format!("kingdom/{f}/page.jpg"), b"new");
            }
            if told {
                t.sync_feed();
            }
            t.go_on();
            t.wait_closed();
            let before = missing.len();
            for f in FILES {
                t.still(
                    &format!("kingdom/{f}/page.jpg"),
                    b"new",
                    &case,
                    &mut missing,
                );
            }
            if missing.len() > before {
                continue;
            }
            // Planned again as what it is now: a file against a folder.
            t.sync_feed();
            wait_until(&format!("{case}: the conflict"), || !t.blocked().is_empty());
            t.plan_again(2);
            for f in FILES {
                t.still(
                    &format!("kingdom/{f}/page.jpg"),
                    b"new",
                    &case,
                    &mut missing,
                );
            }
            assert_eq!(t.names("Kingdom"), FILES, "{case}");
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

/// "Keep this copy" / "Keep that copy" on two archives: the one to go became a folder
/// before the click, or between the click and its turn.
#[test]
fn a_folder_that_took_the_place_of_an_unwanted_copy_stays() {
    let mut missing = Vec::new();
    for (name, make) in path_id_profiles() {
        for (choice, gone, kept) in [
            (
                ResolveChoice::KeepThat,
                "kingdom/Vol 1.cbz",
                "Kingdom/Vol 1.cbz",
            ),
            (
                ResolveChoice::KeepThis,
                "Kingdom/Vol 1.cbz",
                "kingdom/Vol 1.cbz",
            ),
        ] {
            for before_click in [false, true] {
                let case = format!("{name}, {choice:?}, before the click {before_click}");
                let t = T::new(
                    make(),
                    &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 1.cbz", b"two")],
                );
                t.steady();
                t.policy();
                wait_until("the block", || !t.blocked().is_empty());
                let id = t.blocked()[0].id;
                let bytes = t.bytes(kept).unwrap();
                let becomes_a_folder = || {
                    t.reader_delete(gone);
                    t.reader_put(&format!("{gone}/page.jpg"), b"new");
                };
                if before_click {
                    // Where changes are pushed the index may know already, and the click
                    // is refused: a folder with something in it.
                    becomes_a_folder();
                    let _ = t.s().resolve_conflict(id, choice);
                } else {
                    t.hold_at_trash(0);
                    t.s().resolve_conflict(id, choice).unwrap();
                    t.wait_held();
                    becomes_a_folder();
                    t.go_on();
                }
                let page = format!("{gone}/page.jpg");
                t.still(&page, b"new", &case, &mut missing);
                t.sync_feed();
                t.s().expire_merge_memos();
                t.s().merge_now();
                t.sync_feed();
                t.still(&page, b"new", &case, &mut missing);
                t.still(kept, &bytes, &case, &mut missing);
            }
        }
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

/// The other way round: an empty folder was to give way to a file, and a file took its
/// place. The look at what is in the folder keeps it (a file has no listing): this test
/// does not cover the look at the kind.
#[test]
fn a_file_that_took_an_unwanted_folders_place_stays() {
    let mut missing = Vec::new();
    for (name, make) in path_id_profiles() {
        let files: [(&str, &[u8]); 2] = [("Kingdom/Extras/", b""), ("kingdom/extras", b"a file")];
        let t = file_against_folder(make, &files, None);
        t.hold_at_trash(0);
        t.s()
            .resolve_conflict(t.blocked()[0].id, ResolveChoice::KeepThis)
            .unwrap();
        t.wait_held();
        t.reader_delete("Kingdom/Extras");
        t.reader_put("Kingdom/Extras", b"another file");
        t.go_on();
        t.still("Kingdom/Extras", b"another file", name, &mut missing);
        t.sync_feed();
        t.still("Kingdom/Extras", b"another file", name, &mut missing);
        t.still("kingdom/extras", b"a file", name, &mut missing);
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

/// The emptied losing folder is replaced by a file right after the listing that showed it
/// empty: the file stays.
#[test]
fn a_file_that_took_the_emptied_folders_place_stays() {
    let mut missing = Vec::new();
    for (name, make) in path_id_profiles() {
        let t = T::new(
            make(),
            &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
        );
        t.steady();
        let (fake, done) = (Arc::downgrade(&t.fake), Arc::new(AtomicBool::new(false)));
        let swapped = done.clone();
        let listed = AtomicBool::new(false);
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            let Some(f) = fake.upgrade() else { return };
            if done.load(Ordering::SeqCst)
                || f.node_at(&format!("{FOLDER}/Kingdom/Vol 2.cbz")).is_none()
            {
                return;
            }
            match op {
                FakeOp::ListDir => listed.store(true, Ordering::SeqCst),
                FakeOp::Stat if listed.load(Ordering::SeqCst) => {
                    done.store(true, Ordering::SeqCst);
                    f.reader_delete(&format!("{FOLDER}/kingdom"));
                    f.reader_put(&format!("{FOLDER}/kingdom"), b"a file");
                }
                _ => {}
            }
        })));
        t.policy();
        wait_until(&format!("{name}: the swap"), || {
            swapped.load(Ordering::SeqCst)
        });
        t.wait_closed();
        t.still("kingdom", b"a file", name, &mut missing);
        t.sync_feed();
        t.still("kingdom", b"a file", name, &mut missing);
        assert_eq!(t.names("Kingdom"), ["Vol 1.cbz", "Vol 2.cbz"], "{name}");
    }
    assert!(missing.is_empty(), "{missing:#?}");
}

// ---- the OCR queue file of a series ----------------------------------------------------

const QUEUE: &str = ".mokuro-series-queue.json";

/// A series' queue file: who wrote it, for which folder, its revision.
fn queue_file(instance: &str, series: &str, rev: u64) -> Vec<u8> {
    format!(
        r#"{{"v":2,"instance_id":"{instance}","rev":{rev},"series":"{series}","vols":{{}},"done":{{}}}}"#
    )
    .into_bytes()
}

impl T {
    /// One series in two spellings; `make` says what the queue files of `Kingdom/` and
    /// `kingdom/` are, given this Bunko's id. Other hands than the store's put them there.
    fn with_queue_files(
        fake: FakeBackend,
        make: impl Fn(&str) -> (Option<Vec<u8>>, Option<Vec<u8>>),
    ) -> T {
        let t = T::new(
            fake,
            &[("Kingdom/Vol 1.cbz", b"one"), ("kingdom/Vol 2.cbz", b"two")],
        );
        t.steady();
        let (w, l) = make(t.s().instance_id());
        for (dir, bytes) in [("Kingdom", w), ("kingdom", l)] {
            if let Some(b) = bytes {
                t.reader_put(&format!("{dir}/{QUEUE}"), &b);
            }
        }
        t.sync_feed();
        t
    }

    /// Bunko's own status writer writes `bytes` as the queue file of `dir`.
    fn status_put(&self, dir: &str, bytes: &[u8]) {
        let src = self.tmp.path().join("local-queue");
        std::fs::write(&src, bytes).unwrap();
        let w = bunko_store::WriteIntent::new(
            bunko_store::Mode::Replace { base: None },
            bunko_store::Origin::Status,
            bunko_store::Durability::Deferred,
        );
        fs::publish(&src, self.abs(&format!("{dir}/{QUEUE}")), &w).unwrap();
    }

    /// Both volumes are in `Kingdom/` with the queue file `want`, `kingdom/` is gone and
    /// there is nothing for the admin to decide.
    fn wait_one_queue_file(&self, want: &[u8], case: &str) {
        wait_until(&format!("{case}: one folder"), || {
            self.at("kingdom").is_none()
                && self.names("Kingdom") == [QUEUE, "Vol 1.cbz", "Vol 2.cbz"]
                && self.bytes(&format!("Kingdom/{QUEUE}")).as_deref() == Some(want)
        });
        let c = self.s().conflicts();
        assert!(c.is_empty(), "{case}: {c:?}");
    }
}

/// Of two queue files the one readers go by stays: this Bunko's, about this series, and of
/// two such the later one.
#[test]
fn of_two_queue_files_the_one_readers_go_by_stays() {
    type Make = fn(&str) -> (Vec<u8>, Vec<u8>);
    let cases: [(&str, Make, bool); 8] = [
        (
            "the winner's is newer",
            |me| (queue_file(me, "Kingdom", 9), queue_file(me, "kingdom", 5)),
            false,
        ),
        (
            "the loser's is newer",
            |me| (queue_file(me, "Kingdom", 5), queue_file(me, "kingdom", 9)),
            true,
        ),
        (
            "both are the same",
            |me| (queue_file(me, "Kingdom", 5), queue_file(me, "Kingdom", 5)),
            false,
        ),
        (
            "another Bunko's in the winner",
            |me| {
                (
                    queue_file("another", "Kingdom", 9),
                    queue_file(me, "kingdom", 5),
                )
            },
            true,
        ),
        (
            "another Bunko's in the loser",
            |me| {
                (
                    queue_file(me, "Kingdom", 5),
                    queue_file("another", "kingdom", 9),
                )
            },
            false,
        ),
        (
            "another Bunko's in both",
            |_| {
                (
                    queue_file("another", "Kingdom", 5),
                    queue_file("another", "kingdom", 9),
                )
            },
            false,
        ),
        (
            "about another series in the loser",
            |me| (queue_file(me, "Kingdom", 5), queue_file(me, "Berserk", 9)),
            false,
        ),
        (
            "not readable in the winner",
            |me| (b"not json".to_vec(), queue_file(me, "kingdom", 5)),
            true,
        ),
    ];
    for (name, make) in all_profiles() {
        for (what, files, losers) in cases {
            let t = T::with_queue_files(make(), |me| {
                let (w, l) = files(me);
                (Some(w), Some(l))
            });
            let (w, l) = files(t.s().instance_id());
            t.policy();
            t.wait_one_queue_file(if losers { &l } else { &w }, &format!("{name}, {what}"));
        }
    }
}

/// The queue file is written while the merge runs, after the plan: the later file stays,
/// whatever the plan was about to do with the two.
#[test]
fn a_queue_file_written_since_the_plan_stays() {
    type Make = fn(&str) -> (Option<Vec<u8>>, Option<Vec<u8>>);
    let cases: [(&str, Make); 3] = [
        ("a move", |me| (None, Some(queue_file(me, "kingdom", 5)))),
        ("a replace", |me| {
            (
                Some(queue_file("another", "Kingdom", 1)),
                Some(queue_file(me, "kingdom", 5)),
            )
        }),
        ("a trash", |me| {
            (
                Some(queue_file(me, "Kingdom", 6)),
                Some(queue_file(me, "kingdom", 5)),
            )
        }),
    ];
    for (name, make) in all_profiles() {
        for (what, files) in cases {
            let t = Arc::new(T::with_queue_files(make(), files));
            let later = queue_file(t.s().instance_id(), "Kingdom", 7);
            let (weak, bytes) = (Arc::downgrade(&t), later.clone());
            t.s().set_failpoint(Some(Arc::new(move |p: &str| {
                if p == "MERGE_GROUP"
                    && let Some(t) = weak.upgrade()
                    && t.done_merges() == 0
                {
                    t.status_put("Kingdom", &bytes);
                    assert!(t.s().wait_outbox_idle(WAIT), "{:?}", t.s().outbox());
                }
                false
            })));
            t.policy();
            t.wait_one_queue_file(&later, &format!("{name}, {what}"));
            t.s().set_failpoint(None);
        }
    }
}

/// A queue file for the losing spelling is still waiting to be sent when the merge gets to
/// its folder: it is sent to the winner's, and the folder goes.
#[test]
fn a_queue_file_that_waits_while_the_merge_ends_lands_in_the_winner() {
    for (name, make) in all_profiles() {
        for in_winner in [false, true] {
            let t = Arc::new(T::with_queue_files(make(), |me| {
                (in_winner.then(|| queue_file(me, "Kingdom", 5)), None)
            }));
            let later = queue_file(t.s().instance_id(), "kingdom", 7);
            let (weak, bytes) = (Arc::downgrade(&t), later.clone());
            let once = AtomicBool::new(false);
            t.fake.set_call_hook(Some(Arc::new(move |op| {
                if op == FakeOp::Update
                    && !once.swap(true, Ordering::SeqCst)
                    && let Some(t) = weak.upgrade()
                {
                    t.status_put("kingdom", &bytes);
                }
            })));
            t.policy();
            t.wait_one_queue_file(&later, &format!("{name}, one in the winner: {in_winner}"));
            t.fake.set_call_hook(None);
        }
    }
}

/// A volume that stays in the losing spelling keeps the folder there, but no queue file: a
/// series has one, in the winner.
#[test]
fn a_blocked_volume_does_not_keep_the_queue_file() {
    for (name, make) in all_profiles() {
        let t = T::with_queue_files(make(), |me| {
            (
                Some(queue_file(me, "Kingdom", 5)),
                Some(queue_file(me, "kingdom", 4)),
            )
        });
        t.reader_put("kingdom/Vol 1.cbz", b"another one");
        t.sync_feed();
        t.policy();
        wait_until(&format!("{name}: what can be merged"), || {
            t.names("kingdom") == ["Vol 1.cbz"]
                && t.names("Kingdom") == [QUEUE, "Vol 1.cbz", "Vol 2.cbz"]
        });
        let c = t.blocked();
        assert_eq!(c.len(), 1, "{name}: {c:?}");
        assert_eq!(c[0].path, "kingdom/Vol 1.cbz", "{name}");
    }
}

/// What Bunko itself writes into a series' folder never keeps a losing one there, even where
/// both spellings have it and the two differ.
#[test]
fn bunkos_own_files_do_not_keep_a_losing_folder() {
    for (name, make) in all_profiles() {
        let t = T::with_queue_files(make(), |me| {
            (
                Some(queue_file(me, "Kingdom", 5)),
                Some(queue_file(me, "kingdom", 4)),
            )
        });
        for dir in ["Kingdom", "kingdom"] {
            t.reader_put(&format!("{dir}/Vol 3.cbz"), ARCHIVE);
            t.reader_put(&format!("{dir}/Vol 3.webp"), dir.as_bytes());
            t.reader_put(&format!("{dir}/Vol 3.nocover"), b"");
            let series = format!(r#"{{"version":2,"series_title":"{dir}"}}"#);
            t.reader_put(&format!("{dir}/series.json"), series.as_bytes());
        }
        t.sync_feed();
        t.policy();
        wait_until(&format!("{name}: one folder"), || t.at("kingdom").is_none());
        assert_eq!(
            t.names("Kingdom"),
            [
                QUEUE,
                "Vol 1.cbz",
                "Vol 2.cbz",
                "Vol 3.cbz",
                "Vol 3.nocover",
                "Vol 3.webp",
                "series.json"
            ],
            "{name}"
        );
        assert!(t.blocked().is_empty(), "{name}: {:?}", t.blocked());
    }
}

/// An entry that asks which queue file to keep is over, wherever the files are now.
#[test]
fn an_entry_about_a_queue_file_is_resolved() {
    let t = T::new(FakeBackend::drive_like(), &[("Kingdom/Vol 1.cbz", b"one")]);
    t.steady();
    let db = t.db();
    db.execute(
        "INSERT INTO conflict(id, kind, path, detail, first_seen) \
         VALUES(77, 'case-merge-blocked', ?1, 'they differ', 1)",
        [format!("kingdom/{QUEUE}")],
    )
    .unwrap();
    db.execute(
        "INSERT INTO merge_block(conflict_id, this, that) VALUES(77, ?1, ?2)",
        [
            format!("[\"kingdom/{QUEUE}\"]"),
            format!("[\"Kingdom/{QUEUE}\"]"),
        ],
    )
    .unwrap();
    assert_eq!(t.blocked().len(), 1);
    t.policy();
    wait_until("the entry to go", || t.blocked().is_empty());
}

/// The storage does not give out a queue file: that holds no volume back. One that only the
/// losing spelling has moves in unread, and of two the one that can be read stays.
#[test]
fn a_queue_file_that_cannot_be_read_does_not_hold_the_merge_back() {
    // Is there one in the winner, which of the two cannot be read, and does the loser's stay?
    let cases = [
        ("only the loser's", false, [false, true], true),
        ("the loser's", true, [false, true], false),
        ("the winner's", true, [true, false], true),
        ("both", true, [true, true], false),
    ];
    for (name, make) in all_profiles() {
        for (what, in_winner, unreadable, losers) in cases {
            let case = format!("{name}, {what}");
            let files = |me: &str| (queue_file(me, "Kingdom", 5), queue_file(me, "kingdom", 9));
            let t = T::with_queue_files(make(), |me| {
                let (w, l) = files(me);
                (in_winner.then_some(w), Some(l))
            });
            let refused = BErr::Fatal("no reading here".into());
            for (dir, no) in ["Kingdom", "kingdom"].into_iter().zip(unreadable) {
                if let Some(n) = t.at(&format!("{dir}/{QUEUE}")).filter(|_| no) {
                    t.fake.fail_reads_of(&n.pid, Some(refused.clone()));
                }
            }
            let reads = t.fake.read_log().len();
            let (w, l) = files(t.s().instance_id());
            t.policy();
            t.wait_one_queue_file(if losers { &l } else { &w }, &case);
            if !in_winner {
                assert_eq!(t.fake.read_log().len(), reads, "{case}: read");
            }
        }
    }
}

/// While two queue files cannot be compared because of an error that may pass, nothing is
/// decided about them; then the later one stays.
#[test]
fn two_queue_files_wait_for_an_error_that_may_pass() {
    for (name, make) in all_profiles() {
        let t = T::with_queue_files(make(), |me| {
            (
                Some(queue_file(me, "Kingdom", 5)),
                Some(queue_file(me, "kingdom", 9)),
            )
        });
        let l = t.at(&format!("kingdom/{QUEUE}")).unwrap().pid;
        t.fake
            .fail_reads_of(&l, Some(BErr::Transient("not now".into())));
        t.policy();
        wait_until(&format!("{name}: a second look"), || {
            t.fake.read_log().iter().filter(|r| r.pid == l).count() > 1
        });
        assert!(t.at(&format!("kingdom/{QUEUE}")).is_some(), "{name}");
        t.fake.fail_reads_of(&l, None);
        t.wait_one_queue_file(&queue_file(t.s().instance_id(), "kingdom", 9), name);
    }
}

/// A folder of the queue file's name in the winner: the loser's file stays, one entry says
/// so, and nothing is looked at again until something changes.
#[test]
fn a_queue_file_against_a_folder_keeps_its_entry() {
    for (name, make) in all_profiles() {
        let t = T::with_queue_files(make(), |me| (None, Some(queue_file(me, "kingdom", 5))));
        t.fake.reader_mkdir(&format!("{FOLDER}/Kingdom/{QUEUE}"));
        t.sync_feed();
        t.policy();
        wait_until(&format!("{name}: the entry"), || !t.blocked().is_empty());
        wait_until(&format!("{name}: the volume"), || {
            t.names("kingdom") == [QUEUE]
        });
        t.sync_feed();
        wait_until(&format!("{name}: no more looks"), || {
            let lists = t.fake.calls(FakeOp::ListDir);
            std::thread::sleep(QUIET * 4);
            t.fake.calls(FakeOp::ListDir) == lists
        });
        let c = t.blocked();
        assert_eq!(c.len(), 1, "{name}: {c:?}");
        assert_eq!(c[0].path, format!("kingdom/{QUEUE}"), "{name}");
    }
}

/// A stop at any step: the next start ends with the one file readers go by, once.
#[test]
fn a_stop_at_any_step_leaves_one_queue_file() {
    // The step, and whether only a plan with a replace has it.
    let steps = [
        ("MERGE_GROUP", false),
        ("MERGE_REPLACE", true),
        ("uploaded", true),
        ("MERGE_MOVE", false),
        ("MERGE_MOVED", false),
        ("MERGE_TRASH", false),
        ("MERGE_TRASHED", false),
    ];
    let run = |name: &str, make: fn() -> FakeBackend, at: &'static str, replaces: bool| {
        let revs = if replaces { (5, 9) } else { (9, 5) };
        let case = format!("{name}, {at}");
        let files = |me: &str| {
            (
                queue_file(me, "Kingdom", revs.0),
                queue_file(me, "kingdom", revs.1),
            )
        };
        let mut t = T::with_queue_files(make(), |me| {
            let (w, l) = files(me);
            (Some(w), Some(l))
        });
        t.s().set_failpoint(Some(Arc::new(move |p: &str| p == at)));
        t.policy();
        wait_until(&format!("{case}: the crash"), || t.s().crashed());
        t.stop();
        t.start();
        t.steady();
        let (w, l) = files(t.s().instance_id());
        t.policy();
        t.wait_one_queue_file(if replaces { &l } else { &w }, &case);
    };
    std::thread::scope(|s| {
        for (name, make) in all_profiles() {
            s.spawn(move || {
                for (at, only_replaces) in steps {
                    run(name, make, at, true);
                    if !only_replaces {
                        run(name, make, at, false);
                    }
                }
            });
        }
    });
}

/// The same for a main sidecar that takes the winner's place: one file of the name stays.
#[test]
fn a_stop_after_a_main_was_replaced_leaves_one() {
    for (name, make) in all_profiles() {
        let mut t = two_mains(make);
        let names = t.names("Kingdom");
        t.s()
            .set_failpoint(Some(Arc::new(move |p: &str| p == "uploaded")));
        t.policy();
        wait_until(&format!("{name}: the crash"), || t.s().crashed());
        t.stop();
        t.start();
        t.steady();
        t.policy();
        wait_until(&format!("{name}: one folder"), || t.at("kingdom").is_none());
        assert_eq!(t.names("Kingdom"), names, "{name}");
        assert!(t.blocked().is_empty(), "{name}: {:?}", t.blocked());
    }
}
