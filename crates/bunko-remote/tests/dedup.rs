//! The duplicate-folder merge (D5 rev., spec §5.9 "Duplicates"): Bunko runs Mokuro
//! Reader's merge (#308) on its merge journal, on providers that allow two folders of
//! one name (Drive, MEGA). FakeBackend profiles, real temp dirs, real time, a store
//! driven from std threads (as tests/case_merge.rs).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_remote::merge::DEDUP_RECREATE_LIMIT;
use bunko_remote::{
    BErr, Backend, CaseMergePolicy, CloudHooks, EngineState, MergeChoice, Pid, RemoteStore,
    RemoteStoreConfig, SubmissionResult,
};
use bunko_store::{Health, LibraryStore, MountGuard, WatchEvent, fs};
use parking_lot::Mutex;
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_millis(300);

type Store = RemoteStore<FakeBackend>;

// ---- the server's side, recorded --------------------------------------------------

#[derive(Default)]
struct Rec {
    merged: Mutex<Vec<(String, String)>>,
    removed: Mutex<Vec<String>>,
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
    fn moved(&self, _from: &Path, _to: &Path, _is_dir: bool) {}
    fn removed(&self, path: &Path, _is_dir: bool) {
        self.removed.lock().push(self.rel(path));
    }
    fn sidecar_overwritten(&self, _path: &Path) {}
    fn series_submission(&self, dir: &Path, bytes: &[u8]) -> SubmissionResult {
        self.submissions
            .lock()
            .push((self.rel(dir), bytes.to_vec()));
        // A body the server cannot take (no updated_at, another version, bad JSON).
        if bytes.windows(8).any(|w| w == br#""refuse""#) {
            return SubmissionResult::Refused("refused by the test".into());
        }
        SubmissionResult::Applied
    }
    fn ocr_discarded(&self, _path: &Path) {}
    fn merged(&self, from: &Path, to: &Path, _is_dir: bool) {
        self.merged.lock().push((self.rel(from), self.rel(to)));
    }
}

#[derive(Default)]
struct Policy {
    busy: Mutex<Vec<PathBuf>>,
}

