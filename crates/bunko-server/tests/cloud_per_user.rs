//! A cloud library's progress user (0.8 §10) owns the cloud root's per-user files: its
//! `positions.json` and `history/**` are the cloud folder's own, shared with a reader
//! that reads the cloud directly. Every other account keeps its tree in `users/<u>/`
//! and never sees the owner's. Who owns the root is read from the live config on each
//! request, so the admin's change applies at once. None of it is library content: no
//! upload record, no metadata pass, no series.

// Fixtures are checked with std::fs on purpose (users/ is on this disk).
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::{TokenKind, UserStatus};
use bunko_remote::fake::FakeBackend;
use bunko_server::app::{ServeOptions, Services, assemble, start_library_services};
use http::Request;
use http_body_util::BodyExt;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

mod library_support;

const ROOT: &str = "mokuro-reader";

/// Each account's events file, under a device folder named for it: a listing or a read
/// served from the wrong account's tree shows the other name.
fn events(user: &str) -> String {
    format!("/mokuro-reader/history/dev-{user}/2026-10.events")
}

fn tune(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.retry_base = Duration::from_millis(50);
}

struct Env {
    _dir: tempfile::TempDir,
    storage: PathBuf,
    services: Services,
    app: Router,
    token: String,
    stop: CancellationToken,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn basic(user: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"))
    )
}

async fn env(backend: LibraryBackend, fake: Option<Arc<FakeBackend>>) -> Env {
    env_tuned(backend, fake, tune).await
}

async fn env_tuned(
    backend: LibraryBackend,
    fake: Option<Arc<FakeBackend>>,
    tune: bunko_server::storage::testing::Tune,
) -> Env {
    env_with(backend, fake, tune, Some(library_support::fast_policy())).await
}

/// [`env`] with the library's production pass timings (a 10 s debounce), for a test
/// whose checks need passes to stay away while it looks.
async fn env_production_passes(backend: LibraryBackend, fake: Option<Arc<FakeBackend>>) -> Env {
    env_with(backend, fake, tune, None).await
}

/// `library_policy`: None is the production policy.
async fn env_with(
    backend: LibraryBackend,
    fake: Option<Arc<FakeBackend>>,
    tune: bunko_server::storage::testing::Tune,
    library_policy: Option<bunko_library::DebouncePolicy>,
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let storage = dir.path().join("storage");
    if let Some(fake) = &fake {
        bunko_server::storage::testing::register_tuned(&storage, fake.clone(), Some(tune));
    } else {
        std::fs::create_dir_all(storage.join("library/Series")).unwrap();
        std::fs::write(storage.join("library/Series/Vol 1.cbz"), b"volume").unwrap();
    }
    let mut config = Config::default();
    config.storage.base_path = storage.clone();
    config.storage.library.backend = backend;
    config.storage.library.progress_user = Some("owner".into());
    config.server.serve_readers = true;
    config.ocr.autobench = false;
    config.catalog.enrich_community = false;
    // Passwords hash at the lowest cost; the library's passes come after the debounce
    // the caller chose (most take milliseconds, not 10 s).
    let opts = ServeOptions {
        bcrypt_cost: Some(4),
        library_policy,
        ..ServeOptions::default()
    };
    let services = Services::new(config, None, &opts).unwrap();
    for (name, role) in [
        ("boss", Role::Admin),
        ("owner", Role::Registered),
        ("other", Role::Registered),
    ] {
        services
            .db
            .create_user(name, "pass1234", role, UserStatus::Active, "")
            .unwrap();
    }
    let token = services
        .db
        .create_auth_token("boss", TokenKind::Web, "test", None)
        .unwrap()
        .0;
    if let Some(storage) = services.storage.clone() {
        let steady =
            bunko_core::mem::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
                .await
                .unwrap();
        assert!(steady, "the first sync finishes");
    }
    let stop = CancellationToken::new();
    let _running = start_library_services(&services, stop.clone());
    let app = assemble(&services, &opts);
    Env {
        _dir: dir,
        storage,
        services,
        app,
        token,
        stop,
    }
}

