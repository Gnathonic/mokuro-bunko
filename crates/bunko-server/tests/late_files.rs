//! Nothing of a volume appears once its DELETE said that it is gone: whatever Bunko itself
//! writes beside an archive, it writes while it has the archive's write lock, and only when
//! the archive is still there. No record of the volume comes back either, and a new volume of
//! the same name gets nothing that was made of the deleted one. All that is the volume's goes
//! with it, and nothing that can be another's. A whole server, with the library on this disk
//! and on every kind of storage; no worker runs but the one a test starts.
//!
//! The library's store is wrapped ([`Gate`]): a DELETE comes at the very moment a file is
//! put in its place.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::generations::default_generation;
use bunko_core::{Config, Role};
use bunko_dav::DavHooks as _;
use bunko_db::UserStatus;
use bunko_library::service::{DebouncePolicy, MetadataService, NoHooks};
use bunko_library::store::{
    CachedEntryRow, CachedEntryWrite, CatalogSeriesRow, MetadataStore, SeriesFactsRow, StoreResult,
};
use bunko_remote::fake::FakeBackend;
use bunko_server::app::{ServeOptions, Services, assemble};
use bunko_server::library::DbMetadataStore;
use bunko_server::ocr::orphans::{SweepReport, sweep};
use bunko_server::ocr::types::{DavLocks, PathLocks};
use bunko_server::ocr::unusable::{self, At, Looks};
use bunko_server::thumbs::{MAX_DECODE_BYTES, MAX_SIDE, Thumbnails};
use bunko_store::{
    Caps, File, FoldedChild, Health, LibraryStore, LocalPath, LocalStore, Meta, OpenOptions,
    Published, ReadDir, Version, WatchGuard, WatchSink, WriteIntent, fs,
};
use http::Request;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";
const WAIT: Duration = Duration::from_secs(60);

// ---- the library's store ----------------------------------------------------------------

type Rule = Arc<dyn Fn(&str, &Path) -> io::Result<()> + Send + Sync>;

/// The library's own store. The rule is asked before each `publish`, `create`, `rename` (the
/// name the file gets), `remove` and `stat`, and told of each `removed` and `opened` file. What
/// it does not `really` remove stays after a yes.
struct Gate {
    inner: Arc<dyn LibraryStore>,
    rule: Mutex<Option<Rule>>,
}

impl Gate {
    fn ask(&self, op: &str, p: &Path) -> io::Result<()> {
        let rule = self.rule.lock().clone();
        rule.map_or(Ok(()), |rule| rule(op, p))
    }
}

