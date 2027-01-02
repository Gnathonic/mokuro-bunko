//! Series folder owners (0.8) on a cloud library (the Drive-like `FakeBackend`): a
//! record is the series', so a case merge keeps it; it follows a folder moved in the
//! cloud and goes when the folder is deleted there; two MKCOLs at once make one owner.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_remote::fake::FakeBackend;
use bunko_remote::{CloudHooks, RemoteStore, RemoteStoreConfig, SubmissionResult};
use bunko_server::app::{ServeOptions, Services, assemble};
use bunko_server::storage::ServerCloudHooks;
use bunko_store::MountGuard;
use http::Request;
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";

fn tune(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    // Long enough for the test to seed the records before the first merge pass.
    c.quiet = Duration::from_millis(1500);
    c.merge_interval = Duration::from_millis(50);
    // A removal in the cloud is applied once its tombstone grace (two polls) is over.
    c.poll_active = Duration::from_millis(100);
    c.poll_idle = Duration::from_millis(100);
}

struct Env {
    _dir: tempfile::TempDir,
    services: Services,
    app: Router,
}

async fn env(fake: Arc<FakeBackend>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(tune));
    let mut config = Config::default();
    config.storage.base_path = base;
    config.storage.library.backend = LibraryBackend::GDrive;
    config.catalog.enrich_community = false;
    config.ocr.autobench = false;
    let opts = ServeOptions::default();
    let services = Services::new(config, None, &opts).unwrap();
    for name in ["alice", "bob"] {
        services
            .db
            .create_user(name, "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
    }
    let app = assemble(&services, &opts);
    Env {
        _dir: dir,
        services,
        app,
    }
}

impl Env {
    fn owner(&self, folder: &str) -> Option<String> {
        self.services.db.series_folder_owner(folder).unwrap()
    }

    fn library(&self) -> PathBuf {
        self.services.core.layout.library()
    }

    /// Have the store read the cloud's changes now.
    fn poll(&self) {
        let storage = self.services.storage.as_ref().expect("a cloud library");
        storage
            .fake_store()
            .expect("the fake store")
            .feed()
            .poll_now();
    }

    async fn mkcol(&self, user: &str, path: &str) -> u16 {
        send(&self.app, "MKCOL", user, path).await
    }
}

async fn send(app: &Router, method: &str, user: &str, path: &str) -> u16 {
    use base64::Engine;
    let auth = base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"));
    let req = Request::builder()
        .method(method)
        .uri(path.replace(' ', "%20"))
        .header("host", "localhost:8080")
        .header("authorization", format!("Basic {auth}"))
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status().as_u16()
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(30);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_follows_its_series_in_the_cloud() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Kingdom/Vol 1.cbz"), b"one");
    fake.reader_put(&format!("{ROOT}/kingdom/Vol 2.cbz"), b"two");
    let e = env(fake.clone()).await;
    e.services
        .db
        .record_series_folder_owner("Kingdom", "alice")
        .unwrap();
    // The case merge joins `kingdom/` into `Kingdom/`: one series, one record.
    let f = fake.clone();
    eventually("the case merge", || {
        f.node_at(&format!("{ROOT}/kingdom")).is_none()
    })
    .await;
    assert_eq!(e.owner("Kingdom").as_deref(), Some("alice"));

    // Renamed in the cloud: the record moves with it.
    fake.reader_rename(
        &format!("{ROOT}/Kingdom"),
        &format!("{ROOT}/Kingdom (2006)"),
    );
    e.poll();
    eventually("the rename's record", || {
        e.owner("Kingdom (2006)").as_deref() == Some("alice")
    })
    .await;
    assert_eq!(e.owner("Kingdom"), None);

    // Deleted in the cloud: forgotten.
    // A removal is applied once its tombstone grace is over.
    fake.reader_delete(&format!("{ROOT}/Kingdom (2006)"));
    eventually("the delete's record", || {
        e.poll();
        e.owner("Kingdom (2006)").is_none()
    })
    .await;
}

