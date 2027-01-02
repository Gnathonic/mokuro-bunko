//! `RemoteStore` over a real `FolderBackend` (plan §4.1): a library in a temporary
//! folder, driven through `bunko_store::fs` from std threads, with the watcher on and
//! the feed's poll intervals at an hour, so only the watcher brings outside changes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bunko_remote::Backend;
use bunko_remote::folder::{FolderBackend, FolderConfig};
use bunko_remote::series_queue::{SeriesQueueSource, SnapshotFuture};
use bunko_remote::status::{LeaseEvent, MARKER_NAME, Marker};
#[cfg(target_os = "linux")]
use bunko_remote::{CaseMergePolicy, MergeChoice};
use bunko_remote::{RemoteStore, RemoteStoreConfig};
use bunko_store::{Durability, LibraryStore, Mode, MountGuard, Origin, WriteIntent, fs};
use tempfile::TempDir;

const FOLDER: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(30);

type Store = RemoteStore<FolderBackend>;

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Fields drop in order: the store goes before its folders (Windows cannot remove a
/// folder a store still holds files in).
struct T {
    mount: Option<MountGuard>,
    store: Option<Arc<Store>>,
    /// The library folder on disk (what Mokuro Reader's Local Folder would pick).
    lib: PathBuf,
    /// Where the store mounts it.
    root: PathBuf,
    tune: fn(&mut RemoteStoreConfig),
    watch: bool,
    tmp: TempDir,
}

fn no_tune(_: &mut RemoteStoreConfig) {}

/// The lease on.
fn lease_quick(c: &mut RemoteStoreConfig) {
    c.lease = true;
}

impl T {
    fn new(files: &[(&str, &[u8])]) -> T {
        T::with(files, no_tune)
    }

    fn with(files: &[(&str, &[u8])], tune: fn(&mut RemoteStoreConfig)) -> T {
        let tmp = TempDir::new().unwrap();
        // Named otherwise than the root it is reported as.
        let lib = tmp.path().join("library-folder/Manga");
        std::fs::create_dir_all(&lib).unwrap();
        for (rel, bytes) in files {
            let p = lib.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        let root = tmp.path().join("cloud/s/library");
        let mut t = T {
            tmp,
            lib,
            root,
            store: None,
            mount: None,
            tune,
            watch: true,
        };
        t.start();
        t
    }

    /// The library is this Bunko's, one of its volumes is its own upload, and what others
    /// do in the folder is not looked at by itself.
    fn unwatched(files: &[(&str, &[u8])]) -> T {
        let mut t = T::with(files, lease_quick);
        t.stop();
        t.watch = false;
        t.start();
        wait_until("the lease", || {
            t.s().lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
        });
        t.publish("S/own.cbz", b"own zip").unwrap();
        t.idle();
        t.settle_feed();
        t
    }

    /// The look that a start ends with is over: one that is running when a test puts a
    /// folder away can find a part of it gone. The first round can leave one more look to
    /// come, the second does not.
    fn settle_feed(&self) {
        for name in ["one.txt", "two.txt"] {
            std::fs::write(self.disk(name), b"a look").unwrap();
            self.s().feed().poll_now();
            wait_until("a look", || fs::exists(self.abs(name)));
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn remove(&self, rel: &str) -> std::io::Result<()> {
        match rel {
            "S" => fs::remove_dir_all(self.abs(rel)),
            _ => fs::remove_file(self.abs(rel)),
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.tmp.path().join("cloud/s")
    }

    fn cfg(&self) -> RemoteStoreConfig {
        let mut cfg = RemoteStoreConfig::new(&self.root, self.state_dir(), FOLDER);
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        // Only the watcher wakes the feed.
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.quiet = Duration::from_millis(500);
        cfg.lease = false;
        cfg.retry_base = Duration::from_millis(20);
        cfg.mount_id = 7;
        (self.tune)(&mut cfg);
        cfg
    }

    /// [`Self::open`], and the folder is indexed.
    fn start(&mut self) {
        self.open();
        assert!(self.s().wait_steady(WAIT), "{:?}", self.s().engine_state());
    }

    /// Open (or reopen, after [`T::stop`]): a new backend, as after a restart.
    fn open(&mut self) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let backend = rt
            .block_on(FolderBackend::connect(FolderConfig {
                path: self.lib.clone(),
                root_name: FOLDER.into(),
                state_dir: self.state_dir(),
                watch: self.watch,
            }))
            .unwrap();
        drop(rt);
        let store = RemoteStore::open_shared(self.cfg(), Arc::new(backend)).unwrap();
        self.mount = Some(bunko_store::mount(store.clone() as Arc<dyn LibraryStore>));
        self.store = Some(store);
    }

    /// A crash: the store goes away without any further writes.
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

    fn disk(&self, rel: &str) -> PathBuf {
        let mut p = self.lib.clone();
        for s in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(s);
        }
        p
    }

    fn idle(&self) {
        assert!(self.s().wait_outbox_idle(WAIT), "{:?}", self.s().outbox());
    }

    fn local(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.tmp.path().join(format!("local-{name}"));
        std::fs::write(&p, bytes).unwrap();
        p
    }

    fn publish(&self, rel: &str, bytes: &[u8]) -> std::io::Result<bunko_store::Published> {
        let src = self.local(&rel.replace('/', "_"), bytes);
        fs::publish(
            &src,
            self.abs(rel),
            &WriteIntent::new(
                Mode::CreateNew,
                Origin::Ocr { claim: "c1".into() },
                Durability::Deferred,
            ),
        )
    }

    /// A file Bunko makes by itself.
    fn derived(&self, rel: &str, origin: Origin, bytes: &[u8]) {
        let src = self.local("derived", bytes);
        let w = WriteIntent::new(Mode::Replace { base: None }, origin, Durability::Deferred);
        fs::publish(&src, self.abs(rel), &w).unwrap();
    }

    /// Two looks for changes, one after the other.
    fn look(&self) {
        for _ in 0..2 {
            self.s().feed().poll_now();
            std::thread::sleep(Duration::from_millis(700));
        }
    }

    /// Every file in the library folder whose name contains `needle`, outside the
    /// trash.
    fn on_disk_named(&self, dir: &str, needle: &str) -> Vec<PathBuf> {
        std::fs::read_dir(self.disk(dir))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().contains(needle))
            .collect()
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 % 251) as u8).collect()
}

#[test]
fn a_seeded_folder_syncs_and_reads_byte_exact() {
    let cbz = pattern(3 << 20);
    let t = T::new(&[
        ("S/Vol 1.cbz", &cbz),
        ("S/Vol 1.mokuro", b"{\"pages\":[]}"),
        ("S/series.json", b"{\"title\":\"S\"}"),
        ("T/Vol 2.cbz", b"zip"),
        ("volume-data.json", b"{}"),
    ]);
    for rel in [
        "S/Vol 1.cbz",
        "S/Vol 1.mokuro",
        "S/series.json",
        "T/Vol 2.cbz",
        "volume-data.json",
    ] {
        assert!(fs::is_file(t.abs(rel)), "{rel}");
    }
    assert!(fs::is_dir(t.abs("S")));
    assert_eq!(fs::read(t.abs("S/Vol 1.cbz")).unwrap(), cbz);
    assert_eq!(fs::read(t.abs("T/Vol 2.cbz")).unwrap(), b"zip");
    let mut names: Vec<String> = fs::read_dir(t.abs("S"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["Vol 1.cbz", "Vol 1.mokuro", "series.json"]);
}

#[test]
fn a_store_write_lands_in_the_folder() {
    let t = T::new(&[("S/Vol 1.cbz", b"zip")]);
    t.publish("S/Vol 1.mokuro", b"ocr result").unwrap();
    t.idle();
    assert_eq!(
        std::fs::read(t.disk("S/Vol 1.mokuro")).unwrap(),
        b"ocr result"
    );
    let m = fs::metadata(t.abs("S/Vol 1.mokuro")).unwrap();
    assert!(m.own());
    // Nothing of the write's own is left beside it.
    assert!(t.on_disk_named("S", ".bunko-").is_empty());
    // A new folder too.
    fs::create_dir_all(t.abs("New Series")).unwrap();
    assert!(t.disk("New Series").is_dir());
    t.publish("New Series/Vol 1.mokuro", b"x").unwrap();
    t.idle();
    assert_eq!(
        std::fs::read(t.disk("New Series/Vol 1.mokuro")).unwrap(),
        b"x"
    );
}

/// Everything in `from` is in `to` now. Tried for a while: Windows moves no folder while a
/// file in it is being read.
fn move_all(from: &Path, to: &Path) {
    wait_until("the move", || {
        std::fs::read_dir(from)
            .unwrap()
            .flatten()
            .filter(|e| std::fs::rename(e.path(), to.join(e.file_name())).is_err())
            .count()
            == 0
    });
}

/// The library folder is there and empty, as the one a share belongs on is while the share
/// is not mounted: at the first start after an update that lists every library once, at any
/// other start, or while Bunko runs. The library is offline, stays as it was, and nothing is
/// put into the folder; with the files there again Bunko goes on.
fn found_empty(found: &str) {
    let files: [(&str, &[u8]); 4] = [
        ("S/Vol 1.cbz", b"zip"),
        ("S/Vol 1.mokuro", b"{}"),
        ("S/Vol 2.cbz", b"zip"),
        ("T/Vol 1.cbz", b"zip"),
    ];
    // Also a library that Bunko filled by itself.
    for from_outside in [true, false] {
        let seed: &[(&str, &[u8])] = if from_outside { &files } else { &[] };
        let mut t = T::with(seed, lease_quick);
        wait_until("the marker", || t.disk(MARKER_NAME).exists());
        wait_until("the library", || {
            t.s().health() == bunko_store::Health::Online
        });
        for (rel, bytes) in files.iter().filter(|_| !from_outside) {
            wait_until("a folder", || {
                fs::create_dir_all(t.abs(rel).parent().unwrap()).is_ok()
            });
            t.publish(rel, bytes).unwrap();
        }
        t.idle();
        t.look();
        let case = format!("{found}, from outside: {from_outside}");
        let aside = t.tmp.path().join("the share");
        std::fs::create_dir(&aside).unwrap();
        if found == "running" {
            move_all(&t.lib, &aside);
            t.s().feed().poll_now();
        } else {
            t.stop();
            move_all(&t.lib, &aside);
            if found == "the first start" {
                rusqlite::Connection::open(t.state_dir().join("index.sqlite"))
                    .unwrap()
                    .execute("DELETE FROM meta WHERE k = 'name_rule'", [])
                    .unwrap();
            }
            t.open();
        }
        wait_until(&case, || t.s().health() == bunko_store::Health::Offline);
        // More looks, each after the quiet time.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(600));
            t.s().feed().poll_now();
        }
        let there: Vec<_> = std::fs::read_dir(&t.lib).unwrap().flatten().collect();
        assert!(there.is_empty(), "{case}: {there:?}");
        for (rel, _) in files {
            assert!(fs::exists(t.abs(rel)), "{case}: {rel}");
        }
        assert_eq!(t.s().health(), bunko_store::Health::Offline, "{case}");

        move_all(&aside, &t.lib);
        wait_until("the library", || {
            t.s().feed().poll_now();
            t.s().health() == bunko_store::Health::Online
        });
        for (rel, bytes) in files {
            assert_eq!(fs::read(t.abs(rel)).unwrap(), bytes, "{case}: {rel}");
        }
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    }
}

#[test]
fn a_library_folder_found_empty_at_the_first_start_is_left_alone() {
    found_empty("the first start");
}

#[test]
fn a_library_folder_found_empty_at_a_start_is_left_alone() {
    found_empty("a start");
}

#[test]
fn a_library_folder_that_becomes_empty_is_left_alone() {
    found_empty("running");
}

/// The folder itself goes for a moment, as one a system makes and removes with the share, and
/// is there and empty then: still away, also after a restart or an update in between.
#[test]
fn a_library_folder_that_is_gone_and_then_empty_is_left_alone() {
    for (restart, by_beta3) in [(false, false), (true, false), (true, true)] {
        let mut t = T::with(
            &[("S/Vol 1.cbz", b"zip"), ("T/Vol 1.cbz", b"zip")],
            lease_quick,
        );
        wait_until("the marker", || t.disk(MARKER_NAME).exists());
        t.look();
        let aside = t.tmp.path().join("the share");
        wait_until("the move", || std::fs::rename(&t.lib, &aside).is_ok());
        t.look();
        if restart {
            t.stop();
            if by_beta3 {
                // What an earlier version left: it does not say whether the folder held files.
                let at = bunko_remote::folder::snapshot_path(&t.state_dir());
                let mut snap: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&at).unwrap()).unwrap();
                assert!(snap["next"]["entries"].as_object().unwrap().is_empty());
                assert!(snap.as_object_mut().unwrap().remove("held").is_some());
                std::fs::write(&at, snap.to_string()).unwrap();
            }
            t.open();
        }
        std::fs::create_dir(&t.lib).unwrap();
        for _ in 0..4 {
            t.look();
        }
        assert_eq!(
            std::fs::read_dir(&t.lib).unwrap().count(),
            0,
            "{restart} {by_beta3}"
        );
        for rel in ["S/Vol 1.cbz", "T/Vol 1.cbz"] {
            assert!(fs::exists(t.abs(rel)), "{restart} {by_beta3}: {rel}");
        }
        move_all(&aside, &t.lib);
        // Bunko may hold back the removals it saw until its next full listing.
        wait_until("the library", || {
            t.s().feed().poll_now();
            t.s().health() != bunko_store::Health::Offline
        });
        t.look();
        for rel in ["S/Vol 1.cbz", "T/Vol 1.cbz"] {
            assert_eq!(
                fs::read(t.abs(rel)).unwrap(),
                b"zip",
                "{restart} {by_beta3}: {rel}"
            );
        }
    }
}