impl LibraryStore for Gate {
    fn root(&self) -> &Path {
        self.inner.root()
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        self.ask("stat", p)?;
        self.inner.metadata(p)
    }
    fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
        self.inner.symlink_metadata(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
        self.inner.read_dir(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.canonicalize(p)
    }
    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        self.inner.read_link(p)
    }
    fn open(&self, p: &Path) -> io::Result<File> {
        let file = self.inner.open(p)?;
        self.ask("opened", p)?;
        Ok(file)
    }
    fn local_path(&self, p: &Path, v: Option<&Version>) -> io::Result<LocalPath> {
        self.inner.local_path(p, v)
    }
    fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
        self.ask("create", p)?;
        self.inner.open_with(p, o)
    }
    fn publish(&self, a: &Path, b: &Path, w: &WriteIntent) -> io::Result<Published> {
        self.ask("publish", b)?;
        self.inner.publish(a, b, w)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.ask("rename", b)?;
        self.inner.rename(a, b)
    }
    fn copy(&self, a: &Path, b: &Path) -> io::Result<u64> {
        self.inner.copy(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.ask("remove", p)?;
        if self.ask("really", p).is_ok() {
            self.inner.remove_file(p)?;
        }
        self.ask("removed", p)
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
    fn watch(&self, s: WatchSink) -> io::Result<WatchGuard> {
        self.inner.watch(s)
    }
    fn takes_name(&self, p: &Path) -> io::Result<()> {
        self.inner.takes_name(p)
    }
    fn still_there(&self, p: &Path) -> io::Result<()> {
        self.inner.still_there(p)
    }
    fn health(&self) -> Health {
        self.inner.health()
    }
    fn has_any(&self, paths: &[PathBuf]) -> io::Result<bool> {
        self.inner.has_any(paths)
    }
    fn remove_dir_with(&self, p: &Path, archives: &[PathBuf]) -> io::Result<()> {
        self.inner.remove_dir_with(p, archives)
    }
    fn look_again(&self) {
        self.inner.look_again()
    }
    fn moving(&self) -> HashMap<PathBuf, PathBuf> {
        self.inner.moving()
    }
    fn merge_busy(&self, p: &Path) -> bool {
        self.inner.merge_busy(p)
    }
    fn case_winner(&self, parent: &Path, fold: &str) -> Option<String> {
        self.inner.case_winner(parent, fold)
    }
    fn folded_child(&self, parent: &Path, fold: &str, top_reserved: bool) -> FoldedChild {
        self.inner.folded_child(parent, fold, top_reserved)
    }
}

// ---- the server -------------------------------------------------------------------------

/// Where the library is: on this disk (`None`), or on a storage of some kind.
type Place = (&'static str, Option<fn() -> FakeBackend>);

const OWN_DISK: Place = ("own disk", None);

fn everywhere() -> [Place; 8] {
    [
        OWN_DISK,
        ("drive_like", Some(FakeBackend::drive_like)),
        ("onedrive_like", Some(FakeBackend::onedrive_like)),
        ("mega_like", Some(FakeBackend::mega_like)),
        ("webdav_cas", Some(FakeBackend::webdav_cas)),
        ("webdav_plain", Some(FakeBackend::webdav_plain)),
        ("folder_like", Some(FakeBackend::folder_like)),
        ("folder_like_ci", Some(FakeBackend::folder_like_ci)),
    ]
}

/// A picture.
fn png(color: [u8; 3]) -> Vec<u8> {
    let mut png = io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(24, 32, image::Rgb(color))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

const ONE: [u8; 3] = [200, 100, 50];
const OTHER: [u8; 3] = [50, 100, 200];

/// The cover of a volume with this picture.
fn cover(color: [u8; 3]) -> Vec<u8> {
    bunko_thumb::make_thumbnail_limited(&png(color), MAX_DECODE_BYTES, MAX_SIDE).unwrap()
}

/// A `.cbz` with a picture for a cover, or without one.
fn cbz(picture: bool) -> Vec<u8> {
    cbz_of(picture.then(|| png(ONE)))
}

fn cbz_of(picture: Option<Vec<u8>>) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default();
    z.start_file("about.txt", options).unwrap();
    z.write_all(b"a volume").unwrap();
    if let Some(picture) = picture {
        z.start_file("001.png", options).unwrap();
        z.write_all(&picture).unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// A text of `V`, as an older Bunko wrote it under a number.
fn numbered_text() -> Vec<u8> {
    text_by_bunko("V")
}

fn text_by_bunko(volume: &str) -> Vec<u8> {
    let text = format!(r#"{{"volume":"{volume}","ocr_engine":{{"id":"hayai"}},"pages":[]}}"#);
    let mut v = bunko_layout::json::Value::parse(&text).unwrap();
    bunko_layout::seal::seal(&mut v).unwrap().into_bytes()
}

fn no_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.retry_base = Duration::from_millis(20);
}

struct Lib {
    what: &'static str,
    services: Services,
    app: Router,
    fake: Option<Arc<FakeBackend>>,
    gate: Arc<Gate>,
    _mounts: Vec<bunko_store::MountGuard>,
    _dir: tempfile::TempDir,
}

/// `f` on a thread that may block (a store does).
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    bunko_core::mem::spawn_blocking(f).await.unwrap()
}

impl Lib {
    /// A library with these files in the series `S`.
    async fn new((what, kind): Place, files: &[(&str, &[u8])]) -> Lib {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap().join("storage");
        let mut config = Config::default();
        config.storage.base_path = base.clone();
        config.ocr.autobench = false;
        config.catalog.enrich_community = false;
        let fake = kind.map(|kind| Arc::new(kind()));
        if let Some(fake) = &fake {
            for (name, bytes) in files {
                fake.reader_put(&format!("{ROOT}/S/{name}"), bytes);
            }
            bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(no_lease));
            config.storage.library.backend = LibraryBackend::GDrive;
        } else {
            std::fs::create_dir_all(base.join("library/S")).unwrap();
            for (name, bytes) in files {
                std::fs::write(base.join("library/S").join(name), bytes).unwrap();
            }
        }
        let opts = ServeOptions {
            bcrypt_cost: Some(4),
            ..ServeOptions::default()
        };
        let services = Services::new(config, None, &opts).unwrap();
        services
            .db
            .create_user("boss", "pass1234", Role::Admin, UserStatus::Active, "")
            .unwrap();
        if let Some(storage) = services.storage.clone() {
            // It is online once it has taken over what it found, too.
            let store = storage.fake_store().unwrap().clone();
            let steady = blocking(move || storage.wait_steady(WAIT)).await;
            assert!(steady, "{what}: the first sync finishes");
            let since = std::time::Instant::now();
            while !store.adopted() || store.health() != Health::Online {
                assert!(since.elapsed() < WAIT, "{what}: {:?}", store.health());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let library = services.core.layout.library();
        // Over the library's own store: of two at one place the later one is asked.
        let inner = bunko_store::store_for(&library)
            .unwrap_or_else(|| Arc::new(LocalStore::new(library.clone())));
        let gate = Arc::new(Gate {
            inner,
            rule: Mutex::default(),
        });
        let mut mounts = vec![bunko_store::mount(gate.clone())];
        if fake.is_none() {
            // A store of this disk is asked only while a remote one is mounted somewhere.
            mounts.push(bunko_store::mount(Arc::new(Elsewhere(LocalStore::new(
                base.join("elsewhere"),
            )))));
        }
        let app = assemble(&services, &opts);
        Lib {
            what,
            services,
            app,
            fake,
            gate,
            _mounts: mounts,
            _dir: dir,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.services.core.layout.library().join("S").join(name)
    }

    fn locks(&self) -> PathLocks {
        Arc::new(DavLocks(self.services.dav.write_locks().clone()))
    }

    /// A client's DELETE of the volume `name`; what it answers.
    fn delete(&self, name: &str) -> impl Future<Output = u16> + Send + 'static + use<> {
        self.request("DELETE", name, Vec::new())
    }

    fn request(
        &self,
        method: &str,
        name: &str,
        body: Vec<u8>,
    ) -> impl Future<Output = u16> + Send + 'static + use<> {
        self.request_to(method, name, "", body)
    }

    /// [`Self::request`], with `to` as the destination.
    fn request_to(
        &self,
        method: &str,
        name: &str,
        to: &str,
        body: Vec<u8>,
    ) -> impl Future<Output = u16> + Send + 'static + use<> {
        use base64::Engine as _;
        let login = base64::engine::general_purpose::STANDARD.encode("boss:pass1234");
        let request = Request::builder()
            .method(method)
            .uri(format!("/mokuro-reader/S/{name}"))
            .header("host", "localhost:8080")
            .header("destination", format!("/mokuro-reader/S/{to}"))
            .header("authorization", format!("Basic {login}"))
            .header("content-length", body.len())
            .body(Body::from(body))
            .unwrap();
        let app = self.app.clone();
        async move { app.oneshot(request).await.unwrap().status().as_u16() }
    }

    /// `work` runs, and when it comes to `op` on `file` a DELETE of `volume` comes too. The
    /// work goes on once that is answered, or has removed the archive. Until the work is over
    /// the storage does not remove the files `stuck`. What the DELETE answered.
    async fn delete_during<T: Send + 'static>(
        &self,
        (op, file): (&'static str, &'static str),
        volume: &'static str,
        stuck: &'static [&'static str],
        work: impl FnOnce() -> T + Send + 'static,
    ) -> (T, u16) {
        let runtime = tokio::runtime::Handle::current();
        // The answer to a write in progress comes at once.
        let locks = self.services.dav.write_locks().clone();
        locks.set_wait(Duration::ZERO);
        let (news, heard) = mpsc::channel::<Option<u16>>();
        let (news, heard) = (Mutex::new(news), Mutex::new(heard));
        let request = Mutex::new(Some(self.delete(volume)));
        let answer = Arc::new(Mutex::new(None));
        let theirs = answer.clone();
        let rule: Rule = Arc::new(move |now, p| {
            if now == "removed" && p.ends_with(volume) {
                let _ = news.lock().send(None);
            }
            if now == op
                && p.ends_with(file)
                && let Some(request) = request.lock().take()
            {
                let news = news.lock().clone();
                *theirs.lock() = Some(runtime.spawn(async move {
                    let status = request.await;
                    let _ = news.send(Some(status));
                    status
                }));
                let _ = heard.lock().recv_timeout(WAIT).expect("the DELETE is on");
            }
            match now == "remove" && stuck.iter().any(|s| p.ends_with(s)) {
                true => Err(bunko_store::unavailable("no answer")),
                false => Ok(()),
            }
        });
        *self.gate.rule.lock() = Some(rule);
        let done = blocking(work).await;
        let deleting = answer.lock().take();
        let deleting = deleting.unwrap_or_else(|| panic!("{}: no {op} of {file}", self.what));
        let status = deleting.await.unwrap();
        *self.gate.rule.lock() = None;
        locks.set_wait(WAIT);
        (done, status)
    }

    /// What there is in the series, sorted: in the library, and in the storage as well.
    async fn names(&self) -> Vec<String> {
        let dir = self.at("");
        let mut names = blocking(move || -> Vec<String> {
            let entries = fs::read_dir(dir).unwrap();
            entries
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .await;
        names.sort();
        if let Some(fake) = &self.fake {
            let store = self.services.storage.as_ref().unwrap();
            let store = store.fake_store().unwrap().clone();
            assert!(blocking(move || store.wait_outbox_idle(WAIT)).await);
            let series = fake.node_at(&format!("{ROOT}/S")).unwrap().pid;
            let mut stored = Vec::new();
            bunko_remote::Backend::list_dir(&**fake, &series, &mut |n| {
                stored.push(String::from_utf8(n.name_raw).unwrap());
            })
            .await
            .unwrap();
            stored.sort();
            assert_eq!(stored, names, "{}: the storage", self.what);
        }
        names
    }

    /// The DELETE that came during the work was refused; the next one takes everything.
    async fn deleted_only_after(&self, status: u16, volume: &str) {
        let left = self.names().await;
        assert_eq!(status, 423, "{}: {left:?}", self.what);
        assert_eq!(self.delete(volume).await, 204, "{}", self.what);
        assert_eq!(self.names().await, [""; 0], "{}", self.what);
    }

    fn sweep(&self, locks: PathLocks) -> impl FnOnce() -> SweepReport + Send + 'static {
        let (library, db) = (
            self.services.core.layout.library(),
            self.services.db.clone(),
        );
        let orphans = ["S/V_1.mokuro".to_string()];
        move || sweep(&library, Some(&db), &locks, &orphans, Duration::ZERO)
    }

    /// One pass of the cover worker.
    fn covers(&self, thumbs: &Arc<Thumbnails>) -> impl FnOnce() -> usize + Send + 'static {
        let (library, thumbs) = (self.services.core.layout.library(), thumbs.clone());
        move || thumbs.scan_once(&library, &CancellationToken::new())
    }
}