impl Env {
    async fn req(
        &self,
        user: Option<&str>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<u8>) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8080");
        if let Some(u) = user {
            b = b.header("authorization", basic(u));
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        if !body.is_empty() {
            b = b.header("content-length", body.len().to_string());
        }
        let resp = self
            .app
            .clone()
            .oneshot(b.body(Body::from(body.to_vec())).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    async fn admin(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("host", "localhost:8080")
                    .header("authorization", format!("Bearer {}", self.token))
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// MKCOL history and history/dev-<user> (either may exist), PUT the events file
    /// and positions.json.
    async fn write_tree(&self, user: &str, body: &[u8], positions: &[u8]) {
        let device = format!("/mokuro-reader/history/dev-{user}");
        for path in ["/mokuro-reader/history", device.as_str()] {
            let (status, _) = self.req(Some(user), "MKCOL", path, &[], b"").await;
            assert!(matches!(status, 201 | 405), "{user} MKCOL {path}: {status}");
        }
        let (status, body) = self.req(Some(user), "PUT", &events(user), &[], body).await;
        assert!(
            matches!(status, 201 | 204),
            "{user} PUT history: {status} {}",
            String::from_utf8_lossy(&body)
        );
        let (status, _) = self
            .req(
                Some(user),
                "PUT",
                "/mokuro-reader/positions.json",
                &[],
                positions,
            )
            .await;
        assert!(
            matches!(status, 201 | 204),
            "{user} PUT positions: {status}"
        );
    }

    async fn get(&self, user: &str, path: &str) -> (u16, Vec<u8>) {
        self.req(Some(user), "GET", path, &[], b"").await
    }

    async fn propfind(&self, user: &str, path: &str, depth: &str) -> String {
        let (status, body) = self
            .req(Some(user), "PROPFIND", path, &[("depth", depth)], b"")
            .await;
        assert_eq!(status, 207, "{user} PROPFIND {path} depth {depth}");
        String::from_utf8(body).unwrap()
    }

    fn users(&self, rel: &str) -> PathBuf {
        self.storage.join("users").join(rel)
    }
}

fn cloud_bytes(fake: &FakeBackend, rel: &str) -> Option<Vec<u8>> {
    let node = fake.node_at(&format!("{ROOT}/{rel}"))?;
    fake.content(&node.pid)
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A `.cbz` of `pages` small PNG pages (real images: the cover loop decodes them).
fn cbz(pages: usize) -> Vec<u8> {
    use std::io::Write as _;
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

fn library_fake() -> Arc<FakeBackend> {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    fake
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_progress_user_owns_the_cloud_roots_files() {
    let fake = library_fake();
    // The production debounce on purpose: the checks below see no pass scheduled while
    // history is written. A cloud store's change feed reaches the library unfiltered
    // (the disk watcher drops `series.json`, `catalog.json` and the series queue file),
    // so the store's first series queue write, about 1 s in, schedules a recompile;
    // with a short debounce that lands inside those checks, while with 10 s it falls
    // into the startup passes' wait.
    let e = env_production_passes(LibraryBackend::GDrive, Some(fake.clone())).await;
    let library = e.services.library.clone();
    // The startup pass and the one after it each wait out the 10 s debounce.
    eventually("the startup passes publish catalog.json", || {
        cloud_bytes(&fake, "catalog.json").is_some()
            && !library.has_pending_pass()
            && library.wait_idle(Duration::ZERO)
    })
    .await;
    let catalog = cloud_bytes(&fake, "catalog.json").unwrap();
    let series = cloud_bytes(&fake, "Series/series.json");
    let passes = library.passes_run();

    e.write_tree("owner", b"owner events", b"owner positions")
        .await;
    e.write_tree("other", b"other events", b"other positions")
        .await;

    // The owner's files are the cloud root's own; the other account's stay here.
    eventually("the owner's files reach the cloud", || {
        cloud_bytes(&fake, "history/dev-owner/2026-10.events").as_deref()
            == Some(b"owner events".as_slice())
            && cloud_bytes(&fake, "positions.json").as_deref()
                == Some(b"owner positions".as_slice())
    })
    .await;
    assert!(!e.users("owner").exists());
    assert_eq!(
        std::fs::read(e.users("other/history/dev-other/2026-10.events")).unwrap(),
        b"other events"
    );
    assert!(fake.node_at(&format!("{ROOT}/history/dev-other")).is_none());
    assert_eq!(
        std::fs::read(e.users("other/positions.json")).unwrap(),
        b"other positions"
    );
    for (user, other, body, positions) in [
        ("owner", "other", "owner events", "owner positions"),
        ("other", "owner", "other events", "other positions"),
    ] {
        let got = e.get(user, &events(user)).await;
        assert_eq!(got, (200, body.as_bytes().to_vec()));
        assert_eq!(e.get(user, &events(other)).await.0, 404, "{user}");
        let got = e.get(user, "/mokuro-reader/positions.json").await;
        assert_eq!(got, (200, positions.as_bytes().to_vec()));
    }

    // Listings: each account sees its own tree only, at every depth.
    for depth in ["1", "infinity"] {
        for (user, other) in [("owner", "other"), ("other", "owner")] {
            let own = format!("/mokuro-reader/history/dev-{user}/");
            let foreign = format!("dev-{other}");
            let root = e.propfind(user, "/mokuro-reader/", depth).await;
            assert!(root.contains("/mokuro-reader/history/"), "{root}");
            assert!(root.contains("/mokuro-reader/Series/"), "{root}");
            assert!(!root.contains(&foreign), "{user} sees {foreign}: {root}");
            if depth == "infinity" {
                assert!(root.contains(&own), "{root}");
            }
            let history = e.propfind(user, "/mokuro-reader/history/", depth).await;
            assert!(history.contains(&own), "{history}");
            assert!(
                !history.contains(&foreign),
                "{user} sees {foreign}: {history}"
            );
            let device = e.propfind(user, &own, depth).await;
            assert!(device.contains("2026-10.events"), "{device}");
        }
    }
    let boss = e.propfind("boss", "/mokuro-reader/", "infinity").await;
    assert!(!boss.contains("history"), "{boss}");
    assert!(!boss.contains("positions.json"), "{boss}");
    for user in ["owner", "other"] {
        let (status, _) = e.get("boss", &events(user)).await;
        assert_eq!(status, 404);
    }

    // Not library content: no upload record, no series, no metadata pass.
    let db = e.services.db.clone();
    assert_eq!(
        db.get_volume_owner("history/dev-owner/2026-10.events")
            .unwrap(),
        None
    );
    assert_eq!(db.get_volume_owner("positions.json").unwrap(), None);
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        assert!(
            !library.has_pending_pass(),
            "a history write scheduled a pass"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(library.passes_run(), passes);
    assert_eq!(cloud_bytes(&fake, "catalog.json").unwrap(), catalog);
    assert_eq!(cloud_bytes(&fake, "Series/series.json"), series);
    let (status, st) = e.admin("GET", "/_admin/api/status", Value::Null).await;
    assert_eq!(status, 200, "{st}");
    assert_eq!(st["volume_count"], 1, "{st}");
}

/// The admin's `PUT /api/storage/readers` moves the cloud root's files to another
/// account on the very next request, with no restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_progress_user_takes_effect_on_the_next_request() {
    let fake = library_fake();
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    let put = |user: &'static str, body: &'static [u8]| {
        let e = &e;
        async move {
            let (status, _) = e
                .req(
                    Some(user),
                    "PUT",
                    "/mokuro-reader/positions.json",
                    &[],
                    body,
                )
                .await;
            assert!(matches!(status, 201 | 204), "{user}: {status}");
        }
    };
    put("owner", b"owner 1").await;
    let (status, body) = e
        .admin(
            "PUT",
            "/_admin/api/storage/readers",
            serde_json::json!({"serve_readers": true, "progress_user": "other"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    put("other", b"other 1").await;
    put("owner", b"owner 2").await;
    eventually("the new owner's file reaches the cloud", || {
        cloud_bytes(&fake, "positions.json").as_deref() == Some(b"other 1".as_slice())
    })
    .await;
    assert_eq!(
        std::fs::read(e.users("owner/positions.json")).unwrap(),
        b"owner 2"
    );
    assert!(!e.users("other").exists());
    let got = e.get("owner", "/mokuro-reader/positions.json").await;
    assert_eq!(got, (200, b"owner 2".to_vec()));
    let got = e.get("other", "/mokuro-reader/positions.json").await;
    assert_eq!(got, (200, b"other 1".to_vec()));
}

/// A library on this disk has no owner: progress_user is ignored, and the account it
/// names keeps its files in `users/<u>/` like everyone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_library_ignores_the_progress_user() {
    let e = env(LibraryBackend::Local, None).await;
    e.write_tree("owner", b"owner events", b"owner positions")
        .await;
    assert_eq!(
        std::fs::read(e.users("owner/history/dev-owner/2026-10.events")).unwrap(),
        b"owner events"
    );
    assert_eq!(
        std::fs::read(e.users("owner/positions.json")).unwrap(),
        b"owner positions"
    );
    let library = e.storage.join("library");
    assert!(!library.join("history").exists());
    assert!(!library.join("positions.json").exists());
}

/// The history rule allows any name, `.cbz` included, and the owner's history sits
/// beside the series: an archive there is still that account's history. The watcher's
/// event for it owes no OCR, writes no cover into it, and drops no shared listing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_in_the_owners_history_is_no_volume() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(2));
    // The production debounce on purpose: the shared listing cached below must stay
    // cached while history is written, and a library pass (Vol 1's cover is a series
    // change) refreshes it; with 10 s none runs in that time.
    let e = env_production_passes(LibraryBackend::GDrive, Some(fake.clone())).await;
    let node = |rel: &str| fake.node_at(&format!("{ROOT}/{rel}"));
    eventually("the cover loop covers Vol 1", || {
        node("Series/Vol 1.webp").is_some()
    })
    .await;

    // The shared whole-library listing, cached once nothing announced can still drop
    // it. The cover is at the provider before the store commits it, and the commit's
    // change event (on the store's events thread) drops the shared listings and voids
    // a fill in flight: seen right away, the PROPFIND can race it (Windows CI did).
    // So: the store's outbox empty (the cover committed, its event posted), the
    // library's metadata thread idle, then the fill, made again while an event still
    // on its way voids it.
    let cache = e.services.dav.propfind_cache().clone();
    let store = e
        .services
        .storage
        .as_ref()
        .unwrap()
        .fake_store()
        .unwrap()
        .clone();
    let until = Instant::now() + Duration::from_secs(20);
    let cached = loop {
        let (store, library) = (store.clone(), e.services.library.clone());
        let quiet = bunko_core::mem::spawn_blocking(move || {
            store.wait_outbox_idle(Duration::from_secs(20))
                && library.wait_idle(Duration::from_secs(20))
        })
        .await
        .unwrap();
        assert!(quiet, "the cover's write is committed and no pass runs");
        e.propfind("boss", "/mokuro-reader/", "infinity").await;
        let cached = cache.usage().0;
        if cached >= 1 || Instant::now() >= until {
            break cached;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(cached >= 1);

    let archive = cbz(2);
    for path in ["/mokuro-reader/history", "/mokuro-reader/history/dev-owner"] {
        let (status, _) = e.req(Some("owner"), "MKCOL", path, &[], b"").await;
        assert_eq!(status, 201, "MKCOL {path}");
    }
    let (status, body) = e
        .req(
            Some("owner"),
            "PUT",
            "/mokuro-reader/history/dev-owner/x.cbz",
            &[],
            &archive,
        )
        .await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    eventually("the owner's archive reaches the cloud", || {
        cloud_bytes(&fake, "history/dev-owner/x.cbz").as_deref() == Some(archive.as_slice())
    })
    .await;
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        assert_eq!(
            cache.usage().0,
            cached,
            "a history write dropped the shared listing"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // A library volume after it: once its cover is written and its OCR is owed, the
    // archive announced before it has been looked at too.
    let (status, _) = e
        .req(
            Some("boss"),
            "PUT",
            "/mokuro-reader/Series/Vol%202.cbz",
            &[],
            &cbz(2),
        )
        .await;
    assert_eq!(status, 201);
    let library = e.services.core.layout.library();
    let ocr = e.services.ocr.clone();
    let vol2 = library.join("Series/Vol 2.cbz");
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let owed = ocr
            .volume_outlook(&vol2)
            .await
            .is_some_and(|(pending, _)| !pending.is_empty());
        if owed && node("Series/Vol 2.webp").is_some() {
            break;
        }
        assert!(Instant::now() < until, "Vol 2 is covered and owes OCR");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let history = library.join("history/dev-owner/x.cbz");
    let until = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < until {
        let (pending, _) = ocr.volume_outlook(&history).await.unwrap();
        assert!(pending.is_empty(), "OCR owed for the history: {pending:?}");
        assert!(
            node("history/dev-owner/x.webp").is_none(),
            "a cover in the history"
        );
        assert!(node("history/dev-owner/x.nocover").is_none());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, stats) = e
        .admin("GET", "/_admin/api/ocr/generations/stats", Value::Null)
        .await;
    assert_eq!(status, 200, "{stats}");
    for (id, row) in stats["generations"].as_object().unwrap() {
        assert!(
            row["volumes_total"].as_u64().is_none_or(|n| n <= 2),
            "{id}: {row}"
        );
    }
}

/// A correction layer, `text` on its one block.
fn correction(text: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "pages": [{"img_path": "001.png", "blocks": [{"lines": [text]}]}],
    }))
    .unwrap()
}

/// Personal corrections (D27) in a cloud library: the progress user's is the cloud
/// folder's own `Vol 1.edit.mokuro` (a cloud-direct reader shares it), every other
/// account's stays on this disk. Neither is library content: no upload record, no OCR
/// row of the volume forgotten, no provenance rewrite.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrections_are_the_owners_cloud_file_and_everyone_elses_overlay() {
    let fake = library_fake();
    let primary = br#"{"pages": [], "volume": "Vol 1"}"#;
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), primary);
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    let db = e.services.db.clone();
    db.record_ocr_sidecar(&bunko_db::OcrSidecar {
        sidecar_path: "Series/Vol 1.mokuro".into(),
        volume_key: "Series/Vol 1.cbz".into(),
        generation_id: "g-1".into(),
        generation_name: "Primary".into(),
        machine: "local".into(),
        ..Default::default()
    })
    .unwrap();
    let edit = "/mokuro-reader/Series/Vol%201.edit.mokuro";

    let (status, body) = e
        .req(Some("other"), "PUT", edit, &[], &correction("other"))
        .await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let (status, body) = e
        .req(Some("owner"), "PUT", edit, &[], &correction("owner"))
        .await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    // The owner's goes out like any sidecar; the other account's never reaches the
    // store (it was written first, so it would be there by now).
    eventually("the owner's correction reaches the cloud", || {
        cloud_bytes(&fake, "Series/Vol 1.edit.mokuro").is_some()
    })
    .await;
    assert_eq!(
        cloud_bytes(&fake, "Series/Vol 1.edit.mokuro").unwrap(),
        correction("owner")
    );
    assert_eq!(
        std::fs::read(e.users("other/edits/Series/Vol 1.edit.mokuro")).unwrap(),
        correction("other")
    );
    assert!(!e.users("owner").exists());
    for (user, body) in [("owner", "owner"), ("other", "other")] {
        assert_eq!(e.get(user, edit).await, (200, correction(body)), "{user}");
    }
    assert_eq!(e.get("boss", edit).await.0, 404);
    assert_eq!(e.req(None, "GET", edit, &[], b"").await.0, 404);
    // Each account lists its own, at every depth; the shared listing holds neither.
    for depth in ["1", "infinity"] {
        for user in ["owner", "other"] {
            let list = e.propfind(user, "/mokuro-reader/Series/", depth).await;
            assert_eq!(
                list.matches("Vol%201.edit.mokuro").count(),
                1,
                "{user}: {list}"
            );
        }
        let list = e.propfind("boss", "/mokuro-reader/Series/", depth).await;
        assert!(!list.contains(".edit."), "{list}");
    }
    let list = e.propfind("owner", "/mokuro-reader/", "infinity").await;
    assert_eq!(list.matches("Vol%201.edit.mokuro").count(), 1, "{list}");
    let list = e.propfind("boss", "/mokuro-reader/", "infinity").await;
    assert!(!list.contains(".edit."), "{list}");

    // The volume's records are untouched.
    let row = db.get_ocr_sidecar("Series/Vol 1.mokuro").unwrap();
    assert_eq!(row.map(|r| r.generation_id).as_deref(), Some("g-1"));
    assert_eq!(cloud_bytes(&fake, "Series/Vol 1.mokuro").unwrap(), primary);
    let audits = db.list_audit_events(100, None).unwrap();
    let mine: Vec<_> = audits
        .iter()
        .filter(|a| {
            a.target_path
                .as_deref()
                .is_some_and(|p| p.ends_with("Vol 1.edit.mokuro"))
        })
        .collect();
    assert_eq!(mine.len(), 2, "{audits:?}");
    assert!(
        mine.iter()
            .all(|a| a.action == "upload" && a.target_type.as_deref() == Some("personal")),
        "{mine:?}"
    );
}

/// The owner's correction is moved or copied onto another one, under a name the cloud
/// does not take for a new file: the answer is 400, and both stay. One that keeps its name
/// in another folder is moved there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_correction_keeps_its_place_when_the_cloud_refuses_another_its_name() {
    let fake = library_fake();
    for (rel, text) in [
        ("Series/Who*.edit.mokuro", "first"),
        ("Series/Who*.edit-2.mokuro", "second"),
        ("Other/Who*.edit.mokuro", "third"),
    ] {
        fake.reader_put(&format!("{ROOT}/{rel}"), &correction(text));
    }
    fake.refuse_in_new_names("*");
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    let first = "/mokuro-reader/Series/Who%2A.edit.mokuro";
    let second = "/mokuro-reader/Series/Who%2A.edit-2.mokuro";
    let third = "/mokuro-reader/Other/Who%2A.edit.mokuro";
    for method in ["MOVE", "COPY"] {
        let headers = [("destination", second), ("overwrite", "T")];
        let (status, body) = e.req(Some("owner"), method, first, &headers, b"").await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, 400, "{method}: {body}");
        for (path, text) in [(first, "first"), (second, "second")] {
            assert_eq!(
                e.get("owner", path).await,
                (200, correction(text)),
                "{method} {path}"
            );
        }
        let kept = cloud_bytes(&fake, "Series/Who*.edit-2.mokuro");
        assert_eq!(kept, Some(correction("second")), "{method}");
    }
    let headers = [("destination", third), ("overwrite", "T")];
    let (status, body) = e.req(Some("owner"), "MOVE", first, &headers, b"").await;
    assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
    assert_eq!(e.get("owner", third).await, (200, correction("first")));
    assert_eq!(e.get("owner", first).await.0, 404);
}

/// A volume in the cloud may have a name Windows does not take for a file. Another
/// account's correction of it is kept on this disk under a name it does take, follows
/// the volume, and is served and listed under the library's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_correction_of_a_volume_windows_could_not_name() {
    bunko_core::local_names::use_windows_rules();
    let fake = library_fake();
    fake.reader_put(&format!("{ROOT}/Wait.../Who?.cbz"), b"who");
    fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
        tune(c);
        c.quiet = Duration::from_millis(300);
        c.poll_active = Duration::from_millis(100);
        c.poll_idle = Duration::from_millis(100);
    }
    let e = env_tuned(LibraryBackend::GDrive, Some(fake.clone()), quick).await;
    let edit = "/mokuro-reader/Wait.../Who%3F.edit.mokuro";
    let (status, body) = e
        .req(Some("other"), "PUT", edit, &[], &correction("who"))
        .await;
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&body));
    let overlay = |rel: &str| e.users(&format!("other/edits/{rel}"));
    assert_eq!(
        std::fs::read(overlay("Wait..␛046/Who␛063.edit.mokuro")).unwrap(),
        correction("who")
    );
    assert_eq!(e.get("other", edit).await, (200, correction("who")));
    for path in ["/mokuro-reader/Wait.../", "/mokuro-reader/"] {
        let list = e.propfind("other", path, "infinity").await;
        assert_eq!(list.matches("/Who%3F.edit.mokuro<").count(), 1, "{list}");
    }

    let store = e.services.storage.as_ref().unwrap().fake_store().unwrap();
    fake.reader_rename(
        &format!("{ROOT}/Wait.../Who?.cbz"),
        &format!("{ROOT}/Wait.../Why?.cbz"),
    );
    store.feed().poll_now();
    eventually("the correction follows the volume", || {
        overlay("Wait..␛046/Why␛063.edit.mokuro").exists()
    })
    .await;
    fake.reader_rename(&format!("{ROOT}/Wait..."), &format!("{ROOT}/What?"));
    store.feed().poll_now();
    eventually("the correction follows the folder", || {
        overlay("What␛063/Why␛063.edit.mokuro").exists()
    })
    .await;
    let edit = "/mokuro-reader/What%3F/Why%3F.edit.mokuro";
    assert_eq!(e.get("other", edit).await, (200, correction("who")));
}