/// A library folder that was not there at the start is found soon after it is back.
#[test]
fn a_library_folder_that_comes_back_is_found() {
    let mut t = T::with(&[("S/Vol 1.cbz", b"zip")], |c| {
        lease_quick(c);
        c.poll_active = Duration::from_secs(1);
    });
    wait_until("the marker", || t.disk(MARKER_NAME).exists());
    t.look();
    t.stop();
    let aside = t.tmp.path().join("aside");
    wait_until("the move", || std::fs::rename(&t.lib, &aside).is_ok());
    t.open();
    std::thread::sleep(Duration::from_secs(1));
    std::fs::rename(&aside, &t.lib).unwrap();
    wait_until("the delete", || t.remove("S/Vol 1.cbz").is_ok());
    assert!(!t.disk("S/Vol 1.cbz").exists());
}

/// An owner who removed the library folder has Bunko make a new one ("Create it", another
/// driver on the same path): that one is empty as it should be, and is used.
#[test]
fn a_library_folder_that_bunko_made_again_is_used() {
    let mut t = T::with(&[("S/Vol 1.cbz", b"zip")], lease_quick);
    wait_until("the marker", || t.disk(MARKER_NAME).exists());
    t.look();
    t.stop();
    std::fs::remove_dir_all(&t.lib).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let b = FolderBackend::connect(FolderConfig {
            path: t.lib.clone(),
            root_name: FOLDER.into(),
            state_dir: t.tmp.path().join("check"),
            watch: false,
        })
        .await
        .unwrap();
        b.create_root(FOLDER).await.unwrap();
    });
    bunko_remote::folder::made_anew(&t.state_dir()).unwrap();
    t.open();
    wait_until("the empty library", || {
        t.s().feed().poll_now();
        t.s().health() == bunko_store::Health::Online && !fs::exists(t.abs("S/Vol 1.cbz"))
    });
}