impl CaseMergePolicy for Policy {
    fn prefer_main(&self, _a: &Path, _b: &Path) -> MergeChoice {
        MergeChoice::Block
    }
    fn busy(&self, path: &Path) -> bool {
        self.busy
            .lock()
            .iter()
            .any(|b| b == path || b.starts_with(path))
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
    tune: fn(&mut RemoteStoreConfig),
    events: Arc<Mutex<Vec<WatchEvent>>>,
    /// Every engine state seen since the start (sampled).
    states: Arc<Mutex<Vec<EngineState>>>,
    sampling: Arc<AtomicBool>,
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
    /// A store over `fake` (already holding its roots).
    fn new(fake: FakeBackend) -> T {
        T::with(fake, no_tune)
    }

    fn with(fake: FakeBackend, tune: fn(&mut RemoteStoreConfig)) -> T {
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
            tune,
            events: Arc::default(),
            states: Arc::default(),
            sampling: Arc::new(AtomicBool::new(true)),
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
        store.set_hooks(self.hooks.clone());
        let ev = self.events.clone();
        std::mem::forget(
            store
                .watch(Arc::new(move |e: WatchEvent| ev.lock().push(e)))
                .unwrap(),
        );
        let (s2, states, on) = (
            Arc::downgrade(&store),
            self.states.clone(),
            self.sampling.clone(),
        );
        std::thread::spawn(move || {
            while on.load(Ordering::Acquire) {
                let Some(s) = s2.upgrade() else { return };
                let st = s.engine_state();
                drop(s);
                {
                    let mut v = states.lock();
                    if v.last() != Some(&st) {
                        v.push(st);
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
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

    /// `(name, pid, is_dir)` of the live children of a cloud folder, sorted.
    fn kids(&self, pid: &str) -> Vec<(String, Pid, bool)> {
        let mut out = Vec::new();
        rt().block_on(self.fake.list_dir(pid, &mut |n| {
            if !n.trashed {
                out.push((
                    String::from_utf8_lossy(&n.name_raw).into_owned(),
                    n.pid,
                    n.is_dir,
                ))
            }
        }))
        .unwrap();
        out.sort();
        out
    }

    fn names(&self, pid: &str) -> Vec<String> {
        self.kids(pid).into_iter().map(|(n, _, _)| n).collect()
    }

    /// The pid of the one live child folder `name` of `pid` (panics on none or two).
    fn dir(&self, pid: &str, name: &str) -> Pid {
        let v: Vec<Pid> = self
            .kids(pid)
            .into_iter()
            .filter(|(n, _, d)| n == name && *d)
            .map(|(_, p, _)| p)
            .collect();
        assert_eq!(v.len(), 1, "one folder {name} in {pid}: {v:?}");
        v[0].clone()
    }

    /// The live `mokuro-reader` folders directly in the account's top folder.
    fn top_roots(&self) -> Vec<Pid> {
        self.kids(&self.fake.account_root())
            .into_iter()
            .filter(|(n, _, d)| n == FOLDER && *d)
            .map(|(_, p, _)| p)
            .collect()
    }

    fn bytes_in(&self, pid: &str, name: &str) -> Vec<Vec<u8>> {
        self.kids(pid)
            .into_iter()
            .filter(|(n, _, d)| n == name && !*d)
            .map(|(_, p, _)| self.fake.content(&p).unwrap())
            .collect()
    }

    fn live(&self, pid: &str) -> bool {
        rt().block_on(self.fake.stat(pid))
            .unwrap()
            .is_some_and(|n| !n.trashed)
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

    fn never_suspect(&self) {
        let s = self.states.lock();
        assert!(
            !s.iter().any(|s| matches!(s, EngineState::Suspect { .. })),
            "{s:?}"
        );
        assert_eq!(self.s().health(), Health::Online);
    }

    fn removed_events(&self) -> Vec<WatchEvent> {
        self.events
            .lock()
            .iter()
            .filter(|e| matches!(e, WatchEvent::Removed { .. }))
            .cloned()
            .collect()
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.sampling.store(false, Ordering::Release);
    }
}

/// A new top-level `mokuro-reader` folder (the next one is younger).
fn top_root(f: &FakeBackend) -> Pid {
    f.reader_mkdir_in(&f.account_root(), FOLDER).pid
}

fn mkdir(f: &FakeBackend, parent: &str, name: &str) -> Pid {
    f.reader_mkdir_in(parent, name).pid
}

fn put(f: &FakeBackend, parent: &str, name: &str, bytes: &[u8]) -> Pid {
    f.reader_put_in(parent, name, bytes).pid
}

type Profile = (&'static str, fn() -> FakeBackend);

fn dup_profiles() -> Vec<Profile> {
    vec![
        ("drive_like", FakeBackend::drive_like as fn() -> FakeBackend),
        ("mega_like", FakeBackend::mega_like),
    ]
}

// ---- convergence --------------------------------------------------------------------

#[test]
fn five_duplicate_roots_merge_into_the_canonical_top_level_root() {
    for (name, make) in dup_profiles() {
        let f = make();
        // An older nested root first: never merged (another parent), still read.
        let backup = mkdir(&f, &f.account_root(), "Backup");
        let nested = mkdir(&f, &backup, FOLDER);
        let n_dir = mkdir(&f, &nested, "Nested");
        put(&f, &n_dir, "n.cbz", b"n");
        let roots: Vec<Pid> = (0..5).map(|_| top_root(&f)).collect();
        for (i, r) in roots.iter().enumerate() {
            let s = mkdir(&f, r, "Series");
            put(&f, &s, &format!("v{i}.cbz"), format!("v{i}").as_bytes());
            let own = mkdir(&f, r, &format!("Only {i}"));
            put(&f, &own, "o.cbz", b"o");
        }
        let t = T::new(f);
        t.steady();
        assert!(!t.s().merge_busy(&t.abs("Series")));
        t.policy();
        wait_until(&format!("{name}: one root, one Series"), || {
            t.top_roots().len() == 1
                && t.kids(&roots[0])
                    .iter()
                    .filter(|(n, _, _)| n == "Series")
                    .count()
                    == 1
                && t.names(&t.dir(&roots[0], "Series")).len() == 5
        });
        assert_eq!(t.top_roots(), [roots[0].clone()], "{name}");
        let series = t.dir(&roots[0], "Series");
        assert_eq!(
            t.names(&series),
            ["v0.cbz", "v1.cbz", "v2.cbz", "v3.cbz", "v4.cbz"],
            "{name}"
        );
        for i in 0..5 {
            assert!(
                t.names(&roots[0]).contains(&format!("Only {i}")),
                "{name}: Only {i}"
            );
        }
        // Emptied roots and folders go to the trash, never a permanent delete.
        let trashed = t.fake.trashed_log();
        for r in &roots[1..] {
            assert!(trashed.contains(r), "{name}: {r} trashed");
        }
        assert!(t.fake.deleted_log().is_empty(), "{name}");
        // The nested root is untouched, and still read.
        assert_eq!(t.names(&nested), ["Nested"], "{name}");
        assert!(fs::is_file(t.abs("Nested/n.cbz")), "{name}");
        for i in 0..5 {
            assert!(fs::is_file(t.abs(&format!("Series/v{i}.cbz"))), "{name}");
        }
        t.sync_feed();
        t.never_suspect();
        let merges = t.s().recent_merges();
        assert!(!merges.is_empty());
        assert!(merges.iter().all(|m| m.origin == "dedup"), "{merges:?}");
    }
}

#[test]
fn a_duplicate_root_made_while_running_is_found_and_merged() {
    // Another device's own root, made while the store runs: younger than ours, and
    // older (its clock behind ours), where the canonical root changes under the store.
    for older in [false, true] {
        for (name, make) in dup_profiles() {
            let name = format!("{name}, older: {older}");
            let f = make();
            let a = top_root(&f);
            let sa = mkdir(&f, &a, "S");
            put(&f, &sa, "a.cbz", b"a");
            let t = T::new(f);
            t.steady();
            t.policy();
            let b = top_root(&t.fake);
            if older {
                t.fake.set_times(&b, 1, 1);
            }
            let sb = mkdir(&t.fake, &b, "S");
            put(&t.fake, &sb, "b.cbz", b"b");
            let (keep, gone) = if older { (&b, &a) } else { (&a, &b) };
            t.sync_feed();
            wait_until(&format!("{name}: one root, one S"), || {
                t.top_roots() == [keep.clone()]
                    && t.kids(keep).len() == 1
                    && t.names(&t.dir(keep, "S")) == ["a.cbz", "b.cbz"]
            });
            assert!(t.fake.trashed_log().contains(gone), "{name}");
            assert!(t.fake.deleted_log().is_empty(), "{name}");
            wait_until(&format!("{name}: both volumes in the library"), || {
                fs::is_file(t.abs("S/a.cbz")) && fs::is_file(t.abs("S/b.cbz"))
            });
            t.sync_feed();
            t.never_suspect();
        }
    }
}

#[test]
fn series_folders_merge_level_by_level() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "a.cbz", b"a");
    let suba = mkdir(&f, &sa, "extras");
    put(&f, &suba, "x.jpg", b"x");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "b.cbz", b"b");
    let subb = mkdir(&f, &sb, "extras");
    put(&f, &subb, "y.jpg", b"y");
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("one S, one extras", || {
        t.top_roots().len() == 1
            && t.kids(&a).len() == 1
            && t.kids(&sa).len() == 3
            && t.names(&suba) == ["x.jpg", "y.jpg"]
    });
    assert_eq!(t.names(&sa), ["a.cbz", "b.cbz", "extras"]);
    // Root first, then S, then S/extras: one group per level.
    let mut merges = t.s().recent_merges();
    merges.reverse();
    let winners: Vec<&str> = merges.iter().map(|m| m.winner.as_str()).collect();
    assert_eq!(winners, ["", "S", "S/extras"], "{merges:?}");
    assert!(t.fake.trashed_log().contains(&sb));
    assert!(t.fake.trashed_log().contains(&subb));
    t.sync_feed();
    t.never_suspect();
}

#[test]
fn nfc_and_nfd_spellings_are_not_duplicates() {
    // The reader groups by the exact name, so it never merges these: neither does Bunko.
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let nfd = "\u{30AB}\u{3099}";
    let c = mkdir(&f, &a, "ガ");
    put(&f, &c, "a.cbz", b"a");
    let d = mkdir(&f, &a, nfd);
    put(&f, &d, "b.cbz", b"b");
    let t = T::new(f);
    t.steady();
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert!(t.s().recent_merges().is_empty());
    assert_eq!(t.names(&c), ["a.cbz"]);
    assert_eq!(t.names(&d), ["b.cbz"]);
    // Still one library folder, the union.
    let mut names: Vec<_> = fs::read_dir(t.abs("ガ"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["a.cbz", "b.cbz"]);
}

#[test]
fn a_same_named_file_keeps_the_newer_write_and_a_tie_keeps_the_canonical_copy() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    let old = put(&f, &sa, "v.cbz", b"old");
    let new = put(&f, &sb, "v.cbz", b"new!");
    // A tie: equal write times keep the canonical (older folder's) copy.
    let keep = put(&f, &sa, "t.cbz", b"canon");
    let lose = put(&f, &sb, "t.cbz", b"other");
    let at = f.now_ms();
    f.set_times(&keep, at - 10_000, at);
    f.set_times(&lose, at - 5_000, at);
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
    });
    assert_eq!(t.bytes_in(&sa, "v.cbz"), [b"new!".to_vec()]);
    assert_eq!(t.bytes_in(&sa, "t.cbz"), [b"canon".to_vec()]);
    let trashed = t.fake.trashed_log();
    assert!(trashed.contains(&old) && trashed.contains(&lose));
    assert!(!trashed.contains(&new) && !trashed.contains(&keep));
    assert_eq!(fs::read(t.abs("S/v.cbz")).unwrap(), b"new!");
    assert_eq!(fs::read(t.abs("S/t.cbz")).unwrap(), b"canon");
    t.sync_feed();
    t.never_suspect();
}

#[test]
fn an_unknown_write_time_keeps_the_canonical_copy_the_index_already_shows() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    let keep = put(&f, &sa, "u.cbz", b"canon");
    let lose = put(&f, &sb, "u.cbz", b"known");
    let at = f.now_ms();
    f.set_times(&keep, at - 10_000, 0);
    f.set_times(&lose, at - 5_000, at);
    let t = T::new(f);
    t.steady();
    // Before any merge, the path serves the copy the merge will keep.
    assert_eq!(fs::read(t.abs("S/u.cbz")).unwrap(), b"canon");
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 1
    });
    assert_eq!(t.bytes_in(&sa, "u.cbz"), [b"canon".to_vec()]);
    let trashed = t.fake.trashed_log();
    assert!(trashed.contains(&lose) && !trashed.contains(&keep));
    assert_eq!(fs::read(t.abs("S/u.cbz")).unwrap(), b"canon");
    t.sync_feed();
    t.never_suspect();
}

/// Accepted limit (spec §5.9 "Duplicates"): an OCR file is a file here like any other.
/// An EDITED main or an `edit` layer that loses to a newer write goes to the provider
/// trash, and no layer is written (the case merge would keep the `edit` layer as
/// `edit-2`): the reader's merge (#308) does the same, and the cloud must end the same
/// whoever merges.
#[test]
fn an_edited_main_and_an_edit_layer_keep_the_newer_write_as_the_reader_does() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sa, "v.cbz", b"v");
    let edited = put(
        &f,
        &sa,
        "v.mokuro",
        br#"{"volume_uuid":"u","edited":{"by":"reader"},"pages":[]}"#,
    );
    let old_layer = put(&f, &sa, "v.edit.mokuro", br#"{"pages":["mine"]}"#);
    let generated: &[u8] = br#"{"volume_uuid":"u","ocr_engine":{"id":"mokuro"},"pages":[]}"#;
    put(&f, &sb, "v.mokuro", generated);
    put(&f, &sb, "v.edit.mokuro", br#"{"pages":["theirs"]}"#);
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 3
    });
    assert_eq!(t.bytes_in(&sa, "v.mokuro"), [generated.to_vec()]);
    assert_eq!(
        t.bytes_in(&sa, "v.edit.mokuro"),
        [br#"{"pages":["theirs"]}"#.to_vec()]
    );
    let mut names: Vec<String> = t.kids(&sa).into_iter().map(|(n, _, _)| n).collect();
    names.sort();
    assert_eq!(
        names,
        ["v.cbz", "v.edit.mokuro", "v.mokuro"],
        "no layer written"
    );
    let trashed = t.fake.trashed_log();
    assert!(trashed.contains(&edited) && trashed.contains(&old_layer));
    t.sync_feed();
    t.never_suspect();
}