/// Another folder, as one elsewhere.
struct Elsewhere(LocalStore);

impl LibraryStore for Elsewhere {
    fn root(&self) -> &Path {
        self.0.root()
    }
    fn caps(&self) -> Caps {
        Caps {
            remote: true,
            ..self.0.caps()
        }
    }
    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        self.0.metadata(p)
    }
    fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
        self.0.symlink_metadata(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
        self.0.read_dir(p)
    }
    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        self.0.canonicalize(p)
    }
    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        self.0.read_link(p)
    }
    fn open(&self, p: &Path) -> io::Result<File> {
        self.0.open(p)
    }
    fn local_path(&self, p: &Path, v: Option<&Version>) -> io::Result<LocalPath> {
        self.0.local_path(p, v)
    }
    fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
        self.0.open_with(p, o)
    }
    fn publish(&self, a: &Path, b: &Path, w: &WriteIntent) -> io::Result<Published> {
        self.0.publish(a, b, w)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.0.rename(a, b)
    }
    fn copy(&self, a: &Path, b: &Path) -> io::Result<u64> {
        self.0.copy(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.0.remove_file(p)
    }
    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.0.remove_dir(p)
    }
    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        self.0.remove_dir_all(p)
    }
    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.0.create_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.0.create_dir_all(p)
    }
    fn watch(&self, s: WatchSink) -> io::Result<WatchGuard> {
        self.0.watch(s)
    }
}

/// What a client finishes meanwhile, once.
type Meanwhile = Mutex<Option<Box<dyn FnOnce() + Send>>>;

fn now(meanwhile: &Meanwhile) {
    let first = meanwhile.lock().take();
    if let Some(first) = first {
        first();
    }
}

/// The write locks, and what a client finishes right before one of them is given.
struct Before {
    locks: PathLocks,
    meanwhile: Meanwhile,
}

impl bunko_library::service::PathWriteLocks for Before {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        now(&self.meanwhile);
        self.locks.try_lock(path)
    }
}

/// The database, and what a client finishes right before a volume's entry is written.
struct Late {
    db: DbMetadataStore,
    meanwhile: Meanwhile,
}

impl MetadataStore for Late {
    fn series_facts(&self, key: &str) -> StoreResult<Option<SeriesFactsRow>> {
        self.db.series_facts(key)
    }
    fn put_series_facts(&self, row: &SeriesFactsRow) -> StoreResult<()> {
        self.db.put_series_facts(row)
    }
    fn cached_volume_entry(&self, key: &str) -> StoreResult<Option<CachedEntryRow>> {
        self.db.cached_volume_entry(key)
    }
    fn put_cached_volume_entry(
        &self,
        write: &CachedEntryWrite<'_>,
        stands: &dyn Fn() -> bool,
    ) -> StoreResult<()> {
        now(&self.meanwhile);
        self.db.put_cached_volume_entry(write, stands)
    }
    fn upsert_catalog_series(&self, row: &CatalogSeriesRow) -> StoreResult<()> {
        self.db.upsert_catalog_series(row)
    }
    fn prune_catalog_series(&self, keep: &std::collections::HashSet<String>) -> StoreResult<usize> {
        self.db.prune_catalog_series(keep)
    }
}

impl Lib {
    /// A client deletes `volume`, and uploads `again` under its name.
    fn deleted(&self, volume: &str, again: Option<Vec<u8>>) -> Box<dyn FnOnce() + Send> {
        let runtime = tokio::runtime::Handle::current();
        let gone = self.delete(volume);
        let put = again.map(|bytes| self.request("PUT", volume, bytes));
        Box::new(move || {
            assert_eq!(runtime.block_on(gone), 204);
            if let Some(put) = put {
                assert_eq!(runtime.block_on(put), 201);
            }
        })
    }

    /// A client renames `volume`.
    fn renamed(&self, volume: &str, to: &str) -> Box<dyn FnOnce() + Send> {
        let runtime = tokio::runtime::Handle::current();
        let moved = self.request_to("MOVE", volume, to, Vec::new());
        Box::new(move || assert_eq!(runtime.block_on(moved), 204))
    }

    /// The write locks; `V` is deleted before the first one is given, and `again` uploaded.
    fn deleted_before(&self, again: Option<Vec<u8>>) -> PathLocks {
        self.before(self.deleted("V.cbz", again))
    }

    /// The write locks; `meanwhile` comes before the first one is given.
    fn before(&self, meanwhile: Box<dyn FnOnce() + Send>) -> PathLocks {
        Arc::new(Before {
            locks: self.locks(),
            meanwhile: Mutex::new(Some(meanwhile)),
        })
    }

    /// `meanwhile` comes once the library is asked for `file` by each of `ops`, in turn.
    fn once(&self, ops: &'static [&str], file: &'static str, meanwhile: Box<dyn FnOnce() + Send>) {
        let (step, meanwhile) = (Mutex::new(ops.iter()), Mutex::new(Some(meanwhile)));
        *self.gate.rule.lock() = Some(Arc::new(move |op, p| {
            let last = {
                let mut step = step.lock();
                let next = step.as_slice().first();
                if !p.ends_with(file) || next != Some(&op) {
                    return Ok(());
                }
                step.next();
                step.as_slice().is_empty()
            };
            if last {
                now(&meanwhile);
            }
            Ok(())
        }));
    }

    async fn read(&self, name: &str) -> Option<Vec<u8>> {
        let path = self.at(name);
        blocking(move || fs::read(path).ok()).await
    }

