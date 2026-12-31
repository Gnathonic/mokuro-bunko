//! `cloud_e2e` on a local folder library (`storage.library.backend: folder`) over a
//! real directory instead of the in-memory `FakeBackend`: the folder is kept exactly
//! like a cloud folder. An un-OCR'd volume gets its sidecar, covers, `series.json` and
//! `catalog.json` written into the folder, and its series' `.mokuro-series-queue.json`
//! names it `done` (queue file v2); the lease marker is fresh and held; a store stopped
//! mid-upload resumes with exactly one copy of each result; a Chrome-like reader write of a new `.cbz` arrives
//! and is OCR'd; a reader-style rename (copy every file, then delete the old folder)
//! makes no OCR job for volumes whose sidecars moved with them.

// Fixtures are made and checked with std::fs on purpose: the folder is a plain folder.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::config::LibraryBackend;
use bunko_remote::RemoteStore;
use bunko_remote::folder::FolderBackend;
use bunko_server::app::{ServeOptions, Services, start_library_services};
use tokio_util::sync::CancellationToken;

/// A `.cbz` of `pages` small PNG pages (real images: the covers decode them).
fn cbz(pages: usize) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        let img = image::RgbImage::from_fn(24, 32, |x, y| {
            image::Rgb([(x * 9) as u8, (y * 7) as u8, (i * 40) as u8])
        });
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        z.start_file(format!("{:03}.png", i + 1), opts).unwrap();
        z.write_all(&png).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn mokuro(volume: &str, pages: usize) -> Vec<u8> {
    let pages: Vec<serde_json::Value> = (0..pages)
        .map(|i| {
            serde_json::json!({"img_path": format!("{:03}.png", i + 1), "img_width": 24, "img_height": 32, "blocks": []})
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "version": "0.2.5", "title": "Series", "title_uuid": "t-uuid",
        "volume": volume, "volume_uuid": format!("{volume}-uuid"), "pages": pages,
    }))
    .unwrap()
}

/// The library folder, as Mokuro Reader's Local Folder leaves it: one series, a volume
/// with its OCR and one without.
fn seed(folder: &Path) {
    std::fs::create_dir_all(folder.join("Series")).unwrap();
    std::fs::write(folder.join("Series/Vol 1.cbz"), cbz(2)).unwrap();
    std::fs::write(folder.join("Series/Vol 1.mokuro"), mokuro("Vol 1", 2)).unwrap();
    std::fs::write(folder.join("Series/Vol 2.cbz"), cbz(3)).unwrap();
}

/// No lease (its claim waits before Deferred writes may leave) and a short queue-file
/// floor; everything else as configured.
fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.queue_floor = Some(Duration::from_millis(200));
    c.retry_base = Duration::from_millis(50);
}

/// The lease on.
fn leased(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = true;
    c.queue_floor = Some(Duration::from_millis(200));
    c.retry_base = Duration::from_millis(50);
}

/// As [`leased`], and what is removed by hand is not forgotten while the test runs.
fn not_soon(c: &mut bunko_remote::RemoteStoreConfig) {
    leased(c);
    c.quiet = Duration::from_secs(3600);
}

struct FakeLocal(bunko_processor::FakePipeline);

impl bunko_server::ocr::LocalProcessorFactory for FakeLocal {
    fn start(
        &self,
        results_dir: &Path,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        let fake = self.0.clone();
        let results_dir = results_dir.to_path_buf();
        Box::pin(async move {
            use bunko_processor::PagePipeline;
            let info = fake.describe();
            let mut link = bunko_processor::LocalProcessor::spawn(
                Arc::new(fake),
                bunko_processor::LocalConfig { results_dir },
            );
            let finished = link.take_finished();
            Ok(bunko_server::ocr::LocalChannels {
                ops: link.ops,
                events: link.events,
                catalog: info.catalog,
                host: info.host,
                finished,
                changed: None,
            })
        })
    }
}

fn config(base: PathBuf, folder: &Path) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.storage.library.backend = LibraryBackend::Folder;
    c.storage.library.path = Some(folder.to_path_buf());
    c.server.serve_readers = false;
    c.ocr.autobench = false;
    c.ocr.local_processing = true;
    c.catalog.enrich_community = false;
    c
}

fn options() -> ServeOptions {
    let pipeline = bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
        engines: vec![bunko_core::engines::DEFAULT_ENGINE.into()],
        page_delay: Duration::from_millis(5),
        overlap: 1,
        ..Default::default()
    });
    ServeOptions {
        local: Some(Arc::new(FakeLocal(pipeline))),
        ..ServeOptions::default()
    }
}