/// A series' OCR queue file (queue file v2) is regenerated by the lease holder: of two
/// copies a duplicate-folder merge keeps the newer and trashes the other, never both.
#[test]
fn a_series_queue_file_is_not_kept_twice() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sa, "v.cbz", b"v");
    let older = put(&f, &sa, ".mokuro-series-queue.json", br#"{"v":2,"rev":1}"#);
    let newer = br#"{"v":2,"rev":2}"#;
    let later = put(&f, &sb, ".mokuro-series-queue.json", newer);
    let t0 = bunko_remote::fake::EPOCH_MS;
    f.set_times(&older, t0, t0 + 1_000);
    f.set_times(&later, t0, t0 + 5_000);
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
    });
    assert_eq!(
        t.bytes_in(&sa, ".mokuro-series-queue.json"),
        [newer.to_vec()]
    );
    assert!(t.fake.trashed_log().contains(&older));
}

#[test]
fn keep_both_files_all_move_into_the_canonical_root() {
    const KEEP: [&str; 5] = [
        "volume-data.json",
        "goals.json",
        "positions.json",
        ".mokuro-bunko.json",
        ".mokuro-queue.json",
    ];
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    for (i, r) in [&a, &b].into_iter().enumerate() {
        for k in KEEP {
            put(&f, r, k, format!("{{\"copy\":{i}}}").as_bytes());
        }
    }
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("one root", || t.top_roots().len() == 1);
    for k in KEEP {
        assert_eq!(t.bytes_in(&a, k).len(), 2, "{k}: both copies kept");
    }
    // Only the emptied root went to the trash.
    assert_eq!(t.fake.trashed_log(), std::slice::from_ref(&b));
    let dup = t
        .s()
        .conflict_rows()
        .into_iter()
        .filter(|c| c.kind == "dup-file")
        .count();
    assert_eq!(dup, 0, "no dup-file conflict from a merge that expects one");
    t.sync_feed();
    t.never_suspect();
}