/// Another account's corrections follow changes made directly in the cloud folder (a
/// cloud-direct reader renaming or deleting): an archive rename, a folder rename, an
/// archive delete and a folder delete each carry or drop them (B3.4).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrections_follow_changes_made_in_the_cloud() {
    let fake = library_fake();
    fake.reader_put(&format!("{ROOT}/Series/Vol 3.cbz"), b"three");
    // A removal in the cloud is applied once its tombstone grace is over.
    fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
        tune(c);
        c.quiet = Duration::from_millis(300);
        c.poll_active = Duration::from_millis(100);
        c.poll_idle = Duration::from_millis(100);
    }
    let e = env_tuned(LibraryBackend::GDrive, Some(fake.clone()), quick).await;
    let store = e
        .services
        .storage
        .as_ref()
        .unwrap()
        .fake_store()
        .unwrap()
        .clone();
    for vol in ["Vol%201", "Vol%203"] {
        let path = format!("/mokuro-reader/Series/{vol}.edit.mokuro");
        let (status, _) = e
            .req(Some("other"), "PUT", &path, &[], &correction(vol))
            .await;
        assert_eq!(status, 201, "{path}");
    }
    let overlay = |rel: &str| e.users(&format!("other/edits/{rel}"));

    fake.reader_rename(
        &format!("{ROOT}/Series/Vol 1.cbz"),
        &format!("{ROOT}/Series/Vol 2.cbz"),
    );
    store.feed().poll_now();
    eventually("the correction follows the archive", || {
        overlay("Series/Vol 2.edit.mokuro").exists()
    })
    .await;
    assert!(!overlay("Series/Vol 1.edit.mokuro").exists());
    assert_eq!(
        std::fs::read(overlay("Series/Vol 2.edit.mokuro")).unwrap(),
        correction("Vol%201")
    );

    fake.reader_rename(&format!("{ROOT}/Series"), &format!("{ROOT}/Renamed"));
    store.feed().poll_now();
    eventually("the corrections follow the folder", || {
        overlay("Renamed/Vol 2.edit.mokuro").exists()
            && overlay("Renamed/Vol 3.edit.mokuro").exists()
    })
    .await;
    assert!(!overlay("Series").exists());
    let (status, body) = e
        .get("other", "/mokuro-reader/Renamed/Vol%202.edit.mokuro")
        .await;
    assert_eq!((status, body), (200, correction("Vol%201")));

    fake.reader_delete(&format!("{ROOT}/Renamed/Vol 2.cbz"));
    store.feed().poll_now();
    eventually("the correction goes with its archive", || {
        !overlay("Renamed/Vol 2.edit.mokuro").exists()
    })
    .await;
    assert!(overlay("Renamed/Vol 3.edit.mokuro").exists());

    fake.reader_delete(&format!("{ROOT}/Renamed"));
    store.feed().poll_now();
    eventually("the corrections go with their folder", || {
        !overlay("Renamed").exists()
    })
    .await;
}