/// Writes of a `series.json` that an earlier version kept as failed go at the start; what is
/// said about another write of it stays.
#[test]
fn failed_series_json_writes_from_before_go_at_the_next_start() {
    let mut t = T::new(&[("S/Vol 1.cbz", b"zip")]);
    t.stop();
    let db = rusqlite::Connection::open(t.state_dir().join("state.sqlite")).unwrap();
    for id in [100, 101] {
        db.execute(
            "INSERT INTO outbox (op_id, seq, kind, dest, mode, origin, durability, parent_pid, state, created_at, size)
             VALUES (?1, ?1, 'put', 'S/series.json', 'replace', 'compiler', 'deferred', 'S', 'FAILED', 1, 2)",
            [id],
        )
        .unwrap();
        db.execute(
            "INSERT INTO conflict(kind,path,detail,first_seen)
             VALUES('failed-op', 'S/series.json', 'Bunko may not write', 2)",
            [],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO conflict(kind,path,detail,first_seen)
         VALUES('lost-write', 'S/series.json', 'unreadable', 2)",
        [],
    )
    .unwrap();
    drop(db);
    t.start();
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
    let left = t.s().conflicts();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].2, "unreadable");
}

/// What Bunko makes again by itself and a series folder refuses is one entry for each file,
/// however often it is made; nothing of it is kept, and the entry goes with the next write
/// that lands.
#[cfg(target_os = "linux")]
#[test]
fn a_series_folder_that_takes_no_writes_is_listed_once_for_each_file() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new(&[("S/Vol 1.cbz", b"zip"), ("T/Vol 1.cbz", b"zip")]);
    let mode = |m: u32| {
        std::fs::set_permissions(t.disk("S"), std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o555);
    if std::fs::write(t.disk("S/probe"), b"").is_ok() {
        // Permissions do not hold for root.
        return;
    }
    let made = [
        ("S/series.json", Origin::Compiler),
        ("S/.mokuro-series-queue.json", Origin::Status),
    ];
    let write = |round: u32| {
        for (rel, origin) in &made {
            let bytes = format!("{{\"round\":{round}}}");
            t.derived(rel, origin.clone(), bytes.as_bytes());
        }
        t.idle();
    };
    for round in 1..=4 {
        write(round);
    }
    let mut listed: Vec<String> = t.s().conflicts().into_iter().map(|c| c.1).collect();
    listed.sort();
    assert_eq!(listed, ["S/.mokuro-series-queue.json", "S/series.json"]);
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());

    mode(0o755);
    write(9);
    for (rel, _) in &made {
        assert_eq!(
            std::fs::read(t.disk(rel)).unwrap(),
            b"{\"round\":9}",
            "{rel}"
        );
    }
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
}