#[test]
fn the_older_series_json_is_submitted_then_trashed() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "v.cbz", b"v");
    let old = put(
        &f,
        &sa,
        "series.json",
        br#"{"version":2,"series_title":"S","old":1}"#,
    );
    let sb = mkdir(&f, &b, "S");
    put(
        &f,
        &sb,
        "series.json",
        br#"{"version":2,"series_title":"S","new":1}"#,
    );
    let t = T::new(f);
    t.steady();
    t.hooks.submissions.lock().clear();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
    });
    assert_eq!(
        t.bytes_in(&sa, "series.json"),
        [br#"{"version":2,"series_title":"S","new":1}"#.to_vec()]
    );
    let subs = t.hooks.submissions.lock().clone();
    assert!(
        subs.iter()
            .any(|(d, b)| d == "S" && b == br#"{"version":2,"series_title":"S","old":1}"#),
        "{subs:?}"
    );
    assert!(t.fake.trashed_log().contains(&old));
}

/// The older copy's shelf alignment and volume entries are not guarded by time: re-applied,
/// they would put back an offset the newer copy reset. Only its facts are submitted
/// (those are, by `updated_at`).
#[test]
fn a_losing_series_json_submits_only_its_facts() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "v.cbz", b"v");
    let old = put(
        &f,
        &sa,
        "series.json",
        br#"{"version":2,"series_title":"S","updated_at":"2026-01-01T00:00:00Z","tag":"old","spine_offset":40,"volumes":[{"volume_uuid":"v1","offset":3}]}"#,
    );
    let sb = mkdir(&f, &b, "S");
    put(
        &f,
        &sb,
        "series.json",
        br#"{"version":2,"series_title":"S","updated_at":"2026-02-01T00:00:00Z","volumes":[{"volume_uuid":"v1"}]}"#,
    );
    let t = T::new(f);
    t.steady();
    t.hooks.submissions.lock().clear();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
    });
    assert!(t.fake.trashed_log().contains(&old));
    let subs = t.hooks.submissions.lock().clone();
    let sent: Vec<serde_json::Value> = subs
        .iter()
        .filter(|(d, _)| d == "S")
        .map(|(_, b)| serde_json::from_slice(b).unwrap())
        .filter(|v: &serde_json::Value| v["tag"] == "old")
        .collect();
    assert_eq!(
        sent,
        [serde_json::json!({"version": 2, "series_title": "S",
            "updated_at": "2026-01-01T00:00:00Z", "tag": "old"})],
        "{subs:?}"
    );
}

/// A losing `series.json` the server refuses goes to the trash all the same, as the
/// reader's merge trashes it (the refusal is a lost-write conflict): kept, it would
/// hold its member open and the merge would be planned again every pass.
#[test]
fn a_refused_losing_series_json_is_trashed_all_the_same() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "v.cbz", b"v");
    let old = put(&f, &sa, "series.json", br#"{"version":"1.0.2","refuse":1}"#);
    let sb = mkdir(&f, &b, "S");
    put(
        &f,
        &sb,
        "series.json",
        br#"{"version":2,"series_title":"S"}"#,
    );
    let t = T::new(f);
    t.steady();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
    });
    assert!(t.fake.trashed_log().contains(&old));
    assert_eq!(
        t.bytes_in(&sa, "series.json"),
        [br#"{"version":2,"series_title":"S"}"#.to_vec()]
    );
}

/// A merge that moved and trashed nothing (here a trash the provider keeps refusing) is
/// not planned again until something changes in its folder: no merge record, audit row
/// and listings every merge interval forever.
#[test]
fn a_merge_that_made_no_progress_waits_for_a_change() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "v.cbz", b"older");
    put(&f, &sa, "v.cbz", b"newer");
    for _ in 0..1000 {
        f.fail_next(FakeOp::Trash, bunko_remote::BErr::Fatal("refused".into()));
    }
    let t = T::new(f);
    t.steady();
    t.policy();
    let dedups = |winner: &str| {
        t.s()
            .recent_merges()
            .iter()
            .filter(|m| m.origin == "dedup" && m.state == "done" && m.winner == winner)
            .count()
    };
    // The roots merge (their emptied member's trash is refused too), then S once.
    wait_until("S merged once", || dedups("S") >= 1);
    let roots = dedups("");
    // 40 merge intervals.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!((dedups(""), dedups("S")), (roots, 1));
    // A change in the folder plans it again.
    put(&t.fake, &sb, "w.cbz", b"w");
    t.sync_feed();
    wait_until("planned again", || dedups("S") >= 2);
}

/// An emptied duplicate that still holds a file no listing shows is set aside: it gets a
/// name of its own beside the folder that stays. A second library folder keeps its name,
/// which is how it is found, and nothing is journaled for it again and again.
#[test]
fn a_duplicate_folder_with_an_unlisted_file_is_set_aside() {
    for (name, make) in dup_profiles() {
        let f = make();
        let (root, second) = (top_root(&f), top_root(&f));
        let sa = mkdir(&f, &root, "S");
        let sb = mkdir(&f, &root, "S");
        put(&f, &sa, "v1.cbz", b"one");
        put(&f, &sb, "v2.cbz", b"two");
        put(&f, &second, "a.txt", b"a");
        let t = T::new(f);
        // The two folders have one path, which names the first.
        let hide = |dir: &str| {
            let pid = t.fake.reader_put_sealed("elsewhere/v3.cbz", b"unseen");
            t.fake.reader_move(&pid, dir);
            pid
        };
        let (in_s, in_second) = (hide(&sb), hide(&second));
        t.steady();
        t.policy();
        wait_until(&format!("{name}: set aside"), || {
            t.names(&root) == ["S", "S (not merged)", "a.txt"]
        });
        assert_eq!(t.dir(&root, "S (not merged)"), sb, "{name}");
        assert_eq!(t.names(&sa), ["v1.cbz", "v2.cbz"], "{name}");
        assert_eq!(t.fake.trashed_log(), Vec::<Pid>::new(), "{name}");
        assert_eq!(t.fake.deleted_log(), Vec::<Pid>::new(), "{name}");
        for pid in [&in_s, &in_second] {
            assert_eq!(t.fake.content(pid).unwrap(), b"unseen", "{name}");
        }
        assert_eq!(t.top_roots(), [root.clone(), second.clone()], "{name}");
        // S keeps its path, so its readers hear of no removal.
        wait_until("the merges to end", || {
            t.s().recent_merges().iter().all(|m| m.state == "done")
        });
        assert_eq!(t.removed_events(), vec![], "{name}");
        assert!(fs::is_file(t.abs("S/v2.cbz")), "{name}");
        std::thread::sleep(QUIET * 2);
        let merges = t.s().recent_merges().len();
        for _ in 0..3 {
            t.s().expire_merge_memos();
            std::thread::sleep(QUIET);
        }
        assert_eq!(t.s().recent_merges().len(), merges, "{name}");
        t.sync_feed();
        t.never_suspect();
    }
}