    /// The cover worker of a connected library makes one of `V`, sooner or later.
    async fn gets_a_cover(&self) {
        let stop = CancellationToken::new();
        let library = self.services.core.layout.library();
        let worker = self.services.thumbs.spawn_remote(library, stop.clone());
        let since = std::time::Instant::now();
        while self.read("V.webp").await.is_none() {
            assert!(since.elapsed() < WAIT, "{}: no cover", self.what);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop.cancel();
        worker.await.unwrap();
    }

    /// One pass of the metadata of the series.
    async fn compiles(&self, store: Late) {
        let service = MetadataService::new(
            self.services.core.layout.library(),
            Arc::new(store),
            Arc::new(NoHooks),
            self.locks(),
            DebouncePolicy::default(),
        );
        blocking(move || service.recompile_series("S").unwrap()).await;
    }

    /// The volumes of the series that Bunko has a record of.
    fn known(&self) -> Vec<String> {
        let known = self.services.db.known_volumes("S").unwrap();
        known.into_iter().map(|(volume, _)| volume).collect()
    }

    /// Bunko knows these volumes, which are not there now.
    fn knows(&self, volumes: &[&str]) {
        for volume in volumes {
            let volume = format!("S/{volume}");
            let db = &self.services.db;
            db.record_volume_upload(&volume, "alice").unwrap();
        }
    }

    /// Nobody can say from now on which volumes there are.
    fn forgets_what_it_knows(&self) {
        let db = &self.services.db;
        db.with_writer_connection(|c| c.execute_batch("DROP TABLE volume_uploads"))
            .unwrap();
    }
}

// ---- the writers ------------------------------------------------------------------------

/// The sweep that gives a numbered text its volume's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_numbered_text_gets_no_name_of_a_volume_that_is_deleted() {
    for place in everywhere() {
        let files = [
            ("V.cbz", &cbz(true)[..]),
            ("V_1.mokuro", &numbered_text()[..]),
        ];
        let lib = Lib::new(place, &files).await;
        let sweep = lib.sweep(lib.locks());
        let (report, status) = lib
            .delete_during(("publish", "V.mokuro"), "V.cbz", &[], sweep)
            .await;
        assert_eq!((report.moved, report.failed), (1, 0), "{}", lib.what);
        lib.deleted_only_after(status, "V.cbz").await;

        // Deleted right before: there is no volume to take the name of.
        let lib = Lib::new(place, &files).await;
        let report = blocking(lib.sweep(lib.deleted_before(None))).await;
        assert_eq!((report.moved, report.failed), (0, 0), "{}", lib.what);
        assert!(!lib.names().await.contains(&"V.mokuro".into()));

        // Renamed right before: the text is of no volume that is there.
        let lib = Lib::new(place, &files).await;
        let report = blocking(lib.sweep(lib.before(lib.renamed("V.cbz", "W.cbz")))).await;
        assert_eq!(report, SweepReport::default(), "{}", lib.what);
        assert_eq!(lib.names().await, ["V_1.mokuro", "W.cbz"], "{}", lib.what);
    }
}

/// A text that a client sends under the numbered name while the sweep reads the one before it
/// stays as it was sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_sent_while_the_sweep_reads_the_one_before_it_stays() {
    for place in everywhere() {
        let lib = Lib::with(place, &["V.cbz", "V_1.mokuro"]).await;
        let (runtime, sent) = (tokio::runtime::Handle::current(), text_by_bunko("another"));
        let put = lib.request("PUT", "V_1.mokuro", sent.clone());
        let replaced = move || assert_eq!(runtime.block_on(put), 204);
        let report = blocking(lib.sweep(lib.before(Box::new(replaced)))).await;
        assert_eq!((report.moved, report.failed), (0, 1), "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V_1.mokuro"], "{}", lib.what);
        let stays = lib.read("V_1.mokuro").await;
        assert_eq!(stays, Some(sent), "{}", lib.what);
    }
}

/// While a client writes the archive the sweep leaves the text, for the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_numbered_text_waits_while_its_archive_is_written() {
    for place in everywhere() {
        let files = [
            ("V.cbz", &cbz(true)[..]),
            ("V_1.mokuro", &numbered_text()[..]),
        ];
        let lib = Lib::new(place, &files).await;
        let client = lib.locks().try_lock(&lib.at("V.cbz")).unwrap();
        let report = blocking(lib.sweep(lib.locks())).await;
        assert_eq!((report.moved, report.failed), (0, 1), "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V_1.mokuro"], "{}", lib.what);
        drop(client);
        let report = blocking(lib.sweep(lib.locks())).await;
        assert_eq!((report.moved, report.failed), (1, 0), "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V.mokuro"], "{}", lib.what);
    }
}

/// A new cover, on a storage that does not take it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_cover_is_left_of_a_volume_deleted_while_it_is_made() {
    for place in everywhere() {
        let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
        let covers = lib.covers(&lib.services.thumbs);
        let (made, status) = lib
            .delete_during(("publish", "V.webp"), "V.cbz", &["V.webp"], covers)
            .await;
        lib.deleted_only_after(status, "V.cbz").await;
        assert_eq!(made, 1, "{}", lib.what);
    }
}

/// The marker of a volume without a picture, which only a library on this disk has. Nor does
/// a volume uploaded under the name of the deleted one get it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_marker_is_left_of_a_volume_deleted_while_it_is_read() {
    let files = [("V.cbz", &cbz(false)[..])];
    let lib = Lib::new(OWN_DISK, &files).await;
    let covers = lib.covers(&lib.services.thumbs);
    let (_, status) = lib
        .delete_during(("create", "V.nocover"), "V.cbz", &[], covers)
        .await;
    assert_eq!(lib.names().await, ["V.cbz", "V.nocover"]);
    lib.deleted_only_after(status, "V.cbz").await;

    for again in [false, true] {
        let lib = Lib::new(OWN_DISK, &files).await;
        // The lock is asked for first when the volume is not read yet, then for the marker.
        let thumbs = Arc::new(Thumbnails::default());
        let deleted = lib.deleted_before(again.then(|| cbz(true)));
        thumbs.set_locks(Arc::new(OnceRead {
            locks: deleted,
            free: lib.locks(),
            read: AtomicBool::new(false),
        }));
        assert_eq!(blocking(lib.covers(&thumbs)).await, 0);
        let left: &[&str] = if again { &["V.cbz"] } else { &[] };
        assert_eq!(lib.names().await, left, "uploaded again: {again}");
        // The new one gets its cover.
        assert_eq!(blocking(lib.covers(&thumbs)).await, usize::from(again));
    }
}

/// A volume uploaded under the name of the deleted one gets its own cover, not the one that
/// was being made of the deleted one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_volume_gets_no_cover_of_the_deleted_one() {
    for place in everywhere() {
        let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
        let thumbs = Arc::new(Thumbnails::default());
        thumbs.set_locks(Arc::new(OnceRead {
            locks: lib.deleted_before(Some(cbz_of(Some(png(OTHER))))),
            free: lib.locks(),
            read: AtomicBool::new(false),
        }));
        assert_eq!(blocking(lib.covers(&thumbs)).await, 0, "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz"], "{}", lib.what);
        assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
        let made = lib.read("V.webp").await;
        assert!(made == Some(cover(OTHER)), "{}: whose cover?", lib.what);
    }
}

/// Nor does "its picture is damaged" hold for it, which is remembered until the volume changes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_volume_gets_its_cover_when_the_deleted_one_was_damaged() {
    let damaged = cbz_of(Some(b"no picture".to_vec()));
    // Read on after the DELETE, as only a disk does.
    let lib = Lib::new(OWN_DISK, &[("V.cbz", &damaged)]).await;
    let thumbs = lib.services.thumbs.clone();
    let replaced = lib.deleted("V.cbz", Some(cbz(true)));
    lib.once(&["opened"], "V.cbz", replaced);
    assert_eq!(blocking(lib.covers(&thumbs)).await, 0);
    assert_eq!(lib.names().await, ["V.cbz"]);
    assert_eq!(blocking(lib.covers(&thumbs)).await, 1);
}