/// Bunko's own merge of two same-named folders (dedup) moves the younger one's
/// volumes into the canonical folder under the same path: every account's
/// corrections of them stay valid, and are served and listed beside them after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrections_survive_a_duplicate_folder_merge() {
    let fake = library_fake();
    let root = fake.node_at(ROOT).unwrap().pid;
    let twin = fake.reader_mkdir_in(&root, "Series");
    fake.reader_put_in(&twin.pid, "Vol 3.cbz", b"three");
    fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
        tune(c);
        c.quiet = Duration::from_millis(300);
        c.merge_interval = Duration::from_millis(50);
    }
    let e = env_tuned(LibraryBackend::GDrive, Some(fake.clone()), quick).await;
    let overlay = e.users("other/edits/Series");
    std::fs::create_dir_all(&overlay).unwrap();
    for vol in ["Vol 1", "Vol 3"] {
        std::fs::write(overlay.join(format!("{vol}.edit.mokuro")), correction(vol)).unwrap();
    }
    let f2 = fake.clone();
    eventually("the emptied twin goes to the trash", || {
        f2.trashed_log().contains(&twin.pid)
    })
    .await;
    let list = e.propfind("other", "/mokuro-reader/Series/", "1").await;
    for vol in ["Vol%201", "Vol%203"] {
        assert!(list.contains(&format!("{vol}.edit.mokuro")), "{list}");
        let (status, body) = e
            .get("other", &format!("/mokuro-reader/Series/{vol}.edit.mokuro"))
            .await;
        assert_eq!(status, 200);
        assert_eq!(body, correction(&vol.replace("%20", " ")));
    }
}