/// A folder renamed in the cloud to the name of a series with volumes that are not listed
/// joins it: a series without an owner stays without one, in any spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_folder_renamed_to_a_series_that_is_away_does_not_bring_its_owner() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/His/Vol 1.cbz"), b"one");
    let e = env(fake.clone()).await;
    let db = &e.services.db;
    db.record_series_folder_owner("His", "bob").unwrap();
    db.record_volume_upload("SHARED/Vol 7.cbz", "alice")
        .unwrap();
    eventually("the library", || {
        bunko_store::fs::exists(e.library().join("His/Vol 1.cbz"))
    })
    .await;
    fake.reader_rename(&format!("{ROOT}/His"), &format!("{ROOT}/Shared"));
    e.poll();
    eventually("the rename's record", || e.owner("His").is_none()).await;
    assert!(bunko_store::fs::exists(
        e.library().join("Shared/Vol 1.cbz")
    ));
    assert_eq!(e.owner("Shared"), None);
}

/// Volumes that are deleted in the cloud go with their uploaders, in every spelling that one was
/// recorded under. A volume that is still there keeps all of its records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_deleted_in_the_cloud_go_with_every_spelling() {
    let fake = Arc::new(FakeBackend::drive_like());
    for n in 1..=3 {
        fake.reader_put(&format!("{ROOT}/mine/vol {n}.cbz"), b"one");
    }
    let e = env(fake.clone()).await;
    let db = &e.services.db;
    for n in 1..=3 {
        db.record_volume_upload(&format!("Mine/Vol {n}.cbz"), "alice")
            .unwrap();
        db.record_volume_upload(&format!("mine/vol {n}.cbz"), "bob")
            .unwrap();
    }
    eventually("the library", || {
        bunko_store::fs::exists(e.library().join("mine/vol 3.cbz"))
    })
    .await;
    for n in 1..=2 {
        fake.reader_delete(&format!("{ROOT}/mine/vol {n}.cbz"));
    }
    eventually("the records", || {
        e.poll();
        ["alice", "bob"]
            .iter()
            .all(|user| db.volume_uploads_by(user).unwrap().len() < 2)
    })
    .await;
    assert_eq!(db.volume_uploads_by("alice").unwrap(), ["Mine/Vol 3.cbz"]);
    assert_eq!(db.volume_uploads_by("bob").unwrap(), ["mine/vol 3.cbz"]);
}

/// A volume or a series that is renamed in the cloud goes on under the new name alone: its
/// uploader goes along, and nothing stays under another spelling of the old name. A volume that
/// is only away keeps its records.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_volume_renamed_in_the_cloud_leaves_nothing_under_another_spelling() {
    for (from, to, volume) in [
        ("mine/vol 1.cbz", "mine/vol 2.cbz", "mine/vol 2.cbz"),
        ("mine/vol 1.cbz", "mine/VOL 1.cbz", "mine/VOL 1.cbz"),
        ("mine", "new", "new/vol 1.cbz"),
        ("mine", "MINE", "MINE/vol 1.cbz"),
    ] {
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_put(&format!("{ROOT}/mine/vol 1.cbz"), b"one");
        let e = env(fake.clone()).await;
        let db = &e.services.db;
        for (volume, user) in [
            ("Mine/Vol 1.cbz", "alice"),
            ("mine/vol 1.cbz", "bob"),
            ("Mine/Vol 9.cbz", "alice"),
        ] {
            db.record_volume_upload(volume, user).unwrap();
        }
        eventually("the library", || {
            bunko_store::fs::exists(e.library().join("mine/vol 1.cbz"))
        })
        .await;
        fake.reader_rename(&format!("{ROOT}/{from}"), &format!("{ROOT}/{to}"));
        e.poll();
        eventually("the rename's record", || {
            db.volume_uploads_by("bob").unwrap() == [volume]
                && db.volume_uploads_by("alice").unwrap() == ["Mine/Vol 9.cbz"]
        })
        .await;
    }
}