/// The memo only waits an hour: past it, a set that can never progress is planned
/// again. An unchanged plan of a group that made no progress journals nothing new, so
/// however often the memo expires there is one record (no audit row, no "Recent
/// merges" history pushed out); a real change still plans it again.
#[test]
fn a_stuck_merge_journals_once_however_often_its_memo_expires() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "v.cbz", b"older");
    put(&f, &sa, "v.cbz", b"newer");
    for _ in 0..1000 {
        f.fail_next(FakeOp::Trash, bunko_remote::BErr::Fatal("refused".into()));
    }
    let t = T::new(f);
    t.steady();
    t.policy();
    let dedups = |winner: &str| {
        t.s()
            .recent_merges()
            .iter()
            .filter(|m| m.origin == "dedup" && m.state == "done" && m.winner == winner)
            .count()
    };
    wait_until("S merged once", || dedups("S") >= 1);
    let roots = dedups("");
    let lists = || t.fake.calls(FakeOp::ListDir);
    for _ in 0..5 {
        let before = lists();
        // Again and again: a group is done a moment before its memo is made.
        wait_until("planned again", || {
            t.s().expire_merge_memos();
            lists() > before
        });
        // A few merge intervals for the pass to finish.
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!((dedups(""), dedups("S")), (roots, 1));
    put(&t.fake, &sb, "w.cbz", b"w");
    t.sync_feed();
    wait_until("planned again after a change", || dedups("S") >= 2);
}

/// The same stuck set listed in another order (Drive's `files.list` order is
/// unspecified) is the same plan: it journals nothing new either.
#[test]
fn a_stuck_merge_listed_in_another_order_journals_nothing_new() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "a.cbz", b"older a");
    put(&f, &sb, "b.cbz", b"older b");
    put(&f, &sb, "c.cbz", b"older c");
    put(&f, &sa, "a.cbz", b"newer a");
    put(&f, &sa, "b.cbz", b"newer b");
    put(&f, &sa, "c.cbz", b"newer c");
    for _ in 0..1000 {
        f.fail_next(FakeOp::Trash, bunko_remote::BErr::Fatal("refused".into()));
    }
    let t = T::new(f);
    t.steady();
    t.policy();
    let dedups = |winner: &str| {
        t.s()
            .recent_merges()
            .iter()
            .filter(|m| m.origin == "dedup" && m.state == "done" && m.winner == winner)
            .count()
    };
    wait_until("S merged once", || dedups("S") >= 1);
    let roots = dedups("");
    let lists = || t.fake.calls(FakeOp::ListDir);
    for i in 0..4 {
        t.fake.reverse_listings(i % 2 == 0);
        let before = lists();
        // Again and again: a group is done a moment before its memo is made.
        wait_until("planned again", || {
            t.s().expire_merge_memos();
            lists() > before
        });
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!((dedups(""), dedups("S")), (roots, 1));
}

#[test]
fn a_merge_runs_no_hooks_and_announces_no_removal_of_a_surviving_path() {
    let f = FakeBackend::mega_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "v1.cbz", b"1");
    put(&f, &sa, "v2.cbz", b"old");
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "v2.cbz", b"new");
    put(&f, &sb, "v3.cbz", b"3");
    let tb = mkdir(&f, &b, "T");
    put(&f, &tb, "t.cbz", b"t");
    let t = T::new(f);
    t.steady();
    t.events.lock().clear();
    t.policy();
    wait_until("merged", || {
        t.top_roots().len() == 1 && t.kids(&a).len() == 2 && t.kids(&sa).len() == 3
    });
    t.sync_feed();
    t.sync_feed();
    assert_eq!(t.removed_events(), [], "every path survives");
    assert!(t.hooks.merged.lock().is_empty());
    assert!(t.hooks.removed.lock().is_empty());
    for p in ["S/v1.cbz", "S/v2.cbz", "S/v3.cbz", "T/t.cbz"] {
        assert!(fs::is_file(t.abs(p)), "{p}");
    }
    assert_eq!(fs::read(t.abs("S/v2.cbz")).unwrap(), b"new");
    let merges = t.s().recent_merges();
    assert!(merges.iter().all(|m| m.origin == "dedup"), "{merges:?}");
    t.never_suspect();
}

// ---- when it does not run -----------------------------------------------------------

fn two_roots(f: &FakeBackend) -> (Pid, Pid) {
    let a = top_root(f);
    let b = top_root(f);
    let s = mkdir(f, &b, "S");
    put(f, &s, "v.cbz", b"v");
    (a, b)
}

#[test]
fn no_merge_with_dedup_off() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.dedup = false;
    }
    let f = FakeBackend::drive_like();
    let (a, _) = two_roots(&f);
    let t = T::with(f, tune);
    t.steady();
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.top_roots().len(), 2);
    assert!(t.names(&a).is_empty());
    assert!(t.s().recent_merges().is_empty());
}

#[test]
fn no_merge_before_quiet() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.quiet = Duration::from_secs(5);
    }
    let f = FakeBackend::drive_like();
    two_roots(&f);
    let t = T::with(f, tune);
    t.steady();
    t.policy();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(t.top_roots().len(), 2, "not yet quiet");
    t.wait_merges(1);
    assert_eq!(t.top_roots().len(), 1);
}

#[test]
fn no_merge_in_standby() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.lease = true;
    }
    let f = FakeBackend::drive_like();
    let (a, _) = two_roots(&f);
    let marker = serde_json::json!({
        "version": 1, "kind": "mokuro-bunko", "instance_id": "other-install",
        "boot_id": "b", "instance_name": "nas", "epoch": 5,
        "claimed_at": "2026-10-12T10:00:00Z", "ttl_s": 900, "state": "active"
    });
    put(
        &f,
        &a,
        ".mokuro-bunko.json",
        &serde_json::to_vec(&marker).unwrap(),
    );
    let t = T::with(f, tune);
    t.steady();
    wait_until("standby", || {
        t.s().health() == Health::LeaseHeld { by: "nas".into() }
    });
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0);
    assert_eq!(t.top_roots().len(), 2);
    assert_eq!(t.fake.calls(FakeOp::Update), 0);
}

#[test]
fn no_merge_while_suspect() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.suspect_min_removals = 3;
    }
    let f = FakeBackend::drive_like();
    let (a, _) = two_roots(&f);
    let other = mkdir(&f, &a, "Other");
    let gone: Vec<Pid> = (0..10)
        .map(|i| put(&f, &other, &format!("f{i}.jpg"), b"x"))
        .collect();
    let t = T::with(f, tune);
    t.steady();
    for p in &gone {
        t.fake.reader_trash_pid(p);
    }
    t.sync_feed();
    wait_until("suspect", || t.s().health() == Health::Suspect);
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0, "no merge while Suspect");
    assert_eq!(t.top_roots().len(), 2);
    t.s().feed().confirm_suspect();
    t.sync_feed();
    t.wait_merges(1);
    wait_until("one root", || t.top_roots().len() == 1);
}