/// Nor does "has no cover" hold for it, which a connected library keeps in a list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_volume_gets_its_cover_when_the_deleted_one_had_none() {
    // All at once: the worker takes a rest before it looks again.
    let places = everywhere();
    let looks = places[1..].iter().map(|place| async move {
        let lib = Lib::new(*place, &[("V.cbz", &cbz(false))]).await;
        let replaced = lib.deleted("V.cbz", Some(cbz(true)));
        lib.once(&["opened", "stat"], "V.cbz", replaced);
        lib.gets_a_cover().await;
    });
    futures_util::future::join_all(looks).await;
}

/// A volume that has another date all at once gets its cover all the same: a storage changes
/// one without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_that_looks_like_another_one_gets_its_cover_later() {
    let place = ("drive_like", Some(FakeBackend::drive_like as fn() -> _));
    let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
    let (fake, archive) = (lib.fake.clone().unwrap(), lib.at("V.cbz"));
    let store = lib.services.storage.as_ref().unwrap().fake_store().unwrap();
    let store = store.clone();
    let dated = move || {
        let date = || fs::metadata(&archive).unwrap().modified().unwrap();
        let (before, since) = (date(), std::time::Instant::now());
        let node = fake.node_at(&format!("{ROOT}/S/V.cbz")).unwrap();
        fake.set_times(&node.pid, node.created_ms, node.base_mtime_ms + 60_000);
        store.feed().poll_now();
        while date() == before {
            assert!(since.elapsed() < WAIT, "the library shows the date");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    lib.once(&["opened"], "V.cbz", Box::new(dated));
    lib.gets_a_cover().await;
}

/// The locks as `locks` gives them, but the first time one of an archive is asked for: the
/// cover worker looks then whether anybody writes the volume, before it reads that.
struct OnceRead {
    locks: PathLocks,
    free: PathLocks,
    read: AtomicBool,
}

impl bunko_library::service::PathWriteLocks for OnceRead {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        let archive = path.extension().is_some_and(|e| e == "cbz");
        match archive && !self.read.swap(true, Ordering::SeqCst) {
            true => self.free.try_lock(path),
            false => self.locks.try_lock(path),
        }
    }
}

/// A cover that goes along with its renamed volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cover_does_not_follow_a_renamed_volume_that_is_deleted() {
    // A rename in the storage itself, which no request's locks cover: not on this disk.
    for place in &everywhere()[1..] {
        // The DELETE comes before the cover's turn, or while the cover is moved.
        for during in [false, true] {
            let lib = Lib::new(*place, &[("V.cbz", &cbz(true))]).await;
            let thumbs = lib.services.thumbs.clone();
            assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
            let (from, to) = (lib.at("V.cbz"), lib.at("W.cbz"));
            let (f, t) = (from.clone(), to.clone());
            blocking(move || fs::rename(f, t).unwrap()).await;
            let follow = move || {
                let told = thumbs.clone();
                std::thread::Builder::new()
                    .name(bunko_remote::store::EVENTS_THREAD.into())
                    .spawn(move || told.archive_moved(&from, &to))
                    .unwrap()
                    .join()
                    .unwrap();
                thumbs.flush_follow_ups();
            };
            if during {
                let gate = ("rename", "W.webp");
                let ((), status) = lib.delete_during(gate, "W.cbz", &["W.webp"], follow).await;
                assert_eq!(lib.names().await, ["W.cbz", "W.webp"], "{}", lib.what);
                lib.deleted_only_after(status, "W.cbz").await;
            } else {
                assert_eq!(lib.delete("W.cbz").await, 204, "{}", lib.what);
                blocking(follow).await;
                assert_eq!(lib.names().await, [""; 0], "{}", lib.what);
            }
        }
    }
}

/// Nor does it follow to another volume, uploaded under the new name of the deleted one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cover_does_not_follow_to_a_new_volume_of_that_name() {
    for place in &everywhere()[1..] {
        let lib = Lib::new(*place, &[("V.cbz", &cbz(true))]).await;
        let locks = Arc::new(Before {
            locks: lib.locks(),
            meanwhile: Mutex::default(),
        });
        let thumbs = Arc::new(Thumbnails::default());
        thumbs.set_locks(locks.clone());
        assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
        let (from, to) = (lib.at("V.cbz"), lib.at("W.cbz"));
        let told = thumbs.clone();
        // Told of the rename at once; the cover's turn comes when W is another one.
        *locks.meanwhile.lock() = Some(lib.deleted("W.cbz", Some(cbz_of(Some(png(OTHER))))));
        blocking(move || {
            fs::rename(&from, &to).unwrap();
            let events =
                std::thread::Builder::new().name(bunko_remote::store::EVENTS_THREAD.into());
            let events = events.spawn(move || told.archive_moved(&from, &to));
            events.unwrap().join().unwrap();
        })
        .await;
        let follow = thumbs.clone();
        blocking(move || follow.flush_follow_ups()).await;
        assert_eq!(lib.names().await, ["W.cbz"], "{}", lib.what);
        assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
        let made = lib.read("W.webp").await;
        assert!(made == Some(cover(OTHER)), "{}: whose cover?", lib.what);
    }
}

/// A volume that is moved over another one before its own cover is made does not keep the cover
/// that Bunko made of that one. A cover from a client stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_moved_over_another_gets_its_own_cover() {
    for place in everywhere() {
        let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
        let thumbs = lib.services.thumbs.clone();
        assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
        let replace = async |color| {
            let volume = cbz_of(Some(png(color)));
            assert_eq!(lib.request("PUT", "W.cbz", volume).await, 201);
            let moved = lib.request_to("MOVE", "W.cbz", "V.cbz", Vec::new());
            assert_eq!(moved.await, 204, "{}", lib.what);
        };
        replace(OTHER).await;
        assert_eq!(blocking(lib.covers(&thumbs)).await, 1, "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V.webp"], "{}", lib.what);
        let made = lib.read("V.webp").await;
        assert!(made == Some(cover(OTHER)), "{}: whose cover?", lib.what);

        let theirs = b"the client's".to_vec();
        let put = lib.request("PUT", "V.webp", theirs.clone());
        assert_eq!(put.await, 204, "{}", lib.what);
        replace(ONE).await;
        assert_eq!(blocking(lib.covers(&thumbs)).await, 0, "{}", lib.what);
        assert_eq!(lib.read("V.webp").await, Some(theirs), "{}", lib.what);
    }
}

/// A volume that is renamed and gets its old name back keeps its cover, which the client moves
/// first each time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_that_gets_its_name_back_keeps_its_cover() {
    for place in everywhere() {
        let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
        let covers = lib.covers(&lib.services.thumbs);
        assert_eq!(blocking(covers).await, 1, "{}", lib.what);
        for (from, to) in [("V", "W"), ("W", "V")] {
            for file in ["webp", "cbz"] {
                let (from, to) = (format!("{from}.{file}"), format!("{to}.{file}"));
                let moved = lib.request_to("MOVE", &from, &to, Vec::new());
                assert_eq!(moved.await, 204, "{}", lib.what);
            }
        }
        assert_eq!(lib.names().await, ["V.cbz", "V.webp"], "{}", lib.what);
    }
}