/// The cloud index's create is a lookup and then a make: two MKCOLs of one folder at
/// once still create it once, for one owner.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_mkcols_at_once_make_one_owner() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Other/Vol 1.cbz"), b"one");
    let e = env(fake.clone()).await;
    let storage = e.services.storage.clone().expect("a cloud library");
    let steady =
        bunko_core::mem::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
            .await
            .unwrap();
    assert!(steady);
    let (a, b) = tokio::join!(
        e.mkcol("alice", "/mokuro-reader/Race"),
        e.mkcol("bob", "/mokuro-reader/Race")
    );
    assert!([a, b].contains(&201), "{a} {b}");
    let owner = e.owner("Race").expect("an owner");
    let winner = if a == 201 && b != 201 {
        "alice"
    } else if b == 201 && a != 201 {
        "bob"
    } else {
        owner.as_str()
    };
    assert_eq!(owner, winner);
    let folders: Vec<String> = bunko_store::fs::read_dir(e.library())
        .unwrap()
        .flatten()
        .map(|d| d.file_name().to_string_lossy().into_owned())
        .filter(|n| n == "Race")
        .collect();
    assert_eq!(folders.len(), 1, "{folders:?}");
}

/// Startup adoption reads a cloud library through its store (F5): once the store is in
/// sync, a folder of one uploader becomes its, a mixed one stays shared, and adoption is
/// recorded as done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_library_is_adopted_once_in_sync() {
    let fake = Arc::new(FakeBackend::drive_like());
    for rel in [
        "Solo/Vol 1.cbz",
        "Solo/Vol 2.cbz",
        "Solo/Vol 1.mokuro",
        "Mixed/Vol 1.cbz",
        "Mixed/Vol 2.cbz",
        "Untracked/Vol 1.cbz",
        "Untracked/Vol 2.cbz",
    ] {
        fake.reader_put(&format!("{ROOT}/{rel}"), b"x");
    }
    let e = env(fake.clone()).await;
    let db = e.services.db.clone();
    // A database from before 0.8: tracked uploads, adoption pending.
    db.with_writer_connection(|c| c.execute("DELETE FROM series_folder_adoption", []))
        .unwrap();
    for (rel, user) in [
        ("Solo/Vol 1.cbz", "alice"),
        ("Solo/Vol 2.cbz", "alice"),
        ("Mixed/Vol 1.cbz", "alice"),
        ("Mixed/Vol 2.cbz", "bob"),
        ("Untracked/Vol 1.cbz", "alice"),
    ] {
        db.record_volume_upload(rel, user).unwrap();
    }
    let storage = e.services.storage.clone().expect("a cloud library");
    let steady =
        bunko_core::mem::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
            .await
            .unwrap();
    assert!(steady);
    let stop = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        bunko_server::library::adopt_series_folder_owners_until_done(
            db.clone(),
            e.library(),
            Duration::from_millis(50),
            stop.clone(),
        ),
    )
    .await
    .expect("adopted");
    assert!(!db.series_folder_adoption_pending().unwrap());
    assert_eq!(e.owner("Solo").as_deref(), Some("alice"));
    assert_eq!(e.owner("Mixed"), None);
    assert_eq!(e.owner("Untracked"), None);
}

// ---- two spellings of one name, while the hooks wait -----------------------------------------

/// A library in the cloud whose changes wait for the server's hooks, as while a server starts.
struct Held {
    _dir: tempfile::TempDir,
    /// That folder as the WebDAV side spells it, so that the store is mounted where that looks.
    base: PathBuf,
    services: Services,
    fake: Arc<FakeBackend>,
    store: Option<(Arc<RemoteStore<FakeBackend>>, MountGuard)>,
    quiet: Duration,
}

impl Held {
    /// `files` are in the cloud, each `(path, uploader)` with all that Bunko can know of it
    /// (no uploader: it knows nothing).
    fn new(files: &[(&str, &str)], quiet: Duration) -> Held {
        Held::on(FakeBackend::drive_like(), files, quiet)
    }