#[test]
fn no_merge_while_an_ocr_claim_runs_in_a_moving_folder() {
    let f = FakeBackend::drive_like();
    two_roots(&f);
    let t = T::new(f);
    t.steady();
    t.policy.busy.lock().push(t.abs("S/v.cbz"));
    t.policy();
    std::thread::sleep(QUIET * 4);
    assert_eq!(t.done_merges(), 0);
    t.policy.busy.lock().clear();
    t.wait_merges(1);
    assert_eq!(t.top_roots().len(), 1);
}

#[test]
fn providers_without_duplicate_names_never_dedup() {
    // Real duplicates, on a provider whose caps say it has none: the caps gate alone
    // keeps the merge off.
    for (name, make) in dup_profiles() {
        let f = make().without_duplicate_names();
        let (a, _) = two_roots(&f);
        let t = T::new(f);
        t.steady();
        t.policy();
        std::thread::sleep(QUIET * 4);
        assert!(t.s().recent_merges().is_empty(), "{name}");
        assert_eq!(t.fake.calls(FakeOp::Update), 0, "{name}");
        assert_eq!(t.top_roots().len(), 2, "{name}");
        assert!(t.names(&a).is_empty(), "{name}");
        assert!(t.fake.trashed_log().is_empty(), "{name}");
    }
}

// ---- crashes, races, the reader ------------------------------------------------------

#[test]
fn a_crash_at_a_move_or_a_trash_resumes_and_converges() {
    for at in ["MERGE_MOVE", "MERGE_TRASH"] {
        let f = FakeBackend::drive_like();
        let a = top_root(&f);
        let b = top_root(&f);
        let sa = mkdir(&f, &a, "S");
        put(&f, &sa, "v.cbz", b"old");
        let sb = mkdir(&f, &b, "S");
        put(&f, &sb, "v.cbz", b"new");
        put(&f, &sb, "w.cbz", b"w");
        let mut t = T::new(f);
        t.steady();
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        t.s().set_failpoint(Some(Arc::new(move |p: &str| {
            p == at && n2.fetch_add(1, Ordering::SeqCst) == 0
        })));
        t.policy();
        wait_until(&format!("the crash at {at}"), || t.s().crashed());
        assert!(t.s().recent_merges().iter().any(|m| m.state == "open"));
        t.stop();
        t.start();
        t.steady();
        t.policy();
        wait_until(&format!("{at}: converged"), || {
            t.top_roots().len() == 1 && t.kids(&a).len() == 1 && t.kids(&sa).len() == 2
        });
        assert_eq!(t.bytes_in(&sa, "v.cbz"), [b"new".to_vec()], "{at}");
        assert_eq!(t.bytes_in(&sa, "w.cbz"), [b"w".to_vec()], "{at}");
        wait_until("every group closed", || {
            t.s().recent_merges().iter().all(|m| m.state == "done")
        });
        t.sync_feed();
        t.never_suspect();
    }
}

#[test]
fn a_reader_upload_into_the_losing_member_is_merged_next_pass() {
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let b = top_root(&f);
    let sb = mkdir(&f, &b, "S");
    put(&f, &sb, "v.cbz", b"v");
    let t = T::new(f);
    t.steady();
    let fake = t.fake.clone();
    let once = Arc::new(AtomicBool::new(false));
    let (o2, b2) = (once.clone(), b.clone());
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
            fake.reader_put_in(&b2, "late.json", b"{}");
        }
    })));
    t.policy();
    t.wait_merges(1);
    // The finish saw late.json: that root stays for the next pass.
    assert_eq!(t.names(&b), ["late.json"]);
    t.fake.set_call_hook(None);
    t.sync_feed();
    t.wait_merges(2);
    wait_until("one root", || t.top_roots().len() == 1);
    assert_eq!(t.names(&a), ["S", "late.json"]);
    t.never_suspect();
}

#[test]
fn the_reader_merging_the_same_duplicates_at_once_converges() {
    for (name, make) in dup_profiles() {
        let f = make();
        let a = top_root(&f);
        let mut others = Vec::new();
        for i in 0..3 {
            let r = top_root(&f);
            let s = mkdir(&f, &r, "S");
            put(&f, &s, &format!("v{i}.cbz"), b"v");
            put(&f, &r, "volume-data.json", b"{}");
            others.push(r);
        }
        let sa = mkdir(&f, &a, "S");
        put(&f, &sa, "a.cbz", b"a");
        let t = T::new(f);
        t.steady();
        let fake = t.fake.clone();
        let once = Arc::new(AtomicBool::new(false));
        let o2 = once.clone();
        // The reader's whole merge runs in the middle of Bunko's first move.
        t.fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Update && !o2.swap(true, Ordering::SeqCst) {
                fake.run_reader_dedup();
            }
        })));
        t.policy();
        wait_until(&format!("{name}: converged"), || {
            once.load(Ordering::SeqCst)
                && t.top_roots().len() == 1
                && t.kids(&a).iter().filter(|(n, _, _)| n == "S").count() == 1
        });
        t.fake.set_call_hook(None);
        let s = t.dir(&a, "S");
        assert_eq!(
            t.names(&s),
            ["a.cbz", "v0.cbz", "v1.cbz", "v2.cbz"],
            "{name}"
        );
        assert_eq!(t.bytes_in(&a, "volume-data.json").len(), 3, "{name}");
        t.sync_feed();
        t.sync_feed();
        t.never_suspect();
        assert!(
            t.s().conflict_rows().is_empty(),
            "{name}: {:?}",
            t.s().conflict_rows()
        );
        for p in ["S/a.cbz", "S/v0.cbz", "S/v1.cbz", "S/v2.cbz"] {
            assert!(fs::is_file(t.abs(p)), "{name}: {p}");
        }
    }
}

#[test]
fn duplicates_recreated_past_the_limit_stop_being_merged() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.quiet = Duration::from_millis(100);
    }
    let f = FakeBackend::drive_like();
    let a = top_root(&f);
    let sa = mkdir(&f, &a, "S");
    put(&f, &sa, "v.cbz", b"v");
    let t = T::with(f, tune);
    t.steady();
    t.policy();
    let limit = DEDUP_RECREATE_LIMIT as usize;
    for i in 1..=limit + 1 {
        // The reader keys folders by exact name and parent id: it makes `S` again.
        let s = mkdir(&t.fake, &a, "S");
        put(&t.fake, &s, &format!("r{i}.jpg"), b"r");
        t.sync_feed();
        if i <= limit {
            t.wait_merges(i);
        }
    }
    wait_until("the guard", || {
        t.s()
            .conflict_rows()
            .iter()
            .any(|c| c.kind == "dup-recreated")
    });
    let c = t
        .s()
        .conflict_rows()
        .into_iter()
        .find(|c| c.kind == "dup-recreated")
        .unwrap();
    assert_eq!(c.path, "S");
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(t.done_merges(), limit);
    assert_eq!(
        t.kids(&a).iter().filter(|(n, _, _)| n == "S").count(),
        2,
        "the last copy stays"
    );
}