fn no_poll(c: &mut bunko_remote::RemoteStoreConfig) {
    tune(c);
    c.poll_active = Duration::from_secs(3600);
    c.poll_idle = Duration::from_secs(3600);
}

/// The first bridge request turns the feed active and polls at once (0.8 §5.3): make
/// one and wait for that poll, so a change made after it stays behind the index (the
/// next poll is an hour away).
async fn bridge_polled(e: &Env, fake: &FakeBackend) {
    let pages = fake.change_pages();
    let (status, _) = e.get("boss", "/mokuro-reader/Series/Vol%201.cbz").await;
    assert_eq!(status, 200);
    eventually("the poll the first bridge request makes", || {
        fake.change_pages() > pages
    })
    .await;
}

/// A cloud-direct reader rewrites the owner's positions.json behind Bunko's index, on a
/// provider with no pinned reads (WebDAV): the owner's GET, which sent no precondition,
/// is never a 412. It answers 503 with a short Retry-After while Bunko reads the
/// library again, and the new bytes after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_changed_behind_the_index_is_a_retry_not_a_412() {
    let fake = Arc::new(FakeBackend::webdav_plain());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    fake.reader_put(&format!("{ROOT}/positions.json"), b"{\"v\":1}");
    let e = env_tuned(LibraryBackend::WebDav, Some(fake.clone()), no_poll).await;
    bridge_polled(&e, &fake).await;
    fake.reader_put(&format!("{ROOT}/positions.json"), b"{\"v\":2}");
    let resp = e
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/mokuro-reader/positions.json")
                .header("host", "localhost:8080")
                .header("authorization", basic("owner"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = e.get("owner", "/mokuro-reader/positions.json").await;
        if status == 200 {
            assert_eq!(body, b"{\"v\":2}");
            break;
        }
        assert_eq!(status, 503);
        assert!(Instant::now() < until, "the new version is read");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The lines a `tracing` subscriber writes.
#[derive(Clone, Default)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A 4xx answer the storage's error caused: the log has the storage's own message once,
/// whoever asked, and only an admin's answer says it. A GET (404) and a PUT over a file
/// that changed behind the index (412).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_cause_of_a_4xx_is_logged_and_said_to_an_admin_only() {
    const OWN: &str = "the provider's own words (E42)";
    let fake = Arc::new(FakeBackend::webdav_plain());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    fake.reader_put(&format!("{ROOT}/Series/notes.txt"), b"one");
    let e = env_tuned(LibraryBackend::WebDav, Some(fake.clone()), no_poll).await;
    e.services
        .db
        .create_user("editor", "pass1234", Role::Editor, UserStatus::Active, "")
        .unwrap();
    bridge_polled(&e, &fake).await;
    let ask = |user: &'static str, method: &'static str, etag: Option<String>| {
        let mut b = Request::builder()
            .method(method)
            .uri("/mokuro-reader/Series/notes.txt")
            .header("host", "localhost:8080");
        if !user.is_empty() {
            b = b.header("authorization", basic(user));
        }
        if let Some(etag) = etag {
            b = b.header("if-match", etag);
        }
        let body = if method == "PUT" { "mine" } else { "" };
        let req = b.header("content-length", body.len());
        let app = e.app.clone();
        async move {
            let resp = app.oneshot(req.body(Body::from(body)).unwrap()).await;
            let resp = resp.unwrap();
            let status = resp.status().as_u16();
            let etag = resp.headers().get("etag").cloned();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let etag = etag.map(|v| v.to_str().unwrap().to_owned());
            (status, etag, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    let own = || bunko_remote::BErr::Fatal(OWN.into());
    let log = Log::default();
    let to = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || to.clone())
        .finish();
    // With one subscriber, `tracing` asks only the thread that reaches a line first
    // whether it is wanted, and another test's may be that one; with two it asks both.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let _logged = tracing::subscriber::set_default(subscriber);
    let causes = |start: &str| {
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        let lines = log.lines().filter(|l| l.contains(start));
        lines.map(str::to_owned).collect::<Vec<_>>()
    };

    for (n, user) in ["", "editor", "boss"].into_iter().enumerate() {
        fake.fail_next(bunko_remote::fake::FakeOp::Read, own());
        let (status, _, page) = ask(user, "GET", None).await;
        assert_eq!(status, 404, "{user}: {page}");
        assert!(page.contains("the library storage could not read this file"));
        assert_eq!(page.contains("(E42)"), user == "boss", "{user}: {page}");
        let lines = causes("[WEBDAV] GET ");
        assert_eq!(lines.len(), n + 1, "{lines:?}");
        assert!(lines[n].contains("answered 404") && lines[n].contains(OWN));
    }

    let (status, etag, _) = ask("editor", "HEAD", None).await;
    assert_eq!(status, 200);
    fake.reader_put(&format!("{ROOT}/Series/notes.txt"), b"theirs");
    let (status, _, verdict) = ask("editor", "PUT", etag).await;
    assert_eq!(status, 412, "{verdict}");
    let verdict: Value = serde_json::from_str(&verdict).unwrap();
    assert_eq!(
        verdict["detail"],
        "The upload was not stored: the file changed in the library storage."
    );
    let lines = causes("[WEBDAV] PUT ");
    assert_eq!(lines.len(), 1, "{lines:?}");
    let (_, cause) = lines[0]
        .split_once("the file changed in the library storage: ")
        .expect("the store's own message");
    assert!(lines[0].contains("answered 412") && !cause.is_empty());
}

/// An upload to a folder that refuses writes is a 503 to try again later. Only an admin's
/// answer says what the storage answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_to_a_refusing_folder_says_the_storages_answer_to_an_admin_only() {
    let fake = Arc::new(FakeBackend::webdav_plain());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    let e = env_tuned(LibraryBackend::WebDav, Some(fake.clone()), |c| {
        no_poll(c);
        c.retry_base = std::time::Duration::from_millis(1);
    })
    .await;
    e.services
        .db
        .create_user("editor", "pass1234", Role::Editor, UserStatus::Active, "")
        .unwrap();
    bridge_polled(&e, &fake).await;
    fake.refuse_writes_in(&[&format!("{ROOT}/Series")]);
    for user in ["editor", "boss"] {
        let req = Request::builder()
            .method("PUT")
            .uri("/mokuro-reader/Series/notes.txt")
            .header("host", "localhost:8080")
            .header("authorization", basic(user))
            .header("content-length", 4)
            .body(Body::from("mine"))
            .unwrap();
        let resp = e.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status().as_u16(), 503, "{user}");
        assert!(resp.headers().contains_key("retry-after"), "{user}");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let verdict: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(verdict["retry"], true, "{user}: {verdict}");
        let detail = verdict["detail"].as_str().unwrap();
        assert!(
            detail.starts_with("The upload was not stored: the library storage is unavailable"),
            "{user}: {detail}"
        );
        assert_eq!(detail.contains("(403)"), user == "boss", "{user}: {detail}");
    }
}

/// A COPY whose source changed behind the index is the same retry as a GET: the client
/// sent no precondition, so it answers 503 with a short Retry-After, never 412, and
/// copies the new bytes once Bunko has listed the library again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_of_a_file_changed_behind_the_index_is_a_retry_not_a_412() {
    let fake = Arc::new(FakeBackend::webdav_plain());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    fake.reader_put(&format!("{ROOT}/Series/notes.txt"), b"one");
    let e = env_tuned(LibraryBackend::WebDav, Some(fake.clone()), no_poll).await;
    bridge_polled(&e, &fake).await;
    fake.reader_put(&format!("{ROOT}/Series/notes.txt"), b"two");
    let copy = || {
        Request::builder()
            .method("COPY")
            .uri("/mokuro-reader/Series/notes.txt")
            .header("host", "localhost:8080")
            .header("authorization", basic("boss"))
            .header(
                "destination",
                "http://localhost:8080/mokuro-reader/Series/notes-copy.txt",
            )
            .body(Body::empty())
            .unwrap()
    };
    let resp = e.app.clone().oneshot(copy()).await.unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let resp = e.app.clone().oneshot(copy()).await.unwrap();
        let status = resp.status().as_u16();
        if matches!(status, 201 | 204) {
            break;
        }
        assert_eq!(status, 503);
        assert!(Instant::now() < until, "the new version is copied");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (status, body) = e.get("boss", "/mokuro-reader/Series/notes-copy.txt").await;
    assert_eq!((status, body), (200, b"two".to_vec()));
}