    fn on(fake: FakeBackend, files: &[(&str, &str)], quiet: Duration) -> Held {
        let dir = tempfile::tempdir().unwrap();
        let base = bunko_store::fs::canonicalize(dir.path()).unwrap();
        let mut config = Config::default();
        config.storage.base_path = base.join("storage");
        config.catalog.enrich_community = false;
        config.ocr.autobench = false;
        let services = Services::new(config, None, &ServeOptions::default()).unwrap();
        let mut held = Held {
            _dir: dir,
            base,
            services,
            fake: Arc::new(fake),
            store: None,
            quiet,
        };
        let db = &held.services.db;
        for (volume, user) in files {
            held.fake
                .reader_put(&format!("{ROOT}/{volume}"), volume.as_bytes());
            if user.is_empty() {
                continue;
            }
            db.record_volume_upload(volume, user).unwrap();
            db.remember_volume_uuid(volume, &format!("the id of {volume}"))
                .unwrap();
            held.correct(user, volume);
        }
        held.start();
        for (volume, _) in files {
            held.look(volume, true);
        }
        held
    }

    /// The store runs, and nobody hears of its changes yet.
    fn start(&mut self) {
        let library = self.services.core.layout.library();
        let mut c = RemoteStoreConfig::new(library, self.base.join("cloud"), ROOT);
        tune(&mut c);
        c.case_merge = false;
        c.quiet = self.quiet;
        let store = RemoteStore::open_shared(c, self.fake.clone()).unwrap();
        let mount = bunko_store::mount(store.clone());
        self.store = Some((store, mount));
    }

    fn corrections(&self, user: &str) -> PathBuf {
        self.services.core.layout.users().join(user).join("edits")
    }

    fn correct(&self, user: &str, volume: &str) {
        let stem = volume.strip_suffix(".cbz").unwrap();
        let correction = self.corrections(user).join(format!("{stem}.edit.mokuro"));
        bunko_store::fs::create_dir_all(correction.parent().unwrap()).unwrap();
        bunko_store::fs::write(correction, b"{}").unwrap();
    }

    /// Has `user` a correction of `volume`, in this very spelling? On some disks another one
    /// leads there too, so the folders are listed.
    fn corrected(&self, user: &str, volume: &str) -> bool {
        let stem = volume.strip_suffix(".cbz").unwrap();
        let correction = PathBuf::from(format!("{stem}.edit.mokuro"));
        let mut dir = self.corrections(user);
        correction.iter().all(|name| {
            let entries = bunko_store::fs::read_dir(&dir).into_iter().flatten();
            dir.push(name);
            entries.flatten().any(|e| e.file_name() == name)
        })
    }