/// The queue file of a series folder that was gone when Bunko wrote it: the entry this
/// left goes at the next start. Nobody could clear it.
#[test]
fn an_entry_about_a_queue_file_goes_at_the_next_start() {
    let mut t = T::new(&[("S/Vol 1.cbz", b"zip"), ("T/Vol 1.cbz", b"zip")]);
    // Not watched: once a look has found S gone, a write into it is refused.
    t.stop();
    t.watch = false;
    t.start();
    t.settle_feed();
    let aside = t.tmp.path().join("S aside");
    std::fs::rename(t.disk("S"), &aside).unwrap();
    t.derived("S/.mokuro-series-queue.json", Origin::Status, b"{}");
    wait_until("the entry", || !t.s().conflicts().is_empty());
    std::fs::rename(&aside, t.disk("S")).unwrap();
    t.stop();
    t.start();
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert!(t.s().outbox().is_empty(), "{:?}", t.s().outbox());
}

#[test]
fn a_chrome_style_write_shows_only_after_the_swap() {
    let t = T::new(&[("S/Vol 1.cbz", b"zip")]);
    // Chromium: an empty file (`getFileHandle`), then the bytes into the swap file
    // beside it (`createWritable`). The watcher wakes the feed after its quiet period,
    // so a walk sees each step alone: the empty file is held back either way.
    std::fs::write(t.disk("S/Vol 2.cbz"), b"").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!fs::exists(t.abs("S/Vol 2.cbz")));
    let bytes = pattern(200_000);
    std::fs::write(t.disk("S/Vol 2.cbz.crswap"), &bytes).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!fs::exists(t.abs("S/Vol 2.cbz")));
    assert!(!fs::exists(t.abs("S/Vol 2.cbz.crswap")));
    // The swap lands.
    std::fs::rename(t.disk("S/Vol 2.cbz.crswap"), t.disk("S/Vol 2.cbz")).unwrap();
    let t0 = Instant::now();
    wait_until("the volume", || fs::exists(t.abs("S/Vol 2.cbz")));
    assert!(t0.elapsed() < Duration::from_secs(15), "{:?}", t0.elapsed());
    assert_eq!(fs::read(t.abs("S/Vol 2.cbz")).unwrap(), bytes);
}

#[test]
fn an_outside_delete_is_applied_after_the_grace() {
    let t = T::new(&[("S/Vol 1.cbz", b"one"), ("S/Vol 2.cbz", b"two")]);
    std::fs::remove_file(t.disk("S/Vol 2.cbz")).unwrap();
    wait_until("the removal", || !fs::exists(t.abs("S/Vol 2.cbz")));
    assert!(fs::exists(t.abs("S/Vol 1.cbz")));
    // An outside folder rename: the old path goes, the new one comes.
    std::fs::rename(t.disk("S"), t.disk("Renamed")).unwrap();
    wait_until("the rename", || {
        fs::exists(t.abs("Renamed/Vol 1.cbz")) && !fs::exists(t.abs("S"))
    });
}

/// The scheduler as the test sets it: one queued job in series `S` (queue file v2).
struct Src(parking_lot::Mutex<bunko_sched::series_queue::Snapshot>);

impl SeriesQueueSource for Src {
    fn snapshot(&self) -> SnapshotFuture<'_> {
        let mut s = self.0.lock().clone();
        s.now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        Box::pin(async move { Some(s) })
    }

    fn regeneration_pending(&self, _: &str) -> bool {
        false
    }
}