/// A damaged text of Bunko's own, on a disk that does not let it go: it gets its name back.
/// Only a library on this disk has its texts removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_damaged_text_does_not_come_back_after_its_volume() {
    let lib = Lib::new(
        OWN_DISK,
        &[("V.cbz", &cbz(true)), ("V.mokuro", b"{\"pages\":[")],
    )
    .await;
    let row = bunko_db::OcrSidecar {
        sidecar_path: "S/V.mokuro".into(),
        volume_key: "S/V.cbz".into(),
        generation_id: "g-1".into(),
        ..Default::default()
    };
    lib.services.db.record_ocr_sidecar(&row).unwrap();
    let (library, db) = (lib.services.core.layout.library(), lib.services.db.clone());
    let locks = lib.locks();
    let looks = move || {
        let at = At {
            library: &library,
            db: Some(&db),
            locks: &locks,
            rows: &[default_generation("g-1")],
            changed: &|_| (),
            ocr: &|| true,
            check: &unusable::read,
        };
        let mut looks = Looks::default();
        for _ in 0..unusable::TRIES {
            assert_eq!(looks.look(&at, false), 0);
        }
    };
    const AWAY: &str = "V.mokuro.unreadable";
    let ((), status) = lib
        .delete_during(("remove", AWAY), "V.cbz", &[AWAY], looks)
        .await;
    assert_eq!(lib.names().await, ["V.cbz", "V.mokuro"]);
    lib.deleted_only_after(status, "V.cbz").await;
}

// ---- the records ------------------------------------------------------------------------

const ID: &str = "00000000-0000-4000-8000-000000000001";

/// A text of `V` with an id.
fn text() -> Vec<u8> {
    format!(
        r#"{{"version":"0.2.1","title":"S","title_uuid":"t","volume":"V","volume_uuid":"{ID}","pages":[]}}"#
    )
    .into_bytes()
}

/// The metadata pass keeps nothing of a volume that is deleted while it is read, and a new
/// volume of that name does not get its id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_record_is_left_of_a_volume_deleted_while_it_is_read() {
    for place in everywhere() {
        for again in [None, Some(cbz_of(Some(png(OTHER))))] {
            let files = [("V.cbz", &cbz(true)[..]), ("V.mokuro", &text()[..])];
            let lib = Lib::new(place, &files).await;
            let replaced = again.is_some();
            let store = Late {
                db: DbMetadataStore::new(lib.services.db.clone()),
                meanwhile: Mutex::new(Some(lib.deleted("V.cbz", again))),
            };
            lib.compiles(store).await;
            let id = lib.services.db.remembered_volume_uuid("S/V.cbz").unwrap();
            assert_eq!(id, None, "{}, again: {replaced}", lib.what);
            let known: &[&str] = if replaced { &["S/V.cbz"] } else { &[] };
            assert_eq!(lib.known(), known, "{}", lib.what);
            // With a record of a volume that is not there, the series would stay.
            assert_eq!(lib.delete("").await, 204, "{}", lib.what);
        }
    }
}

/// A network share lists a deleted file until nobody reads it any more. By whoever read it before
/// nothing is written beside such an archive then, nor recorded of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_comes_to_a_deleted_volume_that_is_listed_still() {
    for (work, picture) in [
        ("cover", true),
        ("marker", false),
        ("entry", true),
        ("id", true),
    ] {
        let files = [("V.cbz", &cbz(picture)[..]), ("V.mokuro", &text()[..])];
        let lib = Lib::new(OWN_DISK, &files).await;
        let deleted = Mutex::new(Some(lib.deleted("V.cbz", None)));
        // Read by somebody else, too.
        let read = if work == "id" { "V.mokuro" } else { "V.cbz" };
        let gone = AtomicBool::new(false);
        let (meanwhile, late) = match work {
            "entry" => (Mutex::default(), deleted),
            _ => (deleted, Mutex::default()),
        };
        *lib.gate.rule.lock() = Some(Arc::new(move |op, p| match op {
            "really" if p.ends_with(read) => {
                gone.store(true, Ordering::SeqCst);
                Err(io::ErrorKind::ResourceBusy.into())
            }
            "opened" if p.ends_with(read) => {
                if gone.load(Ordering::SeqCst) {
                    return Err(io::ErrorKind::NotFound.into());
                }
                now(&meanwhile);
                Ok(())
            }
            _ => Ok(()),
        }));
        match work {
            "entry" => {
                let db = DbMetadataStore::new(lib.services.db.clone());
                lib.compiles(Late {
                    db,
                    meanwhile: late,
                })
                .await;
            }
            "id" => drop(lib.delete("V.mokuro").await),
            _ => assert_eq!(blocking(lib.covers(&lib.services.thumbs)).await, 0),
        }
        let mut left = lib.names().await;
        // That is the series'.
        left.retain(|name| name != "series.json");
        assert_eq!(left, [read], "{work}");
        assert_eq!(lib.known(), [""; 0], "{work}");
    }
}

/// A client's DELETE of the text remembers the volume's id, for the next text. Not when the
/// volume is deleted or renamed while the text is read for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_id_is_left_of_a_volume_deleted_while_its_text_is() {
    for place in everywhere() {
        let files = [("V.cbz", &cbz(true)[..]), ("V.mokuro", &text()[..])];
        let lib = Lib::new(place, &files).await;
        lib.once(&["opened"], "V.mokuro", lib.deleted("V.cbz", None));
        lib.delete("V.mokuro").await;
        assert_eq!(lib.known(), [""; 0], "{}", lib.what);
        assert_eq!(lib.names().await, [""; 0], "{}", lib.what);

        let lib = Lib::new(place, &files).await;
        lib.once(&["opened"], "V.mokuro", lib.renamed("V.cbz", "W.cbz"));
        assert_eq!(lib.delete("V.mokuro").await, 204, "{}", lib.what);
        assert_eq!(lib.known(), [""; 0], "{}", lib.what);
        assert_eq!(lib.names().await, ["W.cbz"], "{}", lib.what);

        // It is remembered while the volume stays.
        let lib = Lib::new(place, &files).await;
        assert_eq!(lib.delete("V.mokuro").await, 204, "{}", lib.what);
        let id = lib.services.db.remembered_volume_uuid("S/V.cbz").unwrap();
        assert_eq!(id.as_deref(), Some(ID), "{}", lib.what);
    }
}

// ---- what goes along ---------------------------------------------------------------------

impl Lib {
    /// A library with the files `names`: the archives have a picture, and what has a number is
    /// a text that Bunko wrote for `V`.
    async fn with(place: Place, names: &[&str]) -> Lib {
        let (archive, numbered) = (cbz(true), numbered_text());
        let bytes = |name: &str| match (name.ends_with(".cbz"), name.contains('_')) {
            (true, _) => &archive[..],
            (_, true) => &numbered,
            _ => b"{}",
        };
        let files: Vec<_> = names.iter().map(|name| (*name, bytes(name))).collect();
        Lib::new(place, &files).await
    }
}