// ---- the marker ---------------------------------------------------------------------

fn quick_lease(c: &mut RemoteStoreConfig) {
    c.lease = true;
}

fn no_dedup_lease(c: &mut RemoteStoreConfig) {
    quick_lease(c);
    c.dedup = false;
}

fn marker_dedup(t: &T) -> Option<bool> {
    let n = t.fake.node_at(&format!("{FOLDER}/.mokuro-bunko.json"))?;
    let v: serde_json::Value = serde_json::from_slice(&t.fake.content(&n.pid)?).ok()?;
    v.get("dedup").and_then(serde_json::Value::as_bool)
}

#[test]
fn the_marker_says_whether_bunko_merges_duplicates() {
    type Case = (
        &'static str,
        fn() -> FakeBackend,
        fn(&mut RemoteStoreConfig),
        bool,
    );
    let cases: [Case; 5] = [
        ("drive_like", FakeBackend::drive_like, quick_lease, true),
        ("mega_like", FakeBackend::mega_like, quick_lease, true),
        (
            "webdav_plain",
            FakeBackend::webdav_plain,
            quick_lease,
            false,
        ),
        (
            "onedrive_like",
            FakeBackend::onedrive_like,
            quick_lease,
            false,
        ),
        (
            "drive_like off",
            FakeBackend::drive_like,
            no_dedup_lease,
            false,
        ),
    ];
    for (name, make, tune, want) in cases {
        let f = make();
        f.reader_mkdir(FOLDER);
        let t = T::with(f, tune);
        t.steady();
        wait_until(&format!("{name}: our marker"), || {
            marker_dedup(&t).is_some()
        });
        assert_eq!(marker_dedup(&t), Some(want), "{name}");
    }
}

#[test]
fn status_file_writes_leave_the_roots_quiet() {
    fn tune(c: &mut RemoteStoreConfig) {
        c.quiet = Duration::from_millis(800);
    }
    let f = FakeBackend::drive_like();
    let (a, _) = two_roots(&f);
    put(&f, &a, ".mokuro-queue.json", b"{}");
    let t = T::with(f, tune);
    t.steady();
    t.policy();
    // The queue file changes more often than quiet_s (Bunko's floor is 60 s on
    // Drive; quiet_s 120 s): the roots still merge.
    let stop = Arc::new(AtomicBool::new(false));
    let (fake, s2, st) = (t.fake.clone(), Arc::downgrade(t.s()), stop.clone());
    let writer = std::thread::spawn(move || {
        let mut i = 0;
        while !st.load(Ordering::Acquire) {
            i += 1;
            fake.reader_put(
                &format!("{FOLDER}/.mokuro-queue.json"),
                format!("{{\"n\":{i}}}").as_bytes(),
            );
            if let Some(s) = s2.upgrade() {
                s.feed().poll_now();
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    });
    let merged = {
        let t0 = Instant::now();
        loop {
            if t.top_roots().len() == 1 {
                break true;
            }
            if t0.elapsed() > Duration::from_secs(8) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    stop.store(true, Ordering::Release);
    writer.join().unwrap();
    assert!(
        merged,
        "the roots merged while the queue file kept changing"
    );
}

// ---- the copy that is meant to stay ---------------------------------------------------

/// Two folders `S` in one root, the first the canonical one.
fn two_folders(make: fn() -> FakeBackend) -> (FakeBackend, Pid, Pid) {
    let f = make();
    let root = top_root(&f);
    let (a, b) = (mkdir(&f, &root, "S"), mkdir(&f, &root, "S"));
    (f, a, b)
}

/// The merge meets an outage at its first trash; `meanwhile` happens before it goes on.
fn pause_at_the_first_trash(t: &T, meanwhile: impl FnOnce()) {
    pause_at_the_first_trash_told(t, true, meanwhile);
}

/// The same; `told`: the feed brings what happened before the merge goes on.
fn pause_at_the_first_trash_told(t: &T, told: bool, meanwhile: impl FnOnce()) {
    let open = Arc::new(AtomicBool::new(true));
    let (gate, shut) = (open.clone(), open.clone());
    t.s()
        .set_lease_gate(Arc::new(move || gate.load(Ordering::Acquire)));
    let (fake, n) = (Arc::downgrade(&t.fake), AtomicUsize::new(0));
    t.fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Trash
            && n.fetch_add(1, Ordering::SeqCst) == 0
            && let Some(f) = fake.upgrade()
        {
            shut.store(false, Ordering::Release);
            f.fail_next(FakeOp::Trash, BErr::Transient("the provider is out".into()));
        }
    })));
    t.policy();
    wait_until("the merge to pause", || {
        !open.load(Ordering::Acquire)
            && t.s()
                .outbox()
                .iter()
                .any(|o| o.kind == "trash" && o.last_error.is_some())
    });
    meanwhile();
    if told {
        t.sync_feed();
    }
    open.store(true, Ordering::Release);
    t.s().merge_now();
    wait_until("every merge group to close", || {
        t.s().recent_merges().iter().all(|m| m.state == "done")
    });
}

#[test]
fn an_older_copy_stays_when_the_newer_one_went_away_during_a_pause() {
    for (name, make) in dup_profiles() {
        // The newer copy is the canonical folder's (the older one is trashed at the end),
        // or the other folder's (the older one is trashed before the newer moves in).
        for newer_is_canonical in [true, false] {
            let (f, a, b) = two_folders(make);
            let (first, second) = if newer_is_canonical {
                (&b, &a)
            } else {
                (&a, &b)
            };
            let older = put(&f, first, "v.cbz", b"older");
            let newer = put(&f, second, "v.cbz", b"newer");
            let t = T::new(f);
            t.steady();
            pause_at_the_first_trash(&t, || t.fake.reader_trash_pid(&newer));
            assert!(
                t.live(&older),
                "{name}, {newer_is_canonical}: the last copy was trashed"
            );
            wait_until(&format!("{name}: one folder"), || !t.live(&b));
            assert_eq!(t.bytes_in(&a, "v.cbz"), [b"older".to_vec()], "{name}");
            t.never_suspect();
        }
    }
}