/// One running server over the folder library at `folder`, its state at `base`.
struct Server {
    services: Services,
    stop: CancellationToken,
    running: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(
        base: &Path,
        folder: &Path,
        tune: bunko_server::storage::testing::Tune,
        before: impl FnOnce(&Services),
    ) -> Server {
        Server::start_with(config(base.to_path_buf(), folder), tune, before).await
    }

    async fn start_with(
        config: Config,
        tune: bunko_server::storage::testing::Tune,
        before: impl FnOnce(&Services),
    ) -> Server {
        bunko_server::storage::test_cloud::register_tune(&config.storage.base_path, tune);
        let services = Services::new(config, None, &options()).unwrap();
        let handle = services.storage.as_ref().expect("a folder library store");
        assert!(handle.connected(), "{:?}", handle.problem());
        before(&services);
        let stop = CancellationToken::new();
        let running = start_library_services(&services, stop.clone());
        Server {
            services,
            stop,
            running,
        }
    }

    fn store(&self) -> Arc<RemoteStore<FolderBackend>> {
        self.services
            .storage
            .as_ref()
            .unwrap()
            .folder_store()
            .expect("a folder store")
            .clone()
    }

    /// The status and body WebDAV answers an admin's request with.
    async fn ask(&self, method: &str, path: &str, body: &'static [u8]) -> (u16, String) {
        use http_body_util::BodyExt;
        let ctx = bunko_dav::DavContext::user(
            "admin",
            bunko_core::Role::Admin,
            Arc::new(bunko_dav::NoHooks),
        );
        let req = http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-length", body.len())
            .body(axum::body::Body::from(body))
            .unwrap();
        let r = self.services.dav.handle(req, ctx).await;
        let status = r.status().as_u16();
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// The whole server's answer to a request signed in as `user` ("" is a visitor): its
    /// status, `Cache-Control` and body. The account's password is `pass1234`.
    async fn ask_as(
        &self,
        user: &str,
        method: &str,
        path: &str,
        body: &'static [u8],
    ) -> (u16, Option<String>, String) {
        use base64::Engine;
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let mut req = http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8080")
            .header("content-length", body.len());
        if !user.is_empty() {
            let login =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"));
            req = req.header("authorization", format!("Basic {login}"));
        }
        let r = bunko_server::app::assemble(&self.services, &options())
            .oneshot(req.body(axum::body::Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = r.status().as_u16();
        let cache = r
            .headers()
            .get("cache-control")
            .map(|v| v.to_str().unwrap().to_owned());
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, cache, String::from_utf8_lossy(&body).into_owned())
    }

    async fn stop(self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.running).await;
        self.services.ocr.stop().await;
        self.services.library.stop().await;
        drop(self.services);
    }
}

async fn eventually(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn json_at(folder: &Path, rel: &str) -> Option<serde_json::Value> {
    serde_json::from_slice(&std::fs::read(folder.join(rel)).ok()?).ok()
}

/// The names in `dir` (files and folders), Bunko's hidden ones included.
fn names(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// No temporary file of an upload is left anywhere in the folder.
fn assert_no_temp_files(dir: &Path) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        assert!(
            !(name.starts_with(".bunko-") && name.ends_with(".tmp")),
            "a temporary file was left: {}",
            e.path().display()
        );
        if e.file_type().unwrap().is_dir() {
            assert_no_temp_files(&e.path());
        }
    }
}

async fn idle(store: &Arc<RemoteStore<FolderBackend>>) {
    let s = store.clone();
    let idle = bunko_core::mem::spawn_blocking(move || s.wait_outbox_idle(Duration::from_secs(30)))
        .await
        .unwrap();
    assert!(idle, "the outbox drains: {:?}", store.outbox());
}

/// The library and the state directory, apart (the library is never inside Bunko's
/// own folder).
fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let folder = dir.path().join("Manga");
    seed(&folder);
    (dir, base, folder)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unocrd_volume_is_ocrd_and_everything_lands_in_the_folder() {
    let (_dir, base, folder) = dirs();
    let server = Server::start(&base, &folder, quick, |_| {}).await;
    let store = server.store();

    eventually(
        "the OCR result in the folder",
        Duration::from_secs(60),
        || folder.join("Series/Vol 2.mokuro").is_file(),
    )
    .await;
    let sidecar = json_at(&folder, "Series/Vol 2.mokuro").unwrap();
    assert_eq!(sidecar["volume"], "Vol 2");
    assert_eq!(sidecar["pages"].as_array().map(Vec::len), Some(3));
    eventually("both covers in the folder", Duration::from_secs(30), || {
        folder.join("Series/Vol 1.webp").is_file() && folder.join("Series/Vol 2.webp").is_file()
    })
    .await;

    assert!(server.services.library.recompile_all_now().await > 0);
    idle(&store).await;
    let series = json_at(&folder, "Series/series.json").expect("series.json in the folder");
    assert!(series.to_string().contains("Vol 2"), "{series}");
    let catalog = json_at(&folder, "catalog.json").expect("catalog.json in the folder");
    assert!(catalog.to_string().contains("Series"), "{catalog}");

    // The series' queue file (queue file v2) in the series folder: nothing pending,
    // the volume in `done`. No root queue file is written.
    eventually(
        "the series' queue file with its done entry",
        Duration::from_secs(30),
        || {
            json_at(&folder, "Series/.mokuro-series-queue.json")
                .is_some_and(|q| q["done"].get("Vol 2").is_some())
        },
    )
    .await;
    let queue = json_at(&folder, "Series/.mokuro-series-queue.json").unwrap();
    assert_eq!(queue["instance_id"], store.instance_id());
    assert_eq!(queue["vols"], serde_json::json!({}), "{queue}");
    assert!(!folder.join(".mokuro-queue.json").exists());

    // One copy of everything Bunko wrote, under its own name, and nothing half-written.
    idle(&store).await;
    let series_names = names(&folder.join("Series"));
    for name in [
        "Vol 1.cbz",
        "Vol 1.mokuro",
        "Vol 1.webp",
        "Vol 2.cbz",
        "Vol 2.mokuro",
        "Vol 2.webp",
        "series.json",
        ".mokuro-series-queue.json",
    ] {
        assert!(series_names.contains(name), "{name} in {series_names:?}");
    }
    assert!(
        series_names
            .iter()
            .all(|n| !n.contains(" (1)") && !n.contains("conflict")),
        "{series_names:?}"
    );
    assert_no_temp_files(&folder);
    // Nothing on disk under the synthetic root.
    assert!(!server.services.core.layout.library().exists());
    server.stop().await;
}

/// The marker lease: claimed after the first sync, fresh, in the folder itself (§9.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lease_marker_is_fresh_and_held_in_the_folder() {
    let (_dir, base, folder) = dirs();
    let server = Server::start(&base, &folder, leased, |_| {}).await;
    let store = server.store();
    let handle = server.services.storage.clone().unwrap();
    // The status asks the store's quota: a blocking call, never from an async task.
    let held = bunko_core::mem::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(60);
        while handle.status_json()["lease"]["state"] != "held" {
            if Instant::now() > until {
                return Err(handle.status_json().to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    })
    .await
    .unwrap();
    assert!(held.is_ok(), "the lease held: {held:?}");
    let marker = json_at(&folder, ".mokuro-bunko.json").expect("the marker in the folder");
    assert_eq!(marker["instance_id"], store.instance_id());
    assert_eq!(marker["kind"], "mokuro-bunko");
    assert_eq!(marker["state"], "active", "{marker}");
    let ttl = marker["ttl_s"].as_u64().unwrap();
    let age = std::fs::metadata(folder.join(".mokuro-bunko.json"))
        .unwrap()
        .modified()
        .unwrap()
        .elapsed()
        .unwrap_or_default();
    assert!(
        age < Duration::from_secs(ttl),
        "a fresh marker: {age:?} old"
    );
    // Over HTTP it is a file that is not there, also once the store lists it; Bunko goes
    // on reading it from the store.
    let on_store = server
        .services
        .core
        .layout
        .library()
        .join(".mokuro-bunko.json");
    let read = bunko_core::mem::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            match bunko_store::fs::read(&on_store) {
                Ok(bytes) => return bytes,
                Err(e) => assert!(Instant::now() < until, "the store lists the marker: {e}"),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    let read: serde_json::Value = serde_json::from_slice(&read).unwrap();
    assert_eq!(read["instance_id"], marker["instance_id"]);
    for method in ["GET", "HEAD", "PROPFIND"] {
        let (status, body) = server
            .ask(method, "/mokuro-reader/.mokuro-bunko.json", b"")
            .await;
        assert_eq!(status, 404, "{method}: {body}");
    }
    let (status, listing) = server.ask("PROPFIND", "/mokuro-reader/", b"").await;
    assert_eq!(status, 207);
    assert!(listing.contains("Series/"), "{listing}");
    assert!(!listing.contains("mokuro-bunko.json"), "{listing}");
    assert_eq!(
        json_at(&folder, ".mokuro-bunko.json").unwrap()["instance_id"],
        marker["instance_id"]
    );
    server.stop().await;
}

/// The library folder is away (a disk or share that is not connected): a read and a
/// write are answered 503. An admin's answer says the store's own message too, and no
/// cache keeps it; everyone else's says a fixed text. The log has the message whoever
/// asked, and the storage status reports it. Not on Windows, which does not rename a folder that is
/// being watched.
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_library_folder_that_is_away_is_said_in_full_to_an_admin_only() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let share = dir.path().join("Share");
    let folder = share.join("Manga");
    seed(&folder);
    std::fs::write(folder.join("Series/notes.txt"), b"notes").unwrap();
    // Readers served, as by default: a visitor may read.
    let mut c = config(base.clone(), &folder);
    c.server.serve_readers = true;
    let server = Server::start_with(c, quick, |s| {
        use bunko_core::Role;
        for (name, role) in [
            ("reader", Role::Registered),
            ("uploader", Role::Uploader),
            ("editor", Role::Editor),
            ("admin", Role::Admin),
        ] {
            let active = bunko_db::UserStatus::Active;
            s.db.create_user(name, "pass1234", role, active, "")
                .unwrap();
        }
    })
    .await;
    let library = server.services.core.layout.library();
    let notes = library.join("Series/notes.txt");
    bunko_core::mem::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(60);
        while !bunko_store::fs::exists(&notes) {
            assert!(Instant::now() < until, "the store lists the folder");
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    std::fs::rename(&share, dir.path().join("Away")).unwrap();

    let log = Log::default();
    let to = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || to.clone())
        .finish();
    // With one subscriber, `tracing` asks only the thread that reaches a line first
    // whether it is wanted, and another test's may be that one; with two it asks both.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let logged = tracing::subscriber::set_default(subscriber);
    let away = share.to_string_lossy().into_owned();
    let users = ["", "reader", "uploader", "editor", "admin"];
    for user in users {
        let (status, cache, page) = server
            .ask_as(user, "GET", "/mokuro-reader/Series/notes.txt", b"")
            .await;
        assert_eq!(status, 503, "{user}: {page}");
        let said = page.split("<p>").nth(1).unwrap().split("</p>").next();
        let said = said.unwrap();
        let fixed = "503 Status: the library storage is unavailable";
        if user == "admin" {
            assert!(said.starts_with(&format!("{fixed}: ")), "{page}");
            assert!(said.contains(&away), "{page}");
            assert_eq!(cache.as_deref(), Some("no-store"));
        } else {
            assert_eq!(said, fixed, "{user}: {page}");
        }
    }
    for user in ["uploader", "editor", "admin"] {
        let (status, cache, verdict) = server
            .ask_as(user, "PUT", "/mokuro-reader/Series/more.txt", b"more")
            .await;
        assert_eq!(status, 503, "{user}: {verdict}");
        let verdict: serde_json::Value = serde_json::from_str(&verdict).unwrap();
        let detail = verdict["detail"].as_str().unwrap();
        let fixed = "The upload was not stored: the library storage is unavailable";
        if user == "admin" {
            assert!(detail.starts_with(&format!("{fixed}: ")), "{detail}");
            assert!(detail.contains(&away), "{detail}");
            assert_eq!(cache.as_deref(), Some("no-store"));
        } else {
            assert_eq!(detail, format!("{fixed}."), "{user}");
        }
    }
    drop(logged);
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    for (request, asked) in [("GET", users.len()), ("PUT", 3)] {
        let full = log.lines().filter(|l| {
            l.contains(&format!("[WEBDAV] {request} "))
                && l.contains("the library folder is not reachable")
                && l.contains(&away)
        });
        assert_eq!(full.count(), asked, "{request}: {log}");
    }

    let handle = server.services.storage.clone().unwrap();
    let shown = bunko_core::mem::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let problems = handle.status_json()["problems"].to_string();
            if problems.contains("storage-offline") || Instant::now() > until {
                return problems;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    })
    .await
    .unwrap();
    assert!(shown.contains("storage-offline"), "{shown}");
    server.stop().await;
}