/// `V.digital.mokuro` is a layer of `V`, or the text of `V.digital`. It goes with `V`, but not
/// while Bunko knows that other volume and the library does not list it: its disk can be away.
/// So are the shared corrections. What rule 2 never gives to `V` stays in any case.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_leaves_the_text_of_one_that_is_away() {
    let of_either = [
        "V.curated.mokuro",
        "V.digital.mokuro",
        "V.digital.mokuro.gz",
        "V.edit.mokuro",
    ];
    let never = ["V.digital.edit.mokuro", "V.digital.webp"];
    let mut names = vec!["V.cbz", "V.mokuro", "V.webp", "V.hayai.mokuro"];
    names.extend(of_either.iter().chain(&never));
    for place in everywhere() {
        for away in [&["V.curated.cbz", "V.digital.cbz", "v.EDIT.cbz"][..], &[]] {
            let lib = Lib::with(place, &names).await;
            lib.knows(away);
            assert_eq!(lib.delete("V.cbz").await, 204, "{}", lib.what);
            let mut left = never.to_vec();
            left.extend(of_either.iter().filter(|_| !away.is_empty()));
            left.sort();
            assert_eq!(lib.names().await, left, "{}, away: {away:?}", lib.what);
            assert_eq!(lib.known().len(), away.len(), "{}", lib.what);
        }
    }
}

/// The same for every request that takes a volume or its files away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_request_takes_the_text_of_a_volume_that_is_away() {
    // The request, what there is before, the volume that Bunko knows, what is left.
    let cases = [
        // Replaced by a copy.
        [
            "COPY W.cbz V.cbz",
            "V.cbz V.digital.mokuro V.hayai.mokuro V_1.mokuro W.cbz",
            "V.digital.cbz",
            "V.cbz V.digital.mokuro W.cbz",
        ],
        // The corrections beside a volume go along with its new name.
        [
            "MOVE V.cbz W.cbz",
            "V.cbz V.edit.mokuro V.mokuro",
            "V.edit.cbz",
            "V.edit.mokuro V.mokuro W.cbz",
        ],
        [
            "MOVE V.cbz W.cbz",
            "V.cbz V.edit.mokuro V.mokuro",
            "",
            "V.mokuro W.cbz W.edit.mokuro",
        ],
        // The other way round: the corrections of the volume with the shorter name.
        [
            "DELETE V.edit.cbz ",
            "V.edit.cbz V.edit.mokuro V.edit.webp",
            "V.cbz",
            "V.edit.mokuro",
        ],
        [
            "DELETE V.edit.cbz ",
            "V.edit.cbz V.edit.mokuro V.edit.webp",
            "",
            "",
        ],
    ];
    for place in everywhere() {
        for [request, before, away, left] in cases {
            let names: Vec<&str> = before.split(' ').collect();
            let lib = Lib::with(place, &names).await;
            if !away.is_empty() {
                lib.knows(&[away]);
            }
            let [method, name, to] = request.split(' ').collect::<Vec<_>>()[..] else {
                panic!("{request}");
            };
            let what = format!("{}: {request}, away: {away}", lib.what);
            let answer = lib.request_to(method, name, to, Vec::new()).await;
            assert_eq!(answer, 204, "{what}");
            assert_eq!(lib.names().await.join(" "), left, "{what}");
        }
    }
}

/// When nobody can say what Bunko knows, a text that can be another volume's stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_stays_when_nobody_can_say_whose_it_is() {
    for place in [OWN_DISK, everywhere()[1]] {
        let names = ["V.cbz", "V.mokuro", "V.digital.mokuro", "V_1.mokuro"];
        let lib = Lib::with(place, &names).await;
        lib.forgets_what_it_knows();
        let report = blocking(lib.sweep(lib.locks())).await;
        assert_eq!((report.removed, report.left), (0, 1), "{}", lib.what);
        assert_eq!(lib.delete("V.cbz").await, 204, "{}", lib.what);
        let left = ["V.digital.mokuro", "V_1.mokuro"];
        assert_eq!(lib.names().await, left, "{}", lib.what);
        // Nor can they say then that a volume which is not there was deleted.
        assert_eq!(lib.delete("V.cbz").await, 503, "{}", lib.what);
        assert_eq!(lib.names().await, left, "{}", lib.what);
    }
}

/// A text that an older Bunko wrote for `V` under a number goes with it, as it would get the
/// volume's name. One that is not provably so stays, and so does the text of a volume with that
/// name: one that is there, or that Bunko knows and the library does not list now. What is
/// numbered after another volume is that one's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_goes_with_the_text_numbered_after_it() {
    let (archive, of_v, of_w) = (cbz(true), numbered_text(), text_by_bunko("W"));
    for place in everywhere() {
        let files = [
            ("V.cbz", &archive[..]),
            ("V.mokuro", b"{}"),
            ("V.fast_2.mokuro", &of_v),
            ("V_1.mokuro", &of_v),
            ("V_2.cbz", &archive),
            ("V_2.mokuro", &of_v),
            ("V_3.mokuro", &of_v),
            ("V_4.mokuro", b"{}"),
            ("V_5.mokuro", &of_w),
            ("W.cbz", &archive),
            ("W_1.mokuro", &of_w),
        ];
        let lib = Lib::new(place, &files).await;
        lib.knows(&["V_3.cbz"]);
        assert_eq!(lib.delete("V.cbz").await, 204, "{}", lib.what);
        let left = [
            "V_2.cbz",
            "V_2.mokuro",
            "V_3.mokuro",
            "V_4.mokuro",
            "V_5.mokuro",
            "W.cbz",
            "W_1.mokuro",
        ];
        assert_eq!(lib.names().await, left, "{}", lib.what);
    }
}

/// Nor does one of two that differ in letter case only go: what becomes of them is for an admin
/// to say.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn numbered_texts_that_differ_in_letter_case_only_stay() {
    for place in [OWN_DISK, everywhere()[1]] {
        let names = ["V.cbz", "V_1.mokuro", "v_1.mokuro"];
        let lib = Lib::with(place, &names).await;
        if lib.names().await != names {
            eprintln!("skipped: this disk has one file for both names");
            continue;
        }
        assert_eq!(lib.delete("V.cbz").await, 204, "{}", lib.what);
        assert_eq!(lib.names().await, names[1..], "{}", lib.what);
    }
}

/// Nor does the sweep give a numbered text to `V` while Bunko knows a volume of its name that
/// the library does not list now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_numbered_text_stays_while_a_volume_of_its_name_is_away() {
    for place in everywhere() {
        let lib = Lib::with(place, &["V.cbz", "V_1.mokuro"]).await;
        lib.knows(&["V_1.cbz"]);
        let report = blocking(lib.sweep(lib.locks())).await;
        assert_eq!((report.moved, report.left), (0, 1), "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V_1.mokuro"], "{}", lib.what);
        lib.services.db.forget_volume_upload("S/V_1.cbz").unwrap();
        let report = blocking(lib.sweep(lib.locks())).await;
        assert_eq!((report.moved, report.left), (1, 0), "{}", lib.what);
        assert_eq!(lib.names().await, ["V.cbz", "V.mokuro"], "{}", lib.what);
    }
}