/// A file over the blob cache's 4 MiB streams from ranged reads, so its first read only
/// happens once the body is asked for. It is made before the headers go out: a large
/// file changed behind the index answers 503 with a short Retry-After like a small
/// one, not a 200 whose body breaks off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_file_changed_behind_the_index_is_a_retry_before_any_header() {
    let fake = Arc::new(FakeBackend::webdav_plain());
    let big = |b: u8| vec![b; 5 << 20];
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), b"volume");
    fake.reader_put(&format!("{ROOT}/Series/big.bin"), &big(1));
    let e = env_tuned(LibraryBackend::WebDav, Some(fake.clone()), no_poll).await;
    bridge_polled(&e, &fake).await;
    fake.reader_put(&format!("{ROOT}/Series/big.bin"), &big(2));
    let resp = e
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/mokuro-reader/Series/big.bin")
                .header("host", "localhost:8080")
                .header("authorization", basic("boss"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(
        resp.headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = e.get("boss", "/mokuro-reader/Series/big.bin").await;
        if status == 200 {
            assert!(body == big(2), "the new version, whole");
            break;
        }
        assert_eq!(status, 503);
        assert!(Instant::now() < until, "the new version is read");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// In a cloud library too: an archive only the filename fold makes `X.<layer>.cbz`
/// (`X.ed\u{200B}it.cbz`) is created by nobody, so once `X.cbz` is there every account's
/// correction of `X` (the cloud-root owner's in the cloud folder, the others' here) and
/// its controller's curated publish are written. Beside one made in the cloud, the
/// accounts whose corrections stay on this disk are never refused for it either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_archive_the_fold_ties_to_a_layer_never_blocks_that_layer_in_the_cloud() {
    fn enc(path: &str) -> String {
        const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ');
        percent_encoding::utf8_percent_encode(path, SET).to_string()
    }
    let cases = [
        ("X.ed\u{200B}it.cbz", "X.edit.mokuro"),
        ("X.ed\u{131}t.cbz", "X.edit.mokuro"),
        ("X.edit-\u{200B}2.cbz", "X.edit-2.mokuro"),
        ("X.cura\u{200B}ted.cbz", "X.curated.mokuro"),
    ];
    let fake = library_fake();
    // Shared folders, made in the cloud: anyone may add to them.
    for i in 0..cases.len() {
        fake.reader_put(&format!("{ROOT}/U{i}/notes.txt"), b"shared");
    }
    fake.reader_put(&format!("{ROOT}/H/X.ed\u{200B}it.cbz"), &cbz(1));
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    for name in ["alice", "bob"] {
        e.services
            .db
            .create_user(name, "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
    }
    let put = |user: &'static str, path: String, body: Vec<u8>| {
        let e = &e;
        async move {
            let (status, body) = e.req(Some(user), "PUT", &enc(&path), &[], &body).await;
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    for (i, (archive, layer)) in cases.iter().enumerate() {
        let folder = format!("/mokuro-reader/U{i}");
        let (status, body) = put("bob", format!("{folder}/{archive}"), cbz(1)).await;
        assert_eq!(status, 409, "bob PUT {archive:?}: {body}");
        assert!(body.contains("ambiguous-name"), "{body}");
        let (status, body) = put("alice", format!("{folder}/X.cbz"), cbz(1)).await;
        assert_eq!(status, 201, "alice PUT X.cbz: {body}");
        let path = format!("{folder}/{layer}");
        let users: &[&'static str] = if layer.contains("curated") {
            &["alice"]
        } else {
            &["owner", "other", "alice", "bob"]
        };
        for user in users {
            let mine = format!(r#"{{"pages":[],"by":"{user}"}}"#).into_bytes();
            let (status, body) = put(user, path.clone(), mine.clone()).await;
            assert!(
                matches!(status, 201 | 204),
                "{user} PUT {path:?} after {archive:?}: {status} {body}"
            );
            assert_eq!(
                e.get(user, &enc(&path)).await,
                (200, mine),
                "{user} {path:?}"
            );
        }
    }
    // Beside one made in the cloud: the corrections kept on this disk.
    let (status, body) = put("alice", "/mokuro-reader/H/X.cbz".into(), cbz(1)).await;
    assert_eq!(status, 201, "alice PUT H/X.cbz: {body}");
    for user in ["other", "alice", "bob"] {
        let mine = format!(r#"{{"pages":[],"by":"{user}"}}"#).into_bytes();
        let path = "/mokuro-reader/H/X.edit.mokuro".to_string();
        let (status, body) = put(user, path.clone(), mine.clone()).await;
        assert!(
            matches!(status, 201 | 204),
            "{user} PUT {path:?}: {status} {body}"
        );
        assert_eq!(e.get(user, &path).await, (200, mine), "{user}");
        assert!(e.users(&format!("{user}/edits/H/X.edit.mokuro")).exists());
    }
}

/// In a cloud library too: one volume name per filename fold, whichever came first
/// (`STRASSE.curated.cbz` and `Straße.cbz` are one volume name), and a pair made in
/// the cloud folder holds both volumes' files while it is read as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_volume_name_per_fold_in_the_cloud() {
    fn enc(path: &str) -> String {
        const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ');
        percent_encoding::utf8_percent_encode(path, SET).to_string()
    }
    let (squat, volume) = ("STRASSE.curated.cbz", "Stra\u{df}e.cbz");
    let fake = library_fake();
    for folder in ["A", "B"] {
        fake.reader_put(&format!("{ROOT}/{folder}/notes.txt"), b"shared");
    }
    for name in [squat, volume] {
        fake.reader_put(&format!("{ROOT}/P/{name}"), &cbz(1));
    }
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    for name in ["alice", "bob"] {
        e.services
            .db
            .create_user(name, "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
    }
    let send = |user: &'static str, method: &'static str, path: String, body: Vec<u8>| {
        let e = &e;
        async move {
            let (status, body) = e.req(Some(user), method, &enc(&path), &[], &body).await;
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    let layer = br#"{"pages":[]}"#.to_vec();
    // The squatter first: the volume is refused, the squatter keeps its archive.
    let (status, body) = send("bob", "PUT", format!("/mokuro-reader/A/{squat}"), cbz(1)).await;
    assert_eq!(status, 201, "bob PUT {squat:?}: {body}");
    let (status, body) = send("alice", "PUT", format!("/mokuro-reader/A/{volume}"), cbz(1)).await;
    assert_eq!(status, 409, "alice PUT {volume:?}: {body}");
    assert!(body.contains("ambiguous-name"), "{body}");
    let (status, body) = send("bob", "DELETE", format!("/mokuro-reader/A/{squat}"), vec![]).await;
    assert_eq!(status, 204, "bob DELETE {squat:?}: {body}");
    // The volume first: the squatter is refused, the volume's layers are written.
    let (status, body) = send("alice", "PUT", format!("/mokuro-reader/B/{volume}"), cbz(1)).await;
    assert_eq!(status, 201, "alice PUT {volume:?}: {body}");
    let (status, body) = send("alice", "PUT", format!("/mokuro-reader/B/{squat}"), cbz(1)).await;
    assert_eq!(status, 409, "alice PUT {squat:?}: {body}");
    assert!(body.contains("ambiguous-name"), "{body}");
    let (status, body) = send(
        "alice",
        "PUT",
        "/mokuro-reader/B/Stra\u{df}e.curated.mokuro".into(),
        layer.clone(),
    )
    .await;
    assert_eq!(status, 201, "alice PUT the curated layer: {body}");
    // A pair made in the cloud: read, never written to.
    for name in [squat, volume] {
        let (status, _) = send("boss", "GET", format!("/mokuro-reader/P/{name}"), vec![]).await;
        assert_eq!(status, 200, "GET {name:?}");
    }
    let (status, body) = send(
        "boss",
        "PUT",
        "/mokuro-reader/P/Stra\u{df}e.curated.mokuro".into(),
        layer.clone(),
    )
    .await;
    assert_eq!(status, 409, "PUT beside the pair: {body}");
    assert!(body.contains("ambiguous-name"), "{body}");
    assert!(
        fake.node_at(&format!("{ROOT}/P/Stra\u{df}e.curated.mokuro"))
            .is_none()
    );
}

/// In a cloud library too, the volume name is the first archive's to land: one that
/// lands while another archive of that volume name is still uploading refuses that
/// upload when it would be published (409 `ambiguous-name`), in either order, and the
/// pairs whose sidecar names only the fold joins (`X.5.cbz` and `X\u{200B}.cbz`,
/// `Q.cura\u{200B}ted.curated.cbz` and `Q.curated.cbz`, a final sigma) are one volume
/// name like the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_name_taken_mid_upload_refuses_the_upload_in_the_cloud() {
    fn enc(path: &str) -> String {
        const SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ');
        percent_encoding::utf8_percent_encode(path, SET).to_string()
    }
    let pairs = [
        ("STRASSE.curated.cbz", "Stra\u{df}e.cbz"),
        ("X.5.cbz", "X\u{200B}.cbz"),
        ("Q.cura\u{200B}ted.curated.cbz", "Q.curated.cbz"),
        (
            "\u{39F}\u{394}\u{39F}\u{3C2}.gcv.cbz",
            "\u{39F}\u{394}\u{39F}\u{3A3}.cbz",
        ),
    ];
    let fake = library_fake();
    for i in 0..pairs.len() {
        for folder in ["A", "B", "C"] {
            fake.reader_put(&format!("{ROOT}/{folder}{i}/notes.txt"), b"shared");
        }
    }
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    for name in ["alice", "bob"] {
        e.services
            .db
            .create_user(name, "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
    }
    let send = |user: &'static str, method: &'static str, path: String, body: Vec<u8>| {
        let e = &e;
        async move {
            let (status, body) = e.req(Some(user), method, &enc(&path), &[], &body).await;
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    // A PUT whose body is held open once the server has read its first bytes.
    type Tx = tokio::sync::mpsc::Sender<Result<axum::body::Bytes, std::io::Error>>;
    let slow = |user: &'static str, path: String, body: Vec<u8>| {
        let app = e.app.clone();
        async move {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let req = Request::builder()
                .method("PUT")
                .uri(enc(&path))
                .header("host", "localhost:8080")
                .header("authorization", basic(user))
                .header("content-length", body.len().to_string())
                .body(Body::from_stream(stream))
                .unwrap();
            let task = tokio::spawn(async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status().as_u16();
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                (status, String::from_utf8_lossy(&bytes).into_owned())
            });
            let third = body.len() / 3;
            let tx: Tx = tx;
            for part in [&body[..third], &body[third..2 * third]] {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    tx.send(Ok(axum::body::Bytes::copy_from_slice(part))),
                )
                .await
                .expect("the upload is read")
                .expect("the upload is not answered before its body");
            }
            let rest = body[2 * third..].to_vec();
            move || async move {
                tx.send(Ok(axum::body::Bytes::from(rest))).await.unwrap();
                drop(tx);
                task.await.unwrap()
            }
        }
    };
    for (i, (squat, volume)) in pairs.iter().enumerate() {
        // The volume mid-upload when the squatter lands.
        let finish = slow("alice", format!("/mokuro-reader/A{i}/{volume}"), cbz(2)).await;
        let (status, body) =
            send("bob", "PUT", format!("/mokuro-reader/A{i}/{squat}"), cbz(1)).await;
        assert_eq!(status, 201, "bob PUT {squat:?}: {body}");
        let (status, body) = finish().await;
        assert_eq!(status, 409, "alice's {volume:?} after {squat:?}: {body}");
        assert!(body.contains("ambiguous-name"), "{body}");
        assert!(fake.node_at(&format!("{ROOT}/A{i}/{volume}")).is_none());
        let (status, body) = send(
            "bob",
            "DELETE",
            format!("/mokuro-reader/A{i}/{squat}"),
            vec![],
        )
        .await;
        assert_eq!(status, 204, "bob DELETE {squat:?}: {body}");
        // The squatter mid-upload (by the admin, who controls everything) when the
        // volume lands; and either way round at once, by name alone.
        let finish = slow("boss", format!("/mokuro-reader/B{i}/{squat}"), cbz(1)).await;
        let (status, body) = send(
            "alice",
            "PUT",
            format!("/mokuro-reader/B{i}/{volume}"),
            cbz(2),
        )
        .await;
        assert_eq!(status, 201, "alice PUT {volume:?}: {body}");
        let (status, body) = finish().await;
        assert_eq!(status, 409, "boss's {squat:?} after {volume:?}: {body}");
        assert!(body.contains("ambiguous-name"), "{body}");
        assert!(fake.node_at(&format!("{ROOT}/B{i}/{squat}")).is_none());
        let stem = volume.strip_suffix(".cbz").unwrap();
        for layer in ["curated", "gcv"] {
            let (status, body) = send(
                "alice",
                "PUT",
                format!("/mokuro-reader/B{i}/{stem}.{layer}.mokuro"),
                br#"{"pages":[]}"#.to_vec(),
            )
            .await;
            assert_eq!(status, 201, "alice PUT her {layer} layer: {body}");
        }
        for (first, second) in [(squat, volume), (volume, squat)] {
            let folder = format!("C{i}");
            let (status, body) = send(
                "boss",
                "PUT",
                format!("/mokuro-reader/{folder}/{first}"),
                cbz(1),
            )
            .await;
            assert_eq!(status, 201, "PUT {first:?}: {body}");
            let (status, body) = send(
                "boss",
                "PUT",
                format!("/mokuro-reader/{folder}/{second}"),
                cbz(1),
            )
            .await;
            assert_eq!(status, 409, "PUT {second:?} after {first:?}: {body}");
            assert!(body.contains("ambiguous-name"), "{body}");
            let (status, body) = send(
                "boss",
                "DELETE",
                format!("/mokuro-reader/{folder}/{first}"),
                vec![],
            )
            .await;
            assert_eq!(status, 204, "DELETE {first:?}: {body}");
        }
    }
}

const SHARE: &str = "/_admin/api/storage/readers";

fn personal_mode(e: &Env) {
    let mut config = e.services.core.config.write();
    config.server.serve_readers = false;
    config.storage.library.progress_user = None;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_moves_only_tracking_and_settings_to_the_acting_admin() {
    let fake = library_fake();
    let files = [
        ("positions.json", b"last page".as_slice()),
        ("profiles.json", b"profiles"),
        ("goals.json", b"goals"),
        ("volume-data.json", b"volume data"),
        ("history/device/2026-10.events", b"events"),
        ("history/device/device.json", b"device"),
        ("history/device/legacy.events", b"legacy"),
    ];
    let edit = correction("personal");
    let keep = [
        ("Series/Vol 1.edit.mokuro", edit.as_slice()),
        ("Series/Vol 1.mokuro", b"ocr"),
        ("Series/profiles.json", b"other"),
        ("history/unrelated.txt", b"other"),
        ("history/device/other.json", b"other"),
        ("history/device/unrelated.events", b"other"),
        ("history/device/book.cbz", b"book"),
    ];
    for (rel, data) in files.into_iter().chain(keep) {
        fake.reader_put(&format!("{ROOT}/{rel}"), data);
    }
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    personal_mode(&e);
    let request = serde_json::json!({"serve_readers":true, "admin_username":"other"});
    let (status, response) = e.admin("PUT", SHARE, request).await;
    assert_eq!(status, 200, "{response}");
    assert!(e.services.core.config.read().server.serve_readers);
    assert!(
        e.services
            .core
            .config
            .read()
            .storage
            .library
            .progress_user
            .is_none()
    );
    for (rel, data) in files {
        assert_eq!(
            std::fs::read(e.users(&format!("boss/{rel}"))).unwrap(),
            data
        );
        let path = format!("/mokuro-reader/{rel}");
        assert_eq!(e.get("boss", &path).await, (200, data.to_vec()));
        assert_eq!(e.get("other", &path).await.0, 404);
    }
    eventually("personal files moved", || {
        files
            .iter()
            .all(|(rel, _)| cloud_bytes(&fake, rel).is_none())
    })
    .await;
    for (rel, data) in keep {
        assert_eq!(cloud_bytes(&fake, rel).unwrap(), data, "{rel}");
    }
    assert!(cloud_bytes(&fake, "Series/Vol 1.cbz").is_some());
    assert!(!e.users("other/positions.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_keeps_unrelated_files_when_copies_match() {
    let e = env(LibraryBackend::Local, None).await;
    personal_mode(&e);
    let lib = e.services.core.layout.library();
    let positions = lib.join("positions.json");
    let private = e.users("boss/positions.json");
    std::fs::create_dir_all(private.parent().unwrap()).unwrap();
    std::fs::write(&private, b"latest").unwrap();
    let extra = e.users("boss/volume-data.json");
    std::fs::write(&extra, b"account only").unwrap();
    std::fs::write(&positions, b"latest").unwrap();
    std::fs::write(lib.join("Goals.json"), b"goals").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&private, lib.join("profiles.json")).unwrap();
    let body = serde_json::json!({"serve_readers":true});
    let (status, result) = e.admin("PUT", SHARE, body.clone()).await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(std::fs::read(&private).unwrap(), b"latest");
    assert_eq!(std::fs::read(&extra).unwrap(), b"account only");
    assert_eq!(std::fs::read(e.users("boss/goals.json")).unwrap(), b"goals");
    assert!(!positions.exists() && !lib.join("Goals.json").exists());
    assert!(!e.users("boss/profiles.json").exists());
    // Submitting an already-hosted setting is not another conversion.
    std::fs::write(&positions, b"other").unwrap();
    assert_eq!(e.admin("PUT", SHARE, body).await.0, 200);
    assert_eq!(std::fs::read(&positions).unwrap(), b"other");
    assert_eq!(std::fs::read(&private).unwrap(), b"latest");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_conflict_replaces_only_the_converting_admin_folder() {
    let fake = library_fake();
    let incoming = [
        ("positions.json", b"current page".as_slice()),
        ("goals.json", b"same"),
        ("history/device/2026-10.events", b"new month"),
    ];
    for (rel, data) in incoming {
        fake.reader_put(&format!("{ROOT}/{rel}"), data);
    }
    let e = env(LibraryBackend::GDrive, Some(fake.clone())).await;
    personal_mode(&e);
    let admin = e.users("boss");
    std::fs::create_dir_all(admin.join("edits/Series")).unwrap();
    std::fs::write(admin.join("edits/Series/V.edit.mokuro"), b"old edit").unwrap();
    std::fs::write(admin.join("profiles.json"), b"old profile").unwrap();
    std::fs::write(admin.join("positions.json"), b"old page").unwrap();
    std::fs::write(admin.join("goals.json"), b"same").unwrap();
    std::fs::create_dir_all(e.users("other")).unwrap();
    let unrelated = e.users("other/positions.json");
    std::fs::write(&unrelated, b"private").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(e.users("other"), admin.join("unrelated-link")).unwrap();
    let (status, response) = e
        .admin("PUT", SHARE, serde_json::json!({"serve_readers":true}))
        .await;
    assert_eq!(status, 200, "{response}");
    assert!(e.services.core.config.read().server.serve_readers);
    assert!(!admin.join("edits").exists());
    assert!(!admin.join("profiles.json").exists());
    assert_eq!(std::fs::read(&unrelated).unwrap(), b"private");
    for (rel, data) in incoming {
        assert_eq!(std::fs::read(admin.join(rel)).unwrap(), data);
        assert_eq!(
            e.get("boss", &format!("/mokuro-reader/{rel}")).await,
            (200, data.to_vec())
        );
    }
    eventually("originals moved", || {
        incoming
            .iter()
            .all(|(rel, _)| cloud_bytes(&fake, rel).is_none())
    })
    .await;
    assert!(cloud_bytes(&fake, "Series/Vol 1.cbz").is_some());
    assert_eq!(
        std::fs::read_dir(e.services.core.layout.users())
            .unwrap()
            .count(),
        2
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversion_does_not_follow_a_linked_account_folder() {
    let e = env(LibraryBackend::Local, None).await;
    personal_mode(&e);
    let source = e.services.core.layout.library().join("profiles.json");
    std::fs::write(&source, b"test").unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), e.users("boss")).unwrap();
    assert_eq!(
        e.admin("PUT", SHARE, serde_json::json!({"serve_readers":true}))
            .await
            .0,
        409
    );
    assert!(source.exists());
    assert!(!outside.path().join("profiles.json").exists());
    assert!(!e.services.core.config.read().server.serve_readers);
}