fn one_queued_job() -> Arc<Src> {
    use bunko_sched::series_queue::{LiveJob, LiveState, RowDesc, SeriesLive, Snapshot};
    let mut s = Snapshot {
        rows: vec![RowDesc {
            kind: "ocr".into(),
            id: "main".into(),
            parts: serde_json::json!([{"role": "recognizer", "name": "Main", "version": "1"}]),
        }],
        ..Snapshot::default()
    };
    s.series.insert(
        "s".into(),
        SeriesLive {
            folder: "S".into(),
            vols: [(
                "Vol 1".to_string(),
                vec![LiveJob {
                    row: "main".into(),
                    state: LiveState::Queued { e: None },
                }],
            )]
            .into(),
        },
    );
    Arc::new(Src(parking_lot::Mutex::new(s)))
}

/// The lease marker lands at the folder's root and the series' queue file v2 in the
/// series folder (the folder is the library root, §3), and a change rewrites it in
/// place; the folder's window is 15 s (§6.4), and no root queue file is written.
#[test]
fn the_lease_marker_and_series_queue_file_are_written_in_the_folder() {
    let t = T::with(&[("S/Vol 1.cbz", b"zip")], |c| {
        lease_quick(c);
        c.queue_floor = Some(Duration::from_millis(200));
    });
    let src = one_queued_job();
    t.s().set_series_queue_source(src.clone());
    wait_until("the lease", || {
        t.s().lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
    });
    wait_until("the series file", || {
        t.disk("S/.mokuro-series-queue.json").is_file()
    });
    let q: serde_json::Value =
        serde_json::from_slice(&std::fs::read(t.disk("S/.mokuro-series-queue.json")).unwrap())
            .unwrap();
    assert_eq!(q["v"], 2, "{q}");
    assert_eq!(q["vols"]["Vol 1"][0][1], "q", "{q}");
    wait_until("the marker's queue block", || {
        t.disk(MARKER_NAME).is_file()
            && Marker::parse(&std::fs::read(t.disk(MARKER_NAME)).unwrap())
                .is_some_and(|m| m.series_queue.is_some())
    });
    let m = Marker::parse(&std::fs::read(t.disk(MARKER_NAME)).unwrap()).unwrap();
    assert!(!m.instance_id.is_empty());
    assert_eq!(q["instance_id"], m.instance_id.as_str());
    // The window W: `queue_floor` here; the folder's own is 15 s.
    assert_eq!(m.series_queue.unwrap()["batch_s"], 1);
    // The job starts: the file is overwritten where it is (the Status fast path).
    {
        use bunko_sched::series_queue::LiveState;
        let mut snap = src.0.lock();
        let job = &mut snap
            .series
            .get_mut("s")
            .unwrap()
            .vols
            .get_mut("Vol 1")
            .unwrap()[0];
        job.state = LiveState::Running {
            t0: 1_794_398_340.0,
            e: None,
        };
    }
    let read = || -> serde_json::Value {
        std::fs::read(t.disk("S/.mokuro-series-queue.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    };
    wait_until("the rewritten series file", || {
        read()["vols"]["Vol 1"][0][1] == "r"
    });
    assert!(read()["rev"].as_i64() > q["rev"].as_i64(), "{}", read());
    t.idle();
    assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    assert_eq!(t.on_disk_named("S", "series-queue").len(), 1);
    assert!(!t.disk(".mokuro-queue.json").exists());
    // Nothing else was left: no temp files at the root or in the series folder.
    assert!(t.on_disk_named("", ".bunko-").is_empty());
    assert!(t.on_disk_named("S", ".bunko-").is_empty());
}

/// A local folder's series files are written every 15 s, at most 100 a window (queue
/// file v2 §6.4): no network, a temporary file and a rename.
#[test]
fn a_folder_writes_series_files_every_15_s() {
    let t = T::new(&[("S/Vol 1.cbz", b"zip")]);
    let sink = t
        .s()
        .series_queue()
        .expect("status files are on by default");
    assert_eq!(sink.window(), Duration::from_secs(15));
}

/// A crash after the rename put the file in place and before the commit: the reopened
/// store proves the file its own (the memo's sha256: no download above 4 MiB) and
/// adopts it, with no conflict and no second copy.
#[test]
fn a_crash_after_the_rename_adopts_the_file_at_reopen() {
    for (name, size) in [("small.mokuro", 1_000usize), ("big.mokuro", 6 << 20)] {
        let mut t = T::new(&[("S/Vol 1.cbz", b"zip")]);
        t.s()
            .set_failpoint(Some(Arc::new(|at: &str| at == "uploaded")));
        let bytes = pattern(size);
        let rel = format!("S/{name}");
        let _ = t.publish(&rel, &bytes);
        wait_until("the crash", || t.s().crashed());
        assert_eq!(
            std::fs::read(t.disk(&rel)).unwrap(),
            bytes,
            "{name}: renamed in place"
        );
        t.stop();
        t.start();
        t.idle();
        let copies = t.on_disk_named("S", name.trim_end_matches(".mokuro"));
        assert_eq!(copies, [t.disk(&rel)], "{name}");
        assert!(
            t.s().conflicts().is_empty(),
            "{name}: {:?}",
            t.s().conflicts()
        );
        // Committed; its echo came before the commit, so it may wait as COMMITTED
        // (dropped at the next start), but nothing is pending or in conflict.
        assert!(
            t.s().outbox().iter().all(|o| o.state == "COMMITTED"),
            "{name}: {:?}",
            t.s().outbox()
        );
        let m = fs::metadata(t.abs(&rel)).unwrap();
        assert!(m.own(), "{name}: adopted as Bunko's own");
        assert_eq!(fs::read(t.abs(&rel)).unwrap(), bytes, "{name}");
    }
}

/// Bunko deletes a volume while a walk of the folder that still saw it is on its way:
/// once that walk's page applies, the volume stays gone. It used to be listed again
/// until the next walk (seen in CI: the catalog answered 200 for its manifest right
/// after a successful DELETE).
#[test]
fn an_own_delete_stays_deleted_when_a_walk_from_before_it_applies() {
    use bunko_remote::ChangeItem;
    use std::sync::mpsc;
    let t = T::new(&[("S/v.cbz", b"zip"), ("S/keep.cbz", b"keep")]);
    // Each page that mentions v.cbz is reported, and waits for its own go-ahead.
    let (seen_tx, seen) = mpsc::channel::<usize>();
    let go = Arc::new((parking_lot::Mutex::new(0usize), parking_lot::Condvar::new()));
    let (seen_tx, g2) = (parking_lot::Mutex::new(seen_tx), go.clone());
    let pages = std::sync::atomic::AtomicUsize::new(0);
    t.s()
        .feed()
        .set_page_hook(Some(Arc::new(move |items: &[ChangeItem]| {
            let mentions = items.iter().any(|i| match i {
                ChangeItem::Upsert(n) => n.pid == "S/v.cbz",
                ChangeItem::Removed { pid } => pid == "S/v.cbz",
            });
            if !mentions {
                return;
            }
            let n = pages.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = seen_tx.lock().send(n);
            let mut allowed = g2.0.lock();
            while *allowed < n {
                if g2.1.wait_for(&mut allowed, WAIT).timed_out() {
                    return;
                }
            }
        })));
    let allow = |n: usize| {
        *go.0.lock() = n;
        go.1.notify_all();
    };
    // The volume's modification time moves (in one step: a rewrite would show the
    // walk an empty file, a write in progress): the walk that follows sees it.
    std::fs::OpenOptions::new()
        .write(true)
        .open(t.disk("S/v.cbz"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    assert_eq!(seen.recv_timeout(WAIT).unwrap(), 1, "a walk saw the touch");
    fs::remove_file(t.abs("S/v.cbz")).unwrap();
    allow(1);
    // The walk after it (which sees the delete) is held: the one before has applied.
    assert_eq!(
        seen.recv_timeout(WAIT).unwrap(),
        2,
        "the walk after the delete"
    );
    assert!(!fs::exists(t.abs("S/v.cbz")), "the deleted volume is back");
    allow(usize::MAX);
    t.s().feed().set_page_hook(None);
    assert!(!fs::exists(t.abs("S/v.cbz")));
    assert!(fs::exists(t.abs("S/keep.cbz")));
}

/// A queue file Bunko may not read, in the losing one of two spellings of a series: the
/// volumes and the file move in, and the folder goes.
#[cfg(target_os = "linux")]
#[test]
fn a_queue_file_without_read_permission_does_not_hold_a_merge_back() {
    use std::os::unix::fs::PermissionsExt;
    struct Merge;
    impl CaseMergePolicy for Merge {
        fn prefer_main(&self, _: &std::path::Path, _: &std::path::Path) -> MergeChoice {
            MergeChoice::Block
        }
    }
    const FILE: &str = ".mokuro-series-queue.json";
    for in_both in [false, true] {
        let file = format!("kingdom/{FILE}");
        let mut files: Vec<(&str, &[u8])> = vec![
            ("Kingdom/Vol 1.cbz", b"one"),
            ("kingdom/Vol 2.cbz", b"two"),
            (&file, b"{}"),
        ];
        let other = format!("Kingdom/{FILE}");
        if in_both {
            files.push((&other, b"{\"v\":2}"));
        }
        let t = T::with(&files, |c| {
            c.quiet = Duration::from_millis(100);
            c.merge_interval = Duration::from_millis(50);
        });
        let none = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(t.disk(&file), none).unwrap();
        t.s().set_case_merge_policy(Arc::new(Merge));
        // Either spelling may be the winner here.
        let there = |rel: &str| t.disk(rel).exists();
        wait_until("one folder", || there("Kingdom") != there("kingdom"));
        let one = if there("Kingdom") {
            "Kingdom"
        } else {
            "kingdom"
        };
        for name in ["Vol 1.cbz", "Vol 2.cbz", FILE] {
            assert!(there(&format!("{one}/{name}")), "{in_both}: {name}");
        }
        wait_until("the merge to end", || {
            !t.s().merge_busy(&t.abs(&format!("{one}/Vol 1.cbz")))
        });
        assert!(t.s().conflicts().is_empty(), "{:?}", t.s().conflicts());
    }
}

/// Moves aside what is in `from`, and `from` with it unless its place stays.
fn set_aside(from: &Path, to: &Path, place_stays: bool) {
    std::fs::rename(from, to).unwrap();
    if place_stays {
        std::fs::create_dir(from).unwrap();
    }
}

fn put_back(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(from);
    std::fs::rename(to, from).unwrap();
}

/// The look that a refused delete asks for: the library lists `rel` no more, which the test
/// put away.
fn wait_unlisted(t: &T, rel: &str) {
    wait_until("the look", || !fs::exists(t.abs(rel)));
}

/// A delete that could not reach the library folder is an error, and takes no file. The next
/// try after they are back does.
#[test]
fn a_delete_without_the_library_folder_is_an_error() {
    // Its folder is gone, is empty, or holds a file that others left there.
    for what in ["gone", "empty", "stray"] {
        for rel in ["S/v.cbz", "S/own.cbz", "S"] {
            let t = T::unwatched(&[("S/v.cbz", b"zip")]);
            let aside = t.tmp.path().join("aside");
            set_aside(&t.lib, &aside, what != "gone");
            if what == "stray" {
                std::fs::write(t.disk("notes.txt"), b"mine").unwrap();
            }
            let e = t.remove(rel).expect_err(&format!("{what}: {rel}"));
            assert!(bunko_store::is_unavailable(&e), "{what}: {rel}: {e}");
            assert!(aside.join(rel).exists(), "{what}: {rel}");
            if what == "stray" {
                wait_unlisted(&t, rel);
            } else {
                // Without its folder the library is away, and stays as it was.
                assert!(fs::exists(t.abs(rel)), "{what}: {rel}");
            }
            put_back(&t.lib, &aside);
            assert!(t.disk(rel).exists());
            wait_until("the next try", || t.remove(rel).is_ok());
            assert!(!t.disk(rel).exists(), "{what}: {rel}");
            assert!(!fs::exists(t.abs(rel)), "{what}: {rel}");
        }
    }
}

/// The same for the folder of one series.
#[test]
fn a_delete_without_the_series_folder_is_an_error() {
    for rel in ["S/v.cbz", "S/own.cbz"] {
        let t = T::unwatched(&[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
        let aside = t.tmp.path().join("aside");
        set_aside(&t.disk("S"), &aside, true);
        let e = t.remove(rel).expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        assert!(aside.join(&rel["S/".len()..]).exists(), "{rel}");
        wait_unlisted(&t, rel);
        put_back(&t.disk("S"), &aside);
        wait_until("the next try", || t.remove(rel).is_ok());
        assert!(!t.disk(rel).exists(), "{rel}");
    }
}

/// The same with nothing beside it, and for the series itself.
#[test]
fn a_series_delete_without_its_folder_is_an_error() {
    let one: &[(&str, &[u8])] = &[("S/v.cbz", b"zip"), ("A/a.cbz", b"zip")];
    let more: &[(&str, &[u8])] = &[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")];
    let below: &[(&str, &[u8])] = &[("S/v.cbz", b"zip"), ("S/Extra/w.cbz", b"zip")];
    let cases = [
        (one, "S", "v.cbz", "S/v.cbz"),
        (one, "S", "v.cbz", "S"),
        (more, "S", "v.cbz", "S"),
        (below, "S", "v.cbz", "S"),
        (below, "S/Extra", "w.cbz", "S"),
    ];
    let case = |files: &[(&str, &[u8])], away: &str, archive: &str, rel: &str| {
        let what = format!("{} files, {away} away: {rel}", files.len());
        let mut t = T::with(files, lease_quick);
        t.stop();
        t.watch = false;
        t.start();
        wait_until("the lease", || {
            t.s().lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
        });
        t.idle();
        t.settle_feed();
        let aside = t.tmp.path().join("aside");
        set_aside(&t.disk(away), &aside, true);
        let e = t.remove(rel).expect_err(&what);
        assert!(bunko_store::is_unavailable(&e), "{what}: {e}");
        assert!(aside.join(archive).exists(), "{what}");
        assert!(t.disk(away).exists(), "{what}");
        wait_unlisted(&t, &format!("{away}/{archive}"));
        assert_eq!(fs::exists(t.abs("S/v.cbz")), away != "S", "{what}");
        put_back(&t.disk(away), &aside);
        wait_until("the next try", || t.remove(rel).is_ok());
        assert!(!t.disk(rel).exists(), "{what}");
        assert!(!fs::exists(t.abs(rel)), "{what}");
    };
    // All at once: the feed rests between two looks.
    std::thread::scope(|s| {
        for (files, away, archive, rel) in cases {
            s.spawn(move || case(files, away, archive, rel));
        }
    });
    // A series without a volume is a folder, and goes.
    let t = T::unwatched(&[("S/v.cbz", b"zip")]);
    fs::create_dir(t.abs("New")).unwrap();
    fs::remove_dir_all(t.abs("New")).unwrap();
    assert!(!t.disk("New").exists());
}

/// The files of a series go after Bunko found them all, and right before the folder does:
/// the empty folder that is left is not the series.
#[test]
fn a_series_whose_files_go_during_its_delete_is_an_error() {
    for (away, archive) in [("S", "v.cbz"), ("S/Extra", "w.cbz")] {
        let t = T::unwatched(&[("S/v.cbz", b"zip"), ("S/Extra/w.cbz", b"zip")]);
        let aside = t.tmp.path().join("aside");
        let (from, to, first) = (t.disk(away), aside.clone(), AtomicBool::new(true));
        t.s().set_failpoint(Some(Arc::new(move |at: &str| {
            if at == "TRASHING" && first.swap(false, Ordering::SeqCst) {
                set_aside(&from, &to, true);
            }
            false
        })));
        let e = t.remove("S").expect_err(away);
        assert!(bunko_store::is_unavailable(&e), "{away}: {e}");
        assert!(aside.join(archive).exists(), "{away}");
        assert!(t.disk(away).exists(), "{away}");
        wait_unlisted(&t, &format!("{away}/{archive}"));
        assert_eq!(fs::exists(t.abs("S/v.cbz")), away != "S", "{away}");
        put_back(&t.disk(away), &aside);
        wait_until("the next try", || t.remove("S").is_ok());
        assert!(!t.disk("S").exists() && !fs::exists(t.abs("S")), "{away}");
    }
}

/// A series folder that lists all but one of its archives can be another folder.
#[test]
fn a_series_delete_with_one_archive_missing_is_an_error() {
    let t = T::unwatched(&[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
    let aside = t.tmp.path().join("aside");
    std::fs::rename(t.disk("S/w.cbz"), &aside).unwrap();
    let e = t.remove("S").unwrap_err();
    assert!(bunko_store::is_unavailable(&e), "{e}");
    assert!(t.disk("S/v.cbz").exists() && t.disk("S/own.cbz").exists());
    assert!(fs::exists(t.abs("S/v.cbz")));
    std::fs::rename(&aside, t.disk("S/w.cbz")).unwrap();
    wait_until("the next try", || t.remove("S").is_ok());
    assert!(!t.disk("S").exists() && !fs::exists(t.abs("S")));
}

/// What Bunko may not reach, or finds under another spelling or being written, is there.
#[test]
fn a_file_bunko_cannot_take_is_not_deleted() {
    #[cfg(unix)]
    for mode in [0o000, 0o444] {
        use std::os::unix::fs::PermissionsExt;
        let t = T::unwatched(&[("S/v.cbz", b"zip")]);
        let may = |mode| {
            let p = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(t.disk("S"), p).unwrap();
        };
        may(mode);
        // Root may do everything.
        let bound = std::fs::metadata(t.disk("S/v.cbz")).is_err();
        let results = ["S/v.cbz", "S/own.cbz"].map(|rel| (rel, t.remove(rel)));
        may(0o755);
        for (rel, r) in results.into_iter().filter(|_| bound) {
            assert!(r.is_err(), "{mode:o}: {rel}");
            assert!(t.disk(rel).exists(), "{mode:o}: {rel}");
            wait_until("the next try", || t.remove(rel).is_ok());
            assert!(!t.disk(rel).exists(), "{mode:o}: {rel}");
        }
    }
    for (rel, other) in [("S/v.cbz", "S/V.cbz"), ("S/own.cbz", "S/Own.cbz")] {
        let t = T::unwatched(&[("S/v.cbz", b"zip")]);
        std::fs::rename(t.disk(rel), t.disk(other)).unwrap();
        let e = t.remove(rel).expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        assert!(t.disk(other).exists());
    }
    for rel in ["S/v.cbz", "S/own.cbz"] {
        let t = T::unwatched(&[("S/v.cbz", b"zip")]);
        // As Chromium writes: the file is empty, and its bytes come beside it.
        std::fs::write(t.disk(rel), b"").unwrap();
        std::fs::write(t.disk(&format!("{rel}.crswap")), b"half").unwrap();
        let e = t.remove(rel).expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        assert!(t.disk(rel).exists());
    }
}

/// Somebody else deleted it. An empty folder where a disk was looks the same, so that is an
/// error, and the library shows it no more after the next look.
#[test]
fn what_is_gone_from_the_folder_already_is_an_error_once() {
    for rel in ["S/v.cbz", "S/own.cbz", "S"] {
        let t = T::unwatched(&[("S/v.cbz", b"zip"), ("S/w.cbz", b"zip")]);
        if rel == "S" {
            std::fs::remove_dir_all(t.disk(rel)).unwrap();
        } else {
            std::fs::remove_file(t.disk(rel)).unwrap();
        }
        let e = t.remove(rel).expect_err(rel);
        assert!(bunko_store::is_unavailable(&e), "{rel}: {e}");
        wait_until("the feed", || !fs::exists(t.abs(rel)));
    }
}

/// Whether the folder has a file at this moment is read from the folder, not from what is
/// listed of it: in any letter case and Unicode form, also one that is never listed.
#[test]
fn whether_the_folder_has_a_file_is_read_from_the_folder() {
    let t = T::unwatched(&[("S/v.cbz", b"zip")]);
    let has = |rels: &[&str]| {
        let paths: Vec<PathBuf> = rels.iter().map(|rel| t.abs(rel)).collect();
        fs::has_any(&paths)
    };
    assert!(has(&["S"]).unwrap() && has(&["s/V.CBZ"]).unwrap());
    assert!(!has(&["S/w.cbz", "S/v.cbz/x", "W", "W/w.cbz", "S/\u{304c}.cbz"]).unwrap());
    // As macOS writes it: the letter and its mark apart.
    std::fs::write(t.disk("S/\u{304b}\u{3099}.cbz"), b"zip").unwrap();
    // As Chromium writes: the file is empty, and its bytes come beside it.
    std::fs::write(t.disk("S/w.cbz"), b"").unwrap();
    std::fs::write(t.disk("S/w.cbz.crswap"), b"half").unwrap();
    std::fs::create_dir(t.disk("W")).unwrap();
    for rel in [
        "S/\u{304c}.cbz",
        "S/\u{304c}.CBZ",
        "S/w.cbz",
        "S/W.cbz",
        "w",
    ] {
        assert!(has(&[rel]).unwrap(), "{rel}");
        assert!(has(&["S/none.cbz", rel]).unwrap(), "{rel}");
    }
    assert!(!has(&["S/none.cbz", "W/v.cbz"]).unwrap());
    #[cfg(unix)]
    {
        // Links that lead out of the library, or nowhere.
        let out = t.tmp.path().join("elsewhere");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("l.cbz"), b"zip").unwrap();
        for (to, link) in [
            (out.join("l.cbz"), "S/l.cbz"),
            (out.join("none"), "S/m.cbz"),
            (out.clone(), "L"),
        ] {
            assert!(!has(&[link]).unwrap(), "{link}");
            std::os::unix::fs::symlink(to, t.disk(link)).unwrap();
            assert!(has(&[link]).unwrap(), "{link}");
        }
        assert!(has(&["L/l.cbz"]).unwrap());
    }
    let aside = t.tmp.path().join("aside");
    set_aside(&t.lib, &aside, false);
    assert!(has(&["S/v.cbz"]).is_err(), "nobody can say");
    put_back(&t.lib, &aside);
    assert!(has(&["S/v.cbz"]).unwrap());
}