/// A numbered text is read before anything is locked or goes, also when its archive went before
/// it. One that a client replaces meanwhile is not the volume's any more, and when the storage
/// does not give it now, nobody is told that the volume was deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_numbered_text_goes_only_as_it_was_read() {
    let there = ["V.cbz", "V_1.mokuro", "W.cbz"];
    let each = |place| [(place, &there[..]), (place, &there[1..])];
    for (place, names) in everywhere().into_iter().flat_map(each) {
        let lib = Lib::with(place, names).await;
        let runtime = tokio::runtime::Handle::current();
        let put = lib.request("PUT", "V_1.mokuro", text());
        let replaced = move || assert_eq!(runtime.block_on(put), 204);
        lib.once(&["opened"], "V_1.mokuro", Box::new(replaced));
        let what = format!("{}: {names:?}", lib.what);
        assert_eq!(lib.delete("V.cbz").await, 204, "{what}");
        assert_eq!(lib.names().await, ["V_1.mokuro", "W.cbz"], "{what}");

        // Nor while a client writes it.
        let lib = Lib::with(place, names).await;
        let locks = lib.services.dav.write_locks().clone();
        locks.set_wait(Duration::ZERO);
        let client = lib.locks().try_lock(&lib.at("V_1.mokuro")).unwrap();
        assert_eq!(lib.delete("V.cbz").await, 423, "{what}");
        assert_eq!(lib.names().await, names, "{what}");
        drop(client);

        let lib = Lib::with(place, names).await;
        *lib.gate.rule.lock() = Some(Arc::new(|op, p| {
            match op == "opened" && p.ends_with("V_1.mokuro") {
                true => Err(bunko_store::unavailable("no answer")),
                false => Ok(()),
            }
        }));
        assert_eq!(lib.delete("V.cbz").await, 503, "{what}");
        assert_eq!(lib.names().await, names, "{what}");
        *lib.gate.rule.lock() = None;
        assert_eq!(lib.delete("V.cbz").await, 204, "{what}");
        assert_eq!(lib.names().await, ["W.cbz"], "{what}");
    }
}

/// Nor is it read again once a DELETE that had to wait for another write has the locks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_numbered_text_is_read_once_before_the_locks() {
    let there = ["V.cbz", "V_1.mokuro", "W.cbz"];
    let each = |place| [(place, &there[..]), (place, &there[1..])];
    for (place, names) in everywhere().into_iter().flat_map(each) {
        let lib = Lib::with(place, names).await;
        let what = format!("{}: {names:?}", lib.what);
        let client = lib.locks().try_lock(&lib.at("V.cbz")).unwrap();
        let read = Arc::new(AtomicUsize::new(0));
        let counts = read.clone();
        *lib.gate.rule.lock() = Some(Arc::new(move |op, p| {
            let now = op == "opened" && p.ends_with("V_1.mokuro");
            counts.fetch_add(usize::from(now), Ordering::SeqCst);
            Ok(())
        }));
        let deleting = tokio::spawn(lib.delete("V.cbz"));
        let begun = async {
            while read.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let begun = tokio::time::timeout(WAIT, begun).await;
        begun.expect("the DELETE reads the text");
        // It asks for the locks now, and waits.
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(client);
        assert_eq!(deleting.await.unwrap(), 204, "{what}");
        assert_eq!(read.load(Ordering::SeqCst), 1, "{what}");
        assert_eq!(lib.names().await, ["W.cbz"], "{what}");
    }
}

/// Of a volume whose archive went, one file stayed: its DELETE takes that along, whatever kind it
/// is. What can be a file of a volume that is there, or that Bunko knows and the library does not
/// list now, stays, and is no error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_left_of_a_volume_goes_and_what_can_be_anothers_stays() {
    // The volume, what stayed of it, and the volume whose file that can be, too.
    let kinds = [
        ("A", ".mokuro", ""),
        ("B", ".mokuro.gz", ""),
        ("C", ".webp", ""),
        ("D", ".nocover", ""),
        ("E", ".hayai.mokuro", ""),
        ("F", ".x.mokuro", ".x.cbz"),
        ("G", ".x.mokuro.gz", ".x.cbz"),
        ("H", ".curated.mokuro", ".curated.cbz"),
        ("I", ".edit.mokuro", ".edit.cbz"),
        ("J", "_1.mokuro", "_1.cbz"),
        ("K", ".x_1.mokuro", ".x_1.cbz"),
    ];
    let archive = cbz(true);
    let volumes = kinds.map(|(v, ..)| format!("{v}.cbz"));
    let left = kinds.map(|(v, file, other)| (format!("{v}{file}"), text_by_bunko(v), other));
    let others = kinds.iter().flat_map(|(v, _, other)| {
        let names = [".x.cbz", "_1.cbz", *other].into_iter();
        names
            .filter(|name| !name.is_empty())
            .map(move |name| format!("{v}{name}"))
    });
    let others: BTreeSet<String> = others.collect();
    for place in everywhere() {
        for neighbours in ["listed", "known", "unknown"] {
            let mut stays = vec![("W.cbz", &archive[..])];
            if neighbours == "listed" {
                stays.extend(others.iter().map(|name| (&name[..], &archive[..])));
            }
            let mut goes = Vec::new();
            for (file, text, other) in &left {
                match other.is_empty() || neighbours == "unknown" {
                    true => goes.push((&file[..], &text[..])),
                    false => stays.push((file, text)),
                }
            }
            let lib = Lib::new(place, &[&stays[..], &goes].concat()).await;
            let what = format!("{}, neighbours: {neighbours}", lib.what);
            if neighbours != "unknown" {
                let known = volumes.iter().chain(&others).map(|name| &name[..]);
                lib.knows(&known.collect::<Vec<_>>());
            }
            let known = lib.known();
            for volume in &volumes {
                assert_eq!(lib.delete(volume).await, 204, "{what}: {volume}");
            }
            let mut stays: Vec<_> = stays.into_iter().map(|(name, _)| name).collect();
            stays.sort();
            assert_eq!(lib.names().await, stays, "{what}");
            // Bunko did not see any of them go.
            assert_eq!(lib.known(), known, "{what}");
        }
    }
}

/// `V` and `V.x` are both away: a text named after `V.x` goes with that one alone, in whatever
/// spelling somebody asks for it. While Bunko knows only `V` it can be a layer of that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_that_is_left_goes_with_the_volume_of_its_name() {
    for place in everywhere() {
        let left = ["V.x.mokuro", "W.cbz"];
        let lib = Lib::with(place, &left).await;
        lib.knows(&["V.cbz"]);
        assert_eq!(lib.delete("V.x.cbz").await, 204, "{}", lib.what);
        assert_eq!(lib.names().await, left, "{}", lib.what);
        lib.knows(&["V.x.cbz"]);
        assert_eq!(lib.delete("V.cbz").await, 204, "{}", lib.what);
        assert_eq!(lib.names().await, left, "{}", lib.what);
        assert_eq!(lib.delete("v.X.cbz").await, 204, "{}", lib.what);
        assert_eq!(lib.names().await, ["W.cbz"], "{}", lib.what);
    }
}

/// A renamed volume is known by its new name only, whatever spelling of the old one there is a
/// record of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renamed_volume_is_not_known_by_its_old_name() {
    for place in everywhere() {
        for to in ["W.cbz", "v.cbz"] {
            let lib = Lib::new(place, &[("V.cbz", &cbz(true))]).await;
            lib.knows(&["V.cbz", "V.CBZ"]);
            let db = &lib.services.db;
            db.record_volume_upload("s/V.cbz", "bob").unwrap();
            let answer = lib.request_to("MOVE", "V.cbz", to, Vec::new()).await;
            assert_eq!(answer, 204, "{}, {to}", lib.what);
            assert_eq!(lib.known(), [format!("S/{to}")], "{}", lib.what);
            assert_eq!(db.known_volumes("s").unwrap(), [], "{}, {to}", lib.what);
        }
    }
}