/// A DELETE that could not reach the library folder is answered 503, for a volume and for a
/// series, and the next one works. Not on Windows, which does not rename a folder that is
/// being watched.
#[cfg(not(windows))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_without_the_library_folder_is_a_503() {
    for empty_left in [false, true] {
        for path in [
            "/mokuro-reader/Series/Vol%201.cbz",
            "/mokuro-reader/Series/",
        ] {
            let what = format!("{path}, empty folder left: {empty_left}");
            let (dir, base, folder) = dirs();
            let mut c = config(base.clone(), &folder);
            c.server.serve_readers = true;
            let server = Server::start_with(c, leased, |s| {
                let active = bunko_db::UserStatus::Active;
                s.db.create_user("admin", "pass1234", bunko_core::Role::Admin, active, "")
                    .unwrap();
            })
            .await;
            eventually("both covers", Duration::from_secs(60), || {
                names(&folder.join("Series")).contains("Vol 1.webp")
                    && names(&folder.join("Series")).contains("Vol 2.webp")
            })
            .await;
            idle(&server.store()).await;
            let db = &server.services.db;
            db.record_volume_upload("Series/Vol 1.cbz", "admin")
                .unwrap();
            let edits = base.join("users/other/edits/Series");
            std::fs::create_dir_all(&edits).unwrap();
            let edit = edits.join("Vol 1.edit.mokuro");
            std::fs::write(&edit, br#"{"pages": []}"#).unwrap();

            let away = dir.path().join("Away");
            std::fs::rename(&folder, &away).unwrap();
            if empty_left {
                std::fs::create_dir(&folder).unwrap();
            }
            let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
            assert_eq!(status, 503, "{what}: {page}");
            assert!(
                page.contains("the library storage is unavailable"),
                "{what}: {page}"
            );
            assert_eq!(db.volume_uploads_by("admin").unwrap().len(), 1, "{what}");
            assert!(edit.exists(), "{what}");
            assert!(away.join("Series/Vol 1.cbz").exists(), "{what}");

            let _ = std::fs::remove_dir_all(&folder);
            std::fs::rename(&away, &folder).unwrap();
            let until = Instant::now() + Duration::from_secs(60);
            loop {
                let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
                if status == 204 {
                    break;
                }
                assert!(
                    matches!(status, 404 | 503) && Instant::now() < until,
                    "{what}: {status} {page}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            assert!(!folder.join("Series/Vol 1.cbz").exists(), "{what}");
            assert!(db.volume_uploads_by("admin").unwrap().is_empty(), "{what}");
            assert!(!edit.exists(), "{what}");
            server.stop().await;
        }
    }
}

/// What somebody removed from the library folder counts as deleted once Bunko has looked
/// there again, and until then its delete is an error. The delete forgets nothing. While the
/// folder is away, nobody can say what was removed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_removed_from_the_folder_counts_as_deleted() {
    let (dir, base, folder) = dirs();
    for n in 1..=4 {
        std::fs::create_dir_all(folder.join("Other")).unwrap();
        std::fs::write(folder.join(format!("Other/Vol {n}.cbz")), cbz(1)).unwrap();
    }
    let known = ["Series/Vol 1.cbz", "Series/Vol 2.cbz", "Other/Vol 1.cbz"];
    let mut c = config(base.clone(), &folder);
    c.server.serve_readers = true;
    let server = Server::start_with(c, not_soon, |s| {
        let active = bunko_db::UserStatus::Active;
        s.db.create_user("admin", "pass1234", bunko_core::Role::Admin, active, "")
            .unwrap();
        for volume in known {
            s.db.record_volume_upload(volume, "admin").unwrap();
        }
    })
    .await;
    eventually("every cover", Duration::from_secs(60), || {
        let covers = |series: &str| {
            let names = names(&folder.join(series));
            names.iter().filter(|n| n.ends_with(".webp")).count()
        };
        covers("Series") == 2 && covers("Other") == 4
    })
    .await;
    idle(&server.store()).await;
    let edits = base.join("users/other/edits/Series");
    std::fs::create_dir_all(&edits).unwrap();
    for n in 1..=2 {
        std::fs::write(edits.join(format!("Vol {n}.edit.mokuro")), b"{}").unwrap();
    }
    let db = &server.services.db;
    let remembers = |what: &str| {
        assert_eq!(db.volume_uploads_by("admin").unwrap().len(), 3, "{what}");
        assert_eq!(names(&edits).len(), 2, "{what}");
    };
    // Bunko can still write into the series what it had begun: that is removed as well.
    let deleted = async |path: &str, remove: &dyn Fn()| {
        let until = Instant::now() + Duration::from_secs(120);
        let mut yeses = 0;
        while yeses < 2 {
            remove();
            let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
            remembers(path);
            if status == 204 {
                yeses += 1;
                continue;
            }
            assert!(status >= 400 && status != 404, "{path}: {status} {page}");
            assert!(Instant::now() < until, "{path}: {status} {page}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };

    let (volume, series) = (
        "/mokuro-reader/Series/Vol%201.cbz",
        "/mokuro-reader/Series/",
    );
    deleted(volume, &|| {
        for suffix in ["cbz", "mokuro", "webp"] {
            let _ = std::fs::remove_file(folder.join(format!("Series/Vol 1.{suffix}")));
        }
    })
    .await;
    assert!(folder.join("Series/Vol 2.cbz").exists());
    deleted(series, &|| {
        let _ = std::fs::remove_dir_all(folder.join("Series"));
    })
    .await;

    // Windows does not rename a folder that is being watched.
    if cfg!(not(windows)) {
        std::fs::rename(&folder, dir.path().join("Away")).unwrap();
        eventually("the folder to be missed", Duration::from_secs(60), || {
            use bunko_remote::EngineState::{Offline, Suspect};
            server.store().feed().poll_now();
            matches!(server.store().feed().state(), Offline | Suspect { .. })
        })
        .await;
        // The rest is listed still, as Bunko saw it last.
        for path in [volume, series] {
            let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
            assert_eq!(status, 503, "{path}: {page}");
            remembers(path);
        }
    }
    server.stop().await;
}

/// A volume, or a series, of which another program on Windows has one file open so that nobody
/// may remove it: the delete is an error, and every file stays.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_another_program_keeps_open_keeps_its_volume_in_the_folder() {
    use std::os::windows::fs::OpenOptionsExt;
    let (_dir, base, folder) = dirs();
    let mut c = config(base, &folder);
    c.server.serve_readers = true;
    let server = Server::start_with(c, leased, |s| {
        let active = bunko_db::UserStatus::Active;
        s.db.create_user("admin", "pass1234", bunko_core::Role::Admin, active, "")
            .unwrap();
        for volume in ["Series/Vol 1.cbz", "Series/Vol 2.cbz"] {
            s.db.record_volume_upload(volume, "admin").unwrap();
        }
    })
    .await;
    let series = folder.join("Series");
    let files = |volume: &str| ["cbz", "mokuro", "webp"].map(|s| format!("{volume}.{s}"));
    let has = |volume: &str| files(volume).map(|name| series.join(name).exists());
    let done = || has("Vol 1") == [true; 3] && has("Vol 2") == [true; 3];
    eventually("text and covers", Duration::from_secs(60), done).await;
    idle(&server.store()).await;

    let volume = "/mokuro-reader/Series/Vol%201.cbz";
    let whole = "/mokuro-reader/Series/";
    for (path, held) in [
        (volume, files("Vol 1").to_vec()),
        (whole, files("Vol 2").to_vec()),
    ] {
        for name in held {
            // Read and written by others, but not deleted.
            let mut options = std::fs::OpenOptions::new();
            let options = options.read(true).share_mode(3);
            let open = options.open(series.join(&name)).unwrap();
            let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
            assert_eq!(status, 503, "{name}, {path}: {page}");
            assert_eq!(has("Vol 2"), [true; 3], "{name}, {path}");
            let left = if path == volume { 3 } else { 0 };
            assert_eq!(has("Vol 1"), [left == 3; 3], "{name}, {path}");
            let uploads = server.services.db.volume_uploads_by("admin").unwrap();
            assert_eq!(uploads.len(), 1 + left / 3, "{name}, {path}");
            drop(open);
        }
        let (status, _, page) = server.ask_as("admin", "DELETE", path, b"").await;
        assert_eq!(status, 204, "{path}: {page}");
        assert_eq!(has("Vol 1"), [false; 3], "{path}");
    }
    assert_eq!(has("Vol 2"), [false; 3]);
    server.stop().await;
}

/// A volume that was put back into the library folder and that Bunko does not list yet: it is
/// deleted only when it is not there afterwards, whenever the client asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_put_back_into_the_folder_is_not_deleted_yet() {
    let (dir, base, folder) = dirs();
    std::fs::create_dir_all(folder.join("Other")).unwrap();
    std::fs::write(folder.join("Other/Vol 1.cbz"), cbz(1)).unwrap();
    let mut c = config(base.clone(), &folder);
    c.server.serve_readers = true;
    let server = Server::start_with(c, leased, |s| {
        let active = bunko_db::UserStatus::Active;
        s.db.create_user("admin", "pass1234", bunko_core::Role::Admin, active, "")
            .unwrap();
        for volume in ["Series/Vol 1.cbz", "Other/Vol 1.cbz"] {
            s.db.record_volume_upload(volume, "admin").unwrap();
        }
    })
    .await;
    idle(&server.store()).await;
    let volume = "/mokuro-reader/Series/Vol%201.cbz";
    let on_disk = folder.join("Series/Vol 1.cbz");
    let aside = dir.path().join("aside.cbz");
    let mut refused = 0;
    for round in 0..3 {
        eventually("the volume", Duration::from_secs(60), || {
            use bunko_store::LibraryStore;
            bunko_store::fs::exists(server.store().root().join("Series/Vol 1.cbz"))
        })
        .await;
        std::fs::rename(&on_disk, &aside).unwrap();
        // Until the delete counts, so that the library lists it no more.
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, _, page) = server.ask_as("admin", "DELETE", volume, b"").await;
            if status == 204 {
                break;
            }
            assert!(Instant::now() < until, "round {round}: {status} {page}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        std::fs::rename(&aside, &on_disk).unwrap();
        let (status, _, page) = server.ask_as("admin", "DELETE", volume, b"").await;
        assert_eq!(
            on_disk.exists(),
            status != 204,
            "round {round}: {status} {page}"
        );
        if status == 204 {
            std::fs::write(&on_disk, cbz(1)).unwrap();
        } else {
            assert_eq!(status, 503, "round {round}: {page}");
            refused += 1;
        }
    }
    assert!(refused > 0, "it was listed at once each time");
    server.stop().await;
}

/// A volume that the library folder does not show stays its uploader's when another account
/// sends a file under its name in another letter case: that account deletes and replaces neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_the_folder_does_not_show_stays_its_uploaders() {
    let (dir, base, folder) = dirs();
    let mut c = config(base.clone(), &folder);
    c.server.serve_readers = true;
    let server = Server::start_with(c, leased, |s| {
        for name in ["alice", "bob"] {
            let (role, active) = (bunko_core::Role::Uploader, bunko_db::UserStatus::Active);
            s.db.create_user(name, "pass1234", role, active, "")
                .unwrap();
        }
        // Another series is not there either: both can be on one disk.
        for volume in ["Series/Vol 1.cbz", "Away/Vol 1.cbz"] {
            s.db.record_volume_upload(volume, "alice").unwrap();
        }
    })
    .await;
    eventually("both covers", Duration::from_secs(60), || {
        names(&folder.join("Series")).contains("Vol 1.webp")
            && names(&folder.join("Series")).contains("Vol 2.webp")
    })
    .await;
    idle(&server.store()).await;
    let db = &server.services.db;
    let (hers, his): (&'static [u8], &'static [u8]) = (cbz(2).leak(), cbz(4).leak());
    let listed = server.services.core.layout.library().join("Series");
    let shows = |name: &str| {
        server.store().feed().poll_now();
        bunko_store::fs::metadata(listed.join(name)).map_or(0, |m| m.len())
    };
    let (at, away) = (folder.join("Series/Vol 1.cbz"), dir.path().join("Away.cbz"));
    std::fs::rename(&at, &away).unwrap();
    eventually("the volume to go", Duration::from_secs(60), || {
        shows("Vol 1.cbz") == 0
    })
    .await;

    let path = |name: &str| format!("/mokuro-reader/Series/{name}%201.cbz");
    for (method, name, status) in [
        ("PUT", "VOL", 201),
        ("DELETE", "VOL", 403),
        ("PUT", "Vol", 403),
    ] {
        let body = if method == "PUT" { his } else { b"" };
        let (got, _, page) = server.ask_as("bob", method, &path(name), body).await;
        assert_eq!(got, status, "{method} {name}: {page}");
    }
    let hers_left = db.volume_uploads_by("alice").unwrap();
    assert_eq!(hers_left, ["Away/Vol 1.cbz", "Series/Vol 1.cbz"]);
    assert_eq!(db.volume_uploads_by("bob").unwrap(), [""; 0]);
    idle(&server.store()).await;

    std::fs::remove_file(folder.join("Series/VOL 1.cbz")).unwrap();
    std::fs::rename(&away, &at).unwrap();
    eventually("the volume again", Duration::from_secs(60), || {
        shows("Vol 1.cbz") == hers.len() as u64
    })
    .await;
    let (status, _, page) = server.ask_as("bob", "DELETE", &path("Vol"), b"").await;
    assert_eq!(status, 403, "{page}");
    assert_eq!(std::fs::read(&at).unwrap(), hers);
    server.stop().await;
}

/// The lines a `tracing` subscriber writes.
#[cfg(not(windows))]
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(not(windows))]
impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The store stops right after the folder took the OCR result's bytes, before it
/// recorded the commit; after a restart the outbox reconciles it: every result is in
/// the folder exactly once, and the volume is not OCR'd again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_mid_upload_resumes_with_one_copy_of_each_result() {
    let (_dir, base, folder) = dirs();
    let watched = folder.join("Series/Vol 2.mokuro");
    let server = Server::start(&base, &folder, quick, move |services| {
        let store = services.storage.as_ref().unwrap().folder_store().unwrap();
        store.set_failpoint(Some(Arc::new(move |at: &str| {
            at == "uploaded" && watched.is_file()
        })));
    })
    .await;
    let store = server.store();
    eventually(
        "the store to stop mid-upload",
        Duration::from_secs(60),
        || store.crashed(),
    )
    .await;
    assert!(
        folder.join("Series/Vol 2.mokuro").is_file(),
        "the bytes were taken"
    );
    let failures = server.services.ocr.ask(|s| s.failures.len()).await.unwrap();
    assert_eq!(failures, 0);
    drop(store);
    server.stop().await;

    let server = Server::start(&base, &folder, quick, |_| {}).await;
    eventually(
        "the covers after the restart",
        Duration::from_secs(60),
        || folder.join("Series/Vol 1.webp").is_file() && folder.join("Series/Vol 2.webp").is_file(),
    )
    .await;
    idle(&server.store()).await;
    let series_names = names(&folder.join("Series"));
    let mokuros: Vec<&String> = series_names
        .iter()
        .filter(|n| n.starts_with("Vol 2") && n.ends_with(".mokuro"))
        .collect();
    assert_eq!(mokuros, ["Vol 2.mokuro"], "{series_names:?}");
    assert_eq!(
        json_at(&folder, "Series/Vol 2.mokuro").unwrap()["volume"],
        "Vol 2"
    );
    assert_no_temp_files(&folder);
    assert!(
        server
            .store()
            .outbox()
            .iter()
            .filter(|o| o.origin != "status")
            .all(|o| o.state == "COMMITTED" || o.state == "CONFIRMED"),
        "{:?}",
        server.store().outbox()
    );
    assert!(
        server.store().conflicts().is_empty(),
        "{:?}",
        server.store().conflicts()
    );
    let lib = server.services.core.layout.library();
    let meta = bunko_store::fs::metadata(lib.join("Series/Vol 2.mokuro")).unwrap();
    assert!(meta.own(), "the reconciled upload is Bunko's own version");
    let owed = server
        .services
        .ocr
        .ask(|s| s.owed.volumes.contains_key("Series/Vol 2.cbz"))
        .await
        .unwrap();
    assert!(!owed);
    server.stop().await;
}