    fn index(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.base.join("cloud/index.sqlite")).unwrap()
    }

    /// Bunko sees that `rel` is listed, or that it is not, and has queued what that means.
    fn look(&self, rel: &str, listed: bool) {
        let path = self.services.core.layout.library().join(rel);
        let index = self.index();
        let queued = |sql: &str| {
            index
                .query_row(sql, [], |r| r.get::<_, i64>(0))
                .unwrap_or(1)
        };
        let until = Instant::now() + Duration::from_secs(30);
        while bunko_store::fs::exists(&path) != listed
            || (self.quiet < Duration::from_secs(60)
                && queued("SELECT COUNT(*) FROM tombstone WHERE applied = 0") > 0)
            || queued("SELECT COUNT(*) FROM feed_hook") > 0
        {
            assert!(Instant::now() < until, "timed out waiting for {rel}");
            self.store.as_ref().unwrap().0.feed().poll_now();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn delete(&self, rel: &str) {
        self.fake.reader_delete(&format!("{ROOT}/{rel}"));
        self.look(rel, false);
    }

    fn rename(&self, from: &str, to: &str) {
        self.fake
            .reader_rename(&format!("{ROOT}/{from}"), &format!("{ROOT}/{to}"));
        self.look(to, true);
    }

    /// Bunko is stopped and starts again, and still has to tell of the `changes`: `None` is a
    /// delete.
    fn restart(&mut self, changes: &[(&str, Option<&str>)], is_dir: bool) {
        self.store = None;
        for (from, to) in changes {
            let kind = to.map_or("removed", |_| "moved");
            let row = rusqlite::params![kind, from, to.unwrap_or_default(), is_dir];
            let queue = "INSERT INTO feed_hook(kind, a, b, is_dir) VALUES (?1, ?2, ?3, ?4)";
            assert_eq!(self.index().execute(queue, row).unwrap(), 1);
        }
        self.start();
        changes
            .iter()
            .filter_map(|(_, to)| *to)
            .for_each(|to| self.look(to, true));
    }

    /// The server is there: it hears of everything that waited, and `before` it hears of a
    /// move.
    fn install(&self, before: impl Fn() + Send + Sync + 'static) {
        let s = &self.services;
        let server = ServerCloudHooks::new(
            s.core.layout.library(),
            s.dav_hooks.clone(),
            s.library.clone(),
            s.db.clone(),
        );
        let server = server.with_overlays(s.dav.overlays());
        let hooks = Told {
            before: Box::new(before),
            server,
        };
        self.store.as_ref().unwrap().0.set_hooks(Arc::new(hooks));
    }

    /// What is wrong when all that Bunko knows of `user`'s volume `was` belongs to `now`
    /// (`None`: it knows nothing any more).
    fn wrong(&self, user: &str, was: &str, now: Option<&str>) -> Vec<String> {
        let db = &self.services.db;
        let uploads = db.volume_uploads_by(user).unwrap();
        let ids = db.volumes_with_uuid(&format!("the id of {was}")).unwrap();
        let corrections: Vec<String> = [Some(was), now]
            .into_iter()
            .flatten()
            .filter(|rel| self.corrected(user, rel))
            .map(str::to_string)
            .collect();
        [
            ("upload", uploads),
            ("id", ids),
            ("correction", corrections),
        ]
        .into_iter()
        .filter(|(_, at)| *at != Vec::from_iter(now))
        .map(|(what, at)| format!("{user}'s {was}, the {what}: {at:?}, not {now:?}"))
        .collect()
    }
}

/// The server's hooks, with something `before` each move.
struct Told {
    before: Box<dyn Fn() + Send + Sync>,
    server: ServerCloudHooks,
}

impl CloudHooks for Told {
    fn moved(&self, from: &Path, to: &Path, is_dir: bool) {
        (self.before)();
        self.server.moved(from, to, is_dir);
    }
    fn removed(&self, path: &Path, is_dir: bool) {
        self.server.removed(path, is_dir);
    }
    fn all_removed(&self, gone: &[(PathBuf, bool)]) {
        self.server.all_removed(gone);
    }
    fn unlisted(&self, path: &Path, is_dir: bool) {
        self.server.unlisted(path, is_dir);
    }
    fn sidecar_overwritten(&self, path: &Path) {
        self.server.sidecar_overwritten(path);
    }
    fn series_submission(&self, dir: &Path, bytes: &[u8]) -> SubmissionResult {
        self.server.series_submission(dir, bytes)
    }
    fn ocr_discarded(&self, path: &Path) {
        self.server.ocr_discarded(path);
    }
}

const SHORT: Duration = Duration::from_millis(100);

/// Two volumes, or series, whose names differ in letter case only: one is deleted in the cloud
/// and the other renamed, or both are renamed. What Bunko knows follows each, whichever came
/// first and whenever Bunko hears of it.
fn each_keeps_what_is_known_of_it(restart: bool) {
    let mut wrong = Vec::new();
    for ([hers, his, her_new, his_new], below) in [
        (["S/V 1.cbz", "S/v 1.cbz", "S/Hers.cbz", "S/His.cbz"], ""),
        (["Two", "two", "Hers", "His"], "/V 1.cbz"),
    ] {
        let volume = |name: &str| format!("{name}{below}");
        // Whose hers is (nobody knows it, or she does), and what happens: `None` is deleted.
        for (she, changes) in [
            ("alice", [(hers, None), (his, Some(his_new))]),
            ("alice", [(hers, None), (his, Some(hers))]),
            ("alice", [(his, Some(his_new)), (hers, None)]),
            ("alice", [(hers, Some(her_new)), (his, Some(his_new))]),
            ("alice", [(his, Some(his_new)), (hers, Some(her_new))]),
            ("alice", [(hers, Some(her_new)), (his, Some(hers))]),
            ("", [(hers, Some(her_new)), (his, Some(his_new))]),
            ("", [(his, Some(his_new)), (hers, Some(her_new))]),
        ] {
            let mut h = Held::new(&[(&volume(hers), she), (&volume(his), "bob")], SHORT);
            for (from, to) in changes {
                match to {
                    Some(to) => h.rename(from, to),
                    None => h.delete(from),
                }
            }
            if restart {
                h.restart(&changes, !below.is_empty());
            }
            h.install(|| ());
            for (from, to) in changes {
                let user = if from == his { "bob" } else { she };
                if !user.is_empty() {
                    let found = h.wrong(user, &volume(from), to.map(volume).as_deref());
                    wrong.extend(found.iter().map(|w| format!("{changes:?}: {w}")));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_volume_renamed_in_the_cloud_keeps_what_is_known_of_it_whatever_its_twin_does() {
    each_keeps_what_is_known_of_it(false);
}

/// The same when Bunko was stopped before it had told everybody, and hears of it at its start.
#[test]
fn a_volume_renamed_in_the_cloud_keeps_what_is_known_of_it_over_a_restart() {
    each_keeps_what_is_known_of_it(true);
}

/// A series is renamed in the cloud, and one of its volumes is recorded in another spelling: that
/// record goes along.
#[test]
fn a_record_in_another_spelling_goes_along_when_the_series_is_renamed_in_the_cloud() {
    let h = Held::new(&[("mine/vol 1.cbz", "")], SHORT);
    let db = &h.services.db;
    db.record_volume_upload("mine/Vol 1.cbz", "alice").unwrap();
    h.install(|| ());
    h.rename("mine", "Hers");
    assert_eq!(db.volume_uploads_by("alice").unwrap(), ["Hers/vol 1.cbz"]);
}

/// The owner of a series that is renamed in the cloud keeps it, when another spelling of it was
/// deleted before.
#[test]
fn a_series_renamed_in_the_cloud_keeps_its_owner_when_its_twin_was_deleted() {
    for new in ["His", "Two"] {
        let h = Held::new(&[("Two/V 1.cbz", "bob"), ("two/V 1.cbz", "bob")], SHORT);
        let db = &h.services.db;
        db.record_series_folder_owner("two", "bob").unwrap();
        h.delete("Two");
        h.rename("two", new);
        h.install(|| ());
        let owner = |name| db.series_folder_owner(name).unwrap();
        assert_eq!(owner(new).as_deref(), Some("bob"), "{new}");
        if new == "His" {
            assert_eq!(owner("Two"), None);
        }
    }
}

/// A volume is deleted through Bunko while its twin was renamed and Bunko has not heard of it
/// yet, or hears of it at this moment, or while the twin is out of the library for a while: what
/// is known of that one stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_leaves_what_is_known_of_a_twin_that_is_being_renamed() {
    let volumes = [("S/V 1.cbz", "alice"), ("S/v 1.cbz", "bob")];
    let day = Duration::from_secs(24 * 3600);
    for (what, quiet) in [("not heard", SHORT), ("hears", SHORT), ("is out", day)] {
        let h = Held::new(&volumes, quiet);
        let (begun, begins) = mpsc::channel();
        let (go, goes) = mpsc::channel::<()>();
        let goes = Mutex::new(goes);
        match what {
            "not heard" => h.rename("S/v 1.cbz", "S/His.cbz"),
            "hears" => {
                h.install(move || {
                    begun.send(()).unwrap();
                    let _ = goes.lock().unwrap().recv_timeout(Duration::from_secs(30));
                });
                h.fake
                    .reader_rename(&format!("{ROOT}/S/v 1.cbz"), &format!("{ROOT}/S/His.cbz"));
                begins.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            _ => {
                h.install(|| ());
                h.fake
                    .reader_rename(&format!("{ROOT}/S/v 1.cbz"), "elsewhere.cbz");
                h.look("S/v 1.cbz", false);
            }
        }
        let db = &h.services.db;
        db.create_user("alice", "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
        let app = assemble(&h.services, &ServeOptions::default());
        let deleted = send(&app, "DELETE", "alice", "/mokuro-reader/S/V 1.cbz").await;
        assert_eq!(deleted, 204, "{what}");
        match what {
            "not heard" => h.install(|| ()),
            "hears" => go.send(()).unwrap(),
            _ => {
                h.fake
                    .reader_rename("elsewhere.cbz", &format!("{ROOT}/S/His.cbz"));
            }
        }
        h.look("S/His.cbz", true);
        let bobs = h.wrong("bob", "S/v 1.cbz", Some("S/His.cbz"));
        assert_eq!(bobs, [""; 0], "{what}");
        assert_eq!(h.wrong("alice", "S/V 1.cbz", None), [""; 0], "{what}");
    }
}

/// A volume, or its series, gets another letter case in the cloud, and is deleted through Bunko
/// before that has heard of it: nothing is known of it afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_takes_what_is_known_under_the_name_it_had_before() {
    for (from, to, deleted, volume) in [
        ("s/V 1.cbz", "s/v 1.cbz", "s/v 1.cbz", "s/v 1.cbz"),
        ("s", "S", "S/V 1.cbz", "S/V 1.cbz"),
        ("s", "S", "S", "S/V 1.cbz"),
    ] {
        let what = format!("{from} -> {to}, delete {deleted}");
        let h = Held::new(&[("s/V 1.cbz", "alice"), ("T/V 1.cbz", "")], SHORT);
        let db = &h.services.db;
        db.create_user("alice", "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
        db.record_series_folder_owner("s", "alice").unwrap();
        h.rename(from, to);
        let app = assemble(&h.services, &ServeOptions::default());
        let answer = send(
            &app,
            "DELETE",
            "alice",
            &format!("/mokuro-reader/{deleted}"),
        )
        .await;
        assert_eq!(answer, 204, "{what}");
        h.install(|| ());
        assert_eq!(h.wrong("alice", "s/V 1.cbz", None), [""; 0], "{what}");
        assert_eq!(h.wrong("alice", volume, None), [""; 0], "{what}");
        let owner = (deleted != "S").then(|| "alice".to_string());
        assert_eq!(db.series_folder_owner("S").unwrap(), owner, "{what}");
    }
}

// ---- a library whose ids are paths -----------------------------------------------------------

type Make = fn() -> FakeBackend;
const BY_PATH: [(&str, Make); 2] = [
    ("a folder", FakeBackend::folder_like),
    ("WebDAV", FakeBackend::webdav_plain),
];

/// What somebody removed by hand is forgotten, whoever's it was, while the rest of the library
/// shows that its place is there: another series of that name inherits nothing. Otherwise its
/// disk can be away: nothing is touched, and all is as before once the files are back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_removed_by_hand_is_forgotten_while_the_rest_is_there() {
    let four = [
        "S/V 1.cbz",
        "S/V 2.cbz",
        "T/V 1.cbz",
        "U/V 1.cbz",
        "W/V 1.cbz",
    ];
    let (four, one) = (&four[..], &four[..2]);
    // The library, what is removed from it, and whether that is forgotten.
    let cases: [(&[&str], &[&str], bool); 7] = [
        (four, &["S"], true),
        (four, &["S/V 1.cbz"], true),
        (one, &["S/V 1.cbz"], true),
        (four, &["S", "T", "U", "W"], false),
        (four, &["S", "T", "U"], false),
        (one, &["S"], false),
        (one, &["S/V 1.cbz", "S/V 2.cbz"], false),
    ];
    for ((name, mk), (volumes, removed, gone)) in BY_PATH
        .into_iter()
        .flat_map(|kind| cases.map(|case| (kind, case)))
    {
        let what = format!("{name}: {removed:?} of {volumes:?}");
        let files: Vec<_> = volumes.iter().map(|volume| (*volume, "alice")).collect();
        let h = Held::on(mk(), &files, SHORT);
        let db = &h.services.db;
        db.create_user("bob", "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
        let series = |volume: &str| volume.split('/').next().unwrap().to_string();
        let text = |volume: &str| volume.replace(".cbz", ".mokuro");
        for volume in volumes {
            h.correct("bob", volume);
            db.record_ocr_sidecar(&bunko_db::OcrSidecar {
                sidecar_path: text(volume),
                volume_key: volume.to_string(),
                ..Default::default()
            })
            .unwrap();
            db.record_series_folder_owner(&series(volume), "alice")
                .unwrap();
        }
        // The uploader, the id, the OCR record and two accounts' corrections.
        let known = |when: &str, owner_after: Option<&str>| {
            for volume in volumes {
                let goes = |rel: &str| gone && removed.contains(&rel);
                let (series, what) = (series(volume), format!("{what}, {when}: {volume}"));
                let knows = [
                    db.get_volume_owner_exact(volume).unwrap().is_some(),
                    db.remembered_volume_uuid(volume).unwrap().is_some(),
                    db.get_ocr_sidecar(&text(volume)).unwrap().is_some(),
                    h.corrected("alice", volume),
                    h.corrected("bob", volume),
                ];
                assert_eq!(knows, [!goes(volume) && !goes(&series); 5], "{what}");
                let owner = if goes(&series) {
                    owner_after
                } else {
                    Some("alice")
                };
                assert_eq!(
                    db.series_folder_owner(&series).unwrap().as_deref(),
                    owner,
                    "{what}"
                );
            }
        };
        for rel in removed {
            h.fake.reader_delete(&format!("{ROOT}/{rel}"));
        }
        for rel in removed {
            h.look(rel, false);
        }
        h.install(|| ());
        known("removed", None);

        if gone && removed.contains(&"S") {
            let app = assemble(&h.services, &ServeOptions::default());
            assert_eq!(
                send(&app, "MKCOL", "bob", "/mokuro-reader/S").await,
                201,
                "{what}"
            );
        }
        for volume in volumes {
            if h.fake.node_at(&format!("{ROOT}/{volume}")).is_none() {
                h.fake
                    .reader_put(&format!("{ROOT}/{volume}"), volume.as_bytes());
            }
            h.look(volume, true);
        }
        known("there again", Some("bob"));
    }
}

/// What is there again before its removal is heard of (Bunko stopped in between) keeps all
/// that is known of it.
#[test]
fn what_is_back_before_its_removal_is_heard_of_keeps_what_is_known_of_it() {
    for (name, mk) in BY_PATH {
        let h = Held::on(mk(), &[("S/V 1.cbz", "alice")], SHORT);
        h.fake.reader_delete(&format!("{ROOT}/S"));
        h.look("S", false);
        h.fake
            .reader_put(&format!("{ROOT}/S/V 1.cbz"), b"S/V 1.cbz");
        h.look("S/V 1.cbz", true);
        h.install(|| ());
        let owner = h.services.db.get_volume_owner_exact("S/V 1.cbz").unwrap();
        assert!(owner.is_some(), "{name}: the uploader");
        assert!(h.corrected("alice", "S/V 1.cbz"), "{name}: the correction");
    }
}

/// A series or a volume that is renamed by hand keeps all that is known of it.
#[test]
fn what_is_renamed_by_hand_keeps_what_is_known_of_it() {
    for (name, mk) in BY_PATH {
        for (from, to, volume) in [
            ("S", "Hers", "Hers/V 1.cbz"),
            ("S/V 1.cbz", "S/Hers.cbz", "S/Hers.cbz"),
        ] {
            let h = Held::on(mk(), &[("S/V 1.cbz", "alice"), ("T/V 1.cbz", "bob")], SHORT);
            h.rename(from, to);
            h.install(|| ());
            let wrong = h.wrong("alice", "S/V 1.cbz", Some(volume));
            assert_eq!(wrong, [""; 0], "{name}: {from}");
        }
    }
}