/// The older copy is moved out of the series during a pause: it stays where it was put.
#[test]
fn an_older_copy_that_was_moved_away_during_a_pause_stays() {
    for (name, make) in dup_profiles() {
        for told in [false, true] {
            let (f, a, b) = two_folders(make);
            let older = put(&f, &b, "v.cbz", b"older");
            put(&f, &a, "v.cbz", b"newer");
            let other = mkdir(&f, &f.node_at(FOLDER).unwrap().pid, "Omnibus");
            let t = T::new(f);
            t.steady();
            pause_at_the_first_trash_told(&t, told, || {
                t.fake.reader_move(&older, &other);
            });
            wait_until(&format!("{name}: one folder"), || {
                t.sync_feed();
                !t.live(&b)
            });
            assert!(t.live(&older), "{name}, told {told}");
            assert_eq!(t.bytes_in(&other, "v.cbz"), [b"older".to_vec()], "{name}");
            assert_eq!(t.bytes_in(&a, "v.cbz"), [b"newer".to_vec()], "{name}");
        }
    }
}

/// The canonical library folder is renamed during a pause, and the feed has not brought it
/// yet: nothing moves into it, and the other one stays.
#[test]
fn nothing_moves_into_a_library_folder_that_was_renamed_unseen() {
    let f = FakeBackend::drive_like();
    let (a, b) = (top_root(&f), top_root(&f));
    put(&f, &a, "old.cbz", b"older");
    f.set_times(&f.node_at(&format!("{FOLDER}/old.cbz")).unwrap().pid, 1, 1);
    put(&f, &b, "old.cbz", b"newer");
    let s = mkdir(&f, &b, "Kingdom");
    let only = put(&f, &s, "Vol 1.cbz", b"the only one");
    let t = T::new(f);
    t.steady();
    pause_at_the_first_trash_told(&t, false, || {
        t.fake.reader_rename(FOLDER, "old library");
    });
    assert!(t.live(&b), "the other library folder stays");
    assert!(t.live(&only));
    assert_eq!(t.names(&b), ["Kingdom", "old.cbz"]);
    assert!(!t.names(&a).contains(&"Kingdom".to_string()));
}

/// The copy an older one gave way to gives way itself, in the same merge: the look follows.
#[test]
fn three_copies_leave_the_newest_in_one_merge() {
    for (name, make) in dup_profiles() {
        let f = make();
        let root = top_root(&f);
        let dirs: Vec<Pid> = (0..3).map(|_| mkdir(&f, &root, "S")).collect();
        put(&f, &dirs[1], "v.cbz", b"oldest");
        put(&f, &dirs[0], "v.cbz", b"older");
        put(&f, &dirs[2], "v.cbz", b"newest");
        let t = T::new(f);
        t.steady();
        t.policy();
        t.wait_merges(1);
        assert_eq!(t.kids(&root).len(), 1, "{name}: {:?}", t.kids(&root));
        assert_eq!(
            t.bytes_in(&dirs[0], "v.cbz"),
            [b"newest".to_vec()],
            "{name}"
        );
        assert_eq!(t.done_merges(), 1, "{name}");
    }
}

/// A losing `series.json` the server refuses is trashed because the other one stays.
#[test]
fn a_refused_series_json_stays_when_the_other_one_went_away() {
    for (name, make) in dup_profiles() {
        let (f, a, b) = two_folders(make);
        let refused = br#"{"refuse":true}"#;
        let older = put(&f, &b, "series.json", refused);
        let newer = put(&f, &a, "series.json", br#"{"newer":true}"#);
        let t = T::new(f);
        t.steady();
        pause_at_the_first_trash(&t, || t.fake.reader_trash_pid(&newer));
        assert!(t.live(&older), "{name}: the last copy was trashed");
        wait_until(&format!("{name}: one folder"), || !t.live(&b));
        assert_eq!(t.bytes_in(&a, "series.json"), [refused.to_vec()], "{name}");
    }
}

/// The canonical folder went to the bin during a pause, and the feed has not brought it
/// yet. Drive lists it as empty: the other folder's files must not be moved into it.
#[test]
fn nothing_moves_into_a_canonical_folder_in_the_bin() {
    for (name, make) in dup_profiles() {
        let (f, a, b) = two_folders(make);
        put(&f, &a, "v.cbz", b"newer");
        let v = put(&f, &b, "v.cbz", b"older");
        let w = put(&f, &b, "w.cbz", b"only here");
        f.set_times(&v, 1, 1);
        let t = T::new(f);
        t.steady();
        t.fake.reader_trash_pid(&a);
        let lists = t.fake.calls(FakeOp::ListDir);
        t.policy();
        // MEGA's push may bring the change first: then there is nothing to merge.
        wait_until("a plan, or the change", || {
            (t.fake.calls(FakeOp::ListDir) > lists && !t.s().merge_busy(&t.abs("S/v.cbz")))
                || t.fake.caps().push
        });
        assert!(t.live(&v) && t.live(&w), "{name}: moved into the bin");
        t.sync_feed();
        assert!(t.live(&v) && t.live(&w), "{name}: moved into the bin");
        assert_eq!(t.names(&b), ["v.cbz", "w.cbz"], "{name}");
        assert_eq!(t.fake.calls(FakeOp::Update), 0, "{name}");
    }
}

/// The newer copy is in the provider's listing and not in the index yet: the merge runs
/// once the feed brought it.
#[test]
fn a_merge_waits_for_a_newer_copy_the_index_does_not_know_yet() {
    for (name, make) in dup_profiles() {
        for newer_is_canonical in [true, false] {
            let (f, a, b) = two_folders(make);
            let (first, second) = if newer_is_canonical {
                (&b, &a)
            } else {
                (&a, &b)
            };
            put(&f, first, "v.cbz", b"older");
            let t = T::new(f);
            t.steady();
            t.sync_feed();
            put(&t.fake, second, "v.cbz", b"newer");
            let lists = t.fake.calls(FakeOp::ListDir);
            t.policy();
            wait_until("a plan", || {
                t.fake.calls(FakeOp::ListDir) >= lists + 2 && !t.s().merge_busy(&t.abs("S/v.cbz"))
            });
            t.sync_feed();
            wait_until(&format!("{name}: one folder"), || !t.live(&b));
            assert_eq!(t.bytes_in(&a, "v.cbz"), [b"newer".to_vec()], "{name}");
        }
    }
}

/// One Drive file with two parents, one in each folder: it is no copy of itself.
#[test]
fn one_file_in_both_folders_stays() {
    let (f, a, b) = two_folders(FakeBackend::drive_like);
    let v = put(&f, &a, "v.cbz", b"one file");
    put(&f, &b, "w.cbz", b"another");
    f.also_in(&v, &b);
    let t = T::new(f);
    t.steady();
    t.policy();
    t.wait_merges(1);
    assert!(t.live(&v), "the only file was trashed");
    assert_eq!(t.names(&a), ["v.cbz", "w.cbz"]);
}