/// Chrome's File System Access write, as Mokuro Reader's Local Folder makes it: an
/// empty `X` first, the bytes into `X.crswap`, then the swap file renamed over `X`.
/// The volume arrives through the watcher (no poll is asked for) and is OCR'd.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chrome_like_reader_write_arrives_and_is_ocrd() {
    let (_dir, base, folder) = dirs();
    let server = Server::start(&base, &folder, quick, |_| {}).await;
    let store = server.store();
    eventually("the first OCR result", Duration::from_secs(60), || {
        folder.join("Series/Vol 2.mokuro").is_file()
    })
    .await;
    idle(&store).await;

    let target = folder.join("Series/Vol 3.cbz");
    let swap = folder.join("Series/Vol 3.cbz.crswap");
    std::fs::write(&target, b"").unwrap();
    std::fs::write(&swap, cbz(2)).unwrap();
    std::fs::rename(&swap, &target).unwrap();

    eventually(
        "the new volume OCR'd in the folder",
        Duration::from_secs(90),
        || folder.join("Series/Vol 3.mokuro").is_file(),
    )
    .await;
    assert_eq!(
        json_at(&folder, "Series/Vol 3.mokuro").unwrap()["pages"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert!(!swap.exists());
    idle(&store).await;
    assert_no_temp_files(&folder);
    server.stop().await;
}

/// Mokuro Reader's Local Folder renames a series by copying every file, then deleting
/// the old folder. The sidecars travel with their volumes, so no OCR job is made for
/// them under the new name, and nothing is written back under the old one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reader_style_rename_makes_no_ocr_job() {
    let (_dir, base, folder) = dirs();
    let server = Server::start(&base, &folder, quick, |_| {}).await;
    let store = server.store();
    eventually("every volume OCR'd", Duration::from_secs(60), || {
        folder.join("Series/Vol 2.mokuro").is_file()
    })
    .await;
    eventually("both covers", Duration::from_secs(30), || {
        folder.join("Series/Vol 1.webp").is_file() && folder.join("Series/Vol 2.webp").is_file()
    })
    .await;
    idle(&store).await;

    let old = folder.join("Series");
    let new = folder.join("Series Renamed");
    std::fs::create_dir(&new).unwrap();
    for e in std::fs::read_dir(&old).unwrap().flatten() {
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), new.join(e.file_name())).unwrap();
        }
    }
    let sidecar_before = std::fs::read(new.join("Vol 2.mokuro")).unwrap();
    std::fs::remove_dir_all(&old).unwrap();

    let lib = server.services.core.layout.library();
    eventually(
        "the renamed series in the index",
        Duration::from_secs(60),
        || {
            bunko_store::fs::is_file(lib.join("Series Renamed/Vol 2.cbz"))
                && !bunko_store::fs::exists(lib.join("Series/Vol 2.cbz"))
        },
    )
    .await;
    // Give the scheduler's walk time to see the volumes under their new names.
    tokio::time::sleep(Duration::from_secs(5)).await;
    for v in ["Series Renamed/Vol 1.cbz", "Series Renamed/Vol 2.cbz"] {
        let owed = server
            .services
            .ocr
            .ask(move |s| s.owed.volumes.contains_key(v))
            .await
            .unwrap();
        assert!(!owed, "{v} is owed OCR");
    }
    idle(&store).await;
    assert_eq!(
        std::fs::read(new.join("Vol 2.mokuro")).unwrap(),
        sidecar_before,
        "the sidecar that moved is kept, not OCR'd again"
    );
    assert!(!old.exists(), "nothing is written back under the old name");
    server.stop().await;
}
