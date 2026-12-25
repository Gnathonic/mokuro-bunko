//! A server whose library is in a cloud folder (0.8 configurations b and c), mostly
//! the read side: the in-memory `FakeBackend` holds a series with one OCR'd and one
//! un-OCR'd volume. The bridge WebDAV lists and serves it (ranges included) and maps
//! provider failures to 503 + Retry-After, the catalog lists it, the admin status
//! reports the store, a rename made in the cloud carries the DB rows along, a store
//! that needs a sign-in holds the queue, and a local OCR claim reads a spooled copy of
//! the archive and installs into the cloud (or, refused, goes back to the queue
//! unrecorded). The scheduler keeps a cloud volume's failure records across scans,
//! and learns its page formats on a helper thread. The whole server's write side is
//! `cloud_e2e.rs`.

// Fixtures are checked with std::fs on purpose (the spool is a real local file).
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_proto::{Event, Op};
use bunko_remote::fake::FakeBackend;
use bunko_server::app::{ServeOptions, Services, assemble};
use bunko_server::ocr::sched::{Exec, Msg, SchedDeps, Scheduler};
use bunko_server::ocr::types::{FileFacts, Job, LibraryFacts};
use http::{Request, StatusCode};
use ocr_common::{exit, layer, primary, ready, settings, started};
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";

/// A `.cbz` of `pages` stored members of `size` bytes each (stored: the archive is
/// exactly that large, so a 5 MiB page makes an archive past the small-file cache).
fn cbz(pages: usize, size: usize) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        z.start_file(format!("{:03}.jpg", i + 1), opts).unwrap();
        let body: Vec<u8> = (0..size).map(|k| ((k * 31 + i * 7) % 251) as u8).collect();
        z.write_all(&body).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn mokuro(uuid: &str, pages: usize) -> Vec<u8> {
    let pages: Vec<serde_json::Value> = (0..pages)
        .map(|i| {
            serde_json::json!({"img_path": format!("{:03}.jpg", i + 1), "img_width": 10, "img_height": 10, "blocks": []})
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "version": "0.2.5",
        "title": "Series",
        "title_uuid": "t-uuid",
        "volume": "Vol 1",
        "volume_uuid": uuid,
        "pages": pages,
    }))
    .unwrap()
}

struct Library {
    vol1: Vec<u8>,
    vol1_mokuro: Vec<u8>,
    vol2: Vec<u8>,
}

/// The reader's folder: `Series/Vol 1.cbz` (large) with its `.mokuro`, and
/// `Series/Vol 2.cbz` with none.
fn fake_library() -> (Arc<FakeBackend>, Library) {
    let fake = Arc::new(FakeBackend::drive_like());
    let lib = Library {
        vol1: cbz(1, 5 << 20),
        vol1_mokuro: mokuro("vol-1-uuid", 1),
        vol2: cbz(3, 1000),
    };
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &lib.vol1);
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), &lib.vol1_mokuro);
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &lib.vol2);
    (fake, lib)
}

fn cloud_config(base: PathBuf, serve_readers: bool) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.storage.library.backend = LibraryBackend::GDrive;
    c.server.serve_readers = serve_readers;
    c.catalog.enabled = true;
    c.catalog.enrich_community = false;
    c
}

struct Env {
    dir: tempfile::TempDir,
    services: Services,
    app: Router,
    lib: Library,
}

fn basic(user: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"))
    )
}

struct Resp {
    status: StatusCode,
    headers: http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

impl Env {
    async fn new(serve_readers: bool) -> Env {
        let (fake, lib) = fake_library();
        Env::with_fake(fake, lib, serve_readers).await
    }

    async fn with_fake(fake: Arc<FakeBackend>, lib: Library, serve_readers: bool) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        bunko_server::storage::testing::register(&base, fake);
        let config = cloud_config(base, serve_readers);
        let opts = ServeOptions::default();
        let services = Services::new(config, None, &opts).unwrap();
        for (name, role) in [
            ("reader", Role::Registered),
            ("boss", Role::Admin),
            ("gpu", Role::Processor),
            ("alice", Role::Registered),
        ] {
            services
                .db
                .create_user(name, "pass1234", role, UserStatus::Active, "")
                .unwrap();
        }
        let storage = services.storage.clone().expect("a cloud library");
        assert!(storage.connected(), "{:?}", storage.problem());
        let steady =
            bunko_core::mem::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
                .await
                .unwrap();
        assert!(steady, "the first sync finishes");
        let app = assemble(&services, &opts);
        Env {
            dir,
            services,
            app,
            lib,
        }
    }

    fn fake(&self) -> &Arc<bunko_remote::RemoteStore<FakeBackend>> {
        self.services
            .storage
            .as_ref()
            .unwrap()
            .fake_store()
            .expect("the fake store")
    }

    async fn send(&self, req: Request<Body>) -> Resp {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        Resp {
            status,
            headers,
            body,
        }
    }

    async fn request(
        &self,
        user: Option<&str>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Resp {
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
        self.send(b.body(Body::empty()).unwrap()).await
    }
}

/// Wait (polling) until `f` holds.
async fn eventually(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bridge_lists_and_streams_a_cloud_library() {
    let env = Env::new(true).await;
    let layout_root = env.services.core.layout.library();
    let store = env.services.storage.as_ref().unwrap();
    assert_eq!(layout_root, store.root);
    assert!(
        layout_root.starts_with(env.dir.path().join("storage/cloud")),
        "{}",
        layout_root.display()
    );
    assert!(
        !layout_root.exists(),
        "the synthetic root is never created on disk"
    );
    assert!(!env.dir.path().join("storage/library").exists());

    // PROPFIND from the index.
    let listing = env
        .request(
            Some("reader"),
            "PROPFIND",
            "/mokuro-reader/Series/",
            &[("depth", "1")],
        )
        .await;
    assert_eq!(
        listing.status,
        StatusCode::MULTI_STATUS,
        "{}",
        listing.text()
    );
    let xml = listing.text();
    for name in ["Vol%201.cbz", "Vol%201.mokuro", "Vol%202.cbz"] {
        assert!(xml.contains(name), "{name} in {xml}");
    }
    let root = env
        .request(
            Some("reader"),
            "PROPFIND",
            "/mokuro-reader/",
            &[("depth", "1")],
        )
        .await;
    assert_eq!(root.status, StatusCode::MULTI_STATUS);
    assert!(
        root.text().contains("/mokuro-reader/Series/"),
        "{}",
        root.text()
    );

    // GET streams the large archive whole, with validators.
    let url = "/mokuro-reader/Series/Vol%201.cbz";
    let full = env.request(Some("reader"), "GET", url, &[]).await;
    assert_eq!(full.status, StatusCode::OK);
    assert_eq!(full.body.len(), env.lib.vol1.len());
    assert!(full.body == env.lib.vol1, "the archive's bytes");
    assert_eq!(full.header("accept-ranges"), Some("bytes"));
    assert!(full.header("x-accel-redirect").is_none());
    let etag = full.header("etag").expect("an ETag").to_string();
    let size = env.lib.vol1.len();
    // The ETag the OCR scheduler names in a volume op (a processor matches the copy it
    // kept for a volume's next job by it) is the one a GET serves.
    let meta = bunko_store::fs::metadata(layout_root.join("Series/Vol 1.cbz")).unwrap();
    assert_eq!(etag, bunko_dav::strong_file_etag(&meta));

    // Range, and If-Range against the ETag.
    let part = env
        .request(
            Some("reader"),
            "GET",
            url,
            &[("range", "bytes=4000000-4000099")],
        )
        .await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        part.header("content-range"),
        Some(format!("bytes 4000000-4000099/{size}").as_str())
    );
    assert!(part.body == env.lib.vol1[4_000_000..4_000_100]);
    let held = env
        .request(
            Some("reader"),
            "GET",
            url,
            &[("range", "bytes=10-19"), ("if-range", &etag)],
        )
        .await;
    assert_eq!(held.status, StatusCode::PARTIAL_CONTENT);
    assert!(held.body == env.lib.vol1[10..20]);
    let stale = env
        .request(
            Some("reader"),
            "GET",
            url,
            &[("range", "bytes=10-19"), ("if-range", "\"1.000000-1\"")],
        )
        .await;
    assert_eq!(
        stale.status,
        StatusCode::OK,
        "a stale If-Range gets the whole file"
    );
    assert_eq!(stale.body.len(), size);
    let tail = env
        .request(Some("reader"), "GET", url, &[("range", "bytes=-5")])
        .await;
    assert_eq!(tail.status, StatusCode::PARTIAL_CONTENT);
    assert!(tail.body == env.lib.vol1[size - 5..]);
    let not_modified = env
        .request(Some("reader"), "GET", url, &[("if-none-match", &etag)])
        .await;
    assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);

    // A small file (the sidecar) comes from the blob cache.
    let sidecar = env
        .request(
            Some("reader"),
            "GET",
            "/mokuro-reader/Series/Vol%201.mokuro",
            &[],
        )
        .await;
    assert_eq!(sidecar.status, StatusCode::OK);
    assert!(sidecar.body == env.lib.vol1_mokuro);
    let small = env
        .request(
            Some("reader"),
            "GET",
            "/mokuro-reader/Series/Vol%202.cbz",
            &[("range", "bytes=0-3")],
        )
        .await;
    assert_eq!(small.status, StatusCode::PARTIAL_CONTENT);
    assert!(small.body == env.lib.vol2[..4]);

    // The catalog lists the series (from the index).
    let catalog = env.request(None, "GET", "/catalog/api/library", &[]).await;
    assert_eq!(catalog.status, StatusCode::OK, "{}", catalog.text());
    let v: serde_json::Value = serde_json::from_slice(&catalog.body).unwrap();
    let series = v["series"].as_array().unwrap();
    assert_eq!(series.len(), 1, "{v}");
    assert_eq!(series[0]["name"], "Series");
    assert_eq!(series[0]["volume_count"], 2);
    let page = env
        .request(None, "GET", "/catalog/api/series?name=Series", &[])
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    assert!(page.text().contains("Vol 2"), "{}", page.text());

    // The admin status reports the store.
    let status = env
        .request(Some("boss"), "GET", "/_admin/api/status", &[])
        .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    let v: serde_json::Value = serde_json::from_slice(&status.body).unwrap();
    let st = &v["library"]["storage"];
    assert_eq!(st["backend"], "gdrive");
    assert_eq!(st["folder"], "mokuro-reader");
    assert_eq!(st["connected"], true);
    assert_eq!(st["health"]["state"], "online");
    assert_eq!(st["engine"], "steady");
    assert_eq!(st["pairing"], "release");
    assert!(st["cache"]["blobs"].as_u64().unwrap() >= 1, "{st}");
    assert_eq!(v["volume_count"], 1);
}

/// A whole-archive GET (what a remote OCR processor's fetch is) costs the provider one
/// download, made from the first read: not sixteen one-block reads first, each a
/// round trip on Drive, before the body is known to be read straight through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_archive_get_is_one_provider_download() {
    let env = Env::new(true).await;
    let fake = env.fake().backend().clone();
    let pid = fake
        .node_at(&format!("{ROOT}/Series/Vol 1.cbz"))
        .unwrap()
        .pid;
    // Let the startup's background readers finish first.
    let mut seen = usize::MAX;
    loop {
        let n = fake.read_log().len();
        if n == seen {
            break;
        }
        seen = n;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    fake.reset_calls();
    let url = "/mokuro-reader/Series/Vol%201.cbz";
    let full = env.request(Some("gpu"), "GET", url, &[]).await;
    assert_eq!(full.status, StatusCode::OK);
    assert!(full.body == env.lib.vol1, "the archive's bytes");
    let reads: Vec<_> = fake
        .read_log()
        .into_iter()
        .filter(|r| r.pid == pid)
        .collect();
    assert_eq!(reads.len(), 1, "{reads:?}");
    assert_eq!(reads[0].range, None, "the whole file: {reads:?}");
}

/// Spec §3.5: a lapsed sign-in answers the bridge client 503 (never 401), and the
/// governor then holds every provider call until the admin signs in again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lapsed_sign_in_answers_503_and_holds_provider_calls() {
    use bunko_remote::BErr;
    use bunko_remote::fake::FakeOp;
    let env = Env::new(true).await;
    let fake = env.fake().backend().clone();
    let url = "/mokuro-reader/Series/Vol%202.cbz";
    fake.fail_next(FakeOp::Read, BErr::AuthRevoked);
    let r = env.request(Some("reader"), "GET", url, &[]).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("300"));
    assert!(r.text().contains("sign-in"), "{}", r.text());
    // Until a new sign-in, no request reaches the provider.
    fake.reset_calls();
    let r = env.request(Some("reader"), "GET", url, &[]).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(fake.calls(FakeOp::Read), 0);
}

/// Spec §3.5 / §5.11: throttling answers 503 with the provider's Retry-After, and the
/// pause holds later interactive calls instead of hammering the provider.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throttling_answers_503_with_the_providers_retry_after() {
    use bunko_remote::BErr;
    use bunko_remote::fake::FakeOp;
    let env = Env::new(true).await;
    let fake = env.fake().backend().clone();
    let url = "/mokuro-reader/Series/Vol%202.cbz";
    fake.fail_next(FakeOp::Read, BErr::Throttled(Some(Duration::from_secs(42))));
    let r = env.request(Some("reader"), "GET", url, &[]).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.header("retry-after"), Some("42"));
    fake.reset_calls();
    let r = env.request(Some("reader"), "GET", url, &[]).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    let after: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!(after <= 42 && after > 0, "{after}");
    assert_eq!(fake.calls(FakeOp::Read), 0, "paused: no provider call");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_readers_only_processors_fetch_cloud_archives() {
    let env = Env::new(false).await;
    assert_eq!(
        env.request(None, "GET", "/catalog/api/library", &[])
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        env.request(
            Some("reader"),
            "PROPFIND",
            "/mokuro-reader/",
            &[("depth", "1")]
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        env.request(
            Some("reader"),
            "GET",
            "/mokuro-reader/Series/Vol%202.cbz",
            &[]
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    // A processor's archive fetch (PROTOCOL.md step 5), resumed with a range.
    let got = env
        .request(Some("gpu"), "GET", "/mokuro-reader/Series/Vol%201.cbz", &[])
        .await;
    assert_eq!(got.status, StatusCode::OK);
    assert!(got.body == env.lib.vol1);
    let etag = got.header("etag").unwrap().to_string();
    let resumed = env
        .request(
            Some("gpu"),
            "GET",
            "/mokuro-reader/Series/Vol%201.cbz",
            &[("range", "bytes=5000000-"), ("if-range", &etag)],
        )
        .await;
    assert_eq!(resumed.status, StatusCode::PARTIAL_CONTENT);
    assert!(resumed.body == env.lib.vol1[5_000_000..]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_made_in_the_cloud_moves_the_db_rows() {
    let env = Env::new(true).await;
    let db = env.services.db.clone();
    db.record_volume_upload("Series/Vol 2.cbz", "alice")
        .unwrap();
    db.record_volume_upload("Series/Vol 1.cbz", "alice")
        .unwrap();
    db.record_ocr_sidecar(&bunko_db::OcrSidecar {
        sidecar_path: "Series/Vol 1.mokuro".into(),
        volume_key: "Series/Vol 1.cbz".into(),
        generation_id: "g-1".into(),
        generation_name: "default".into(),
        machine: "local".into(),
        ..Default::default()
    })
    .unwrap();
    let fake = env.fake().clone();
    // A whole-tree listing, cached (fresh for minutes).
    let tree = || {
        env.request(
            Some("reader"),
            "PROPFIND",
            "/mokuro-reader/",
            &[("depth", "infinity")],
        )
    };
    let before = tree().await;
    assert_eq!(before.status, StatusCode::MULTI_STATUS);
    assert!(before.text().contains("Vol%202.cbz"));

    // A file rename in the reader.
    fake.backend().reader_rename(
        &format!("{ROOT}/Series/Vol 2.cbz"),
        &format!("{ROOT}/Series/Vol 2b.cbz"),
    );
    fake.feed().poll_now();
    eventually(
        "the volume's owner to follow the rename",
        Duration::from_secs(10),
        || {
            db.get_volume_owner("Series/Vol 2b.cbz")
                .ok()
                .flatten()
                .as_deref()
                == Some("alice")
        },
    )
    .await;
    assert_eq!(db.get_volume_owner("Series/Vol 2.cbz").unwrap(), None);
    // The store's event dropped the cached listing.
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let after = tree().await.text();
        if after.contains("Vol%202b.cbz") && !after.contains("Vol%202.cbz") {
            break;
        }
        assert!(
            Instant::now() < until,
            "the cached listing is stale: {after}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A folder rename carries every volume and sidecar row.
    fake.backend()
        .reader_rename(&format!("{ROOT}/Series"), &format!("{ROOT}/Renamed"));
    fake.feed().poll_now();
    eventually(
        "the folder's rows to follow the rename",
        Duration::from_secs(10),
        || {
            db.get_volume_owner("Renamed/Vol 1.cbz")
                .ok()
                .flatten()
                .as_deref()
                == Some("alice")
                && db
                    .get_volume_owner("Renamed/Vol 2b.cbz")
                    .ok()
                    .flatten()
                    .as_deref()
                    == Some("alice")
                // The sidecar rows follow in their own step.
                && db
                    .get_ocr_sidecar("Renamed/Vol 1.mokuro")
                    .ok()
                    .flatten()
                    .is_some()
                && db
                    .get_ocr_sidecar("Series/Vol 1.mokuro")
                    .ok()
                    .flatten()
                    .is_none()
        },
    )
    .await;
    // The bridge sees the new spelling.
    let listing = env
        .request(
            Some("reader"),
            "PROPFIND",
            "/mokuro-reader/Renamed/",
            &[("depth", "1")],
        )
        .await;
    assert_eq!(listing.status, StatusCode::MULTI_STATUS);
    assert!(
        listing.text().contains("Vol%202b.cbz"),
        "{}",
        listing.text()
    );
}

/// The library services start once the store is in sync; the cover loop works from the
/// store's events (no periodic walk), records a cover-less archive locally (D14: no
/// `.nocover` file in the cloud), and nothing appears on disk under the synthetic root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn library_services_start_on_the_synced_store_and_record_nocover_locally() {
    let (fake, lib) = fake_library();
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    z.start_file("readme.txt", zip::write::SimpleFileOptions::default())
        .unwrap();
    z.write_all(b"no pictures here").unwrap();
    fake.reader_put(
        &format!("{ROOT}/Solo/NoPics.cbz"),
        &z.finish().unwrap().into_inner(),
    );
    let env = Env::with_fake(fake, lib, true).await;
    let stop = tokio_util::sync::CancellationToken::new();
    let running = bunko_server::app::start_library_services(&env.services, stop.clone());
    let root = env.services.core.layout.library();
    let record = root.parent().unwrap().join("nocover.json");
    eventually(
        "the missing cover recorded",
        Duration::from_secs(20),
        || std::fs::read_to_string(&record).is_ok_and(|t| t.contains("Solo/NoPics.cbz")),
    )
    .await;
    assert!(
        env.fake()
            .backend()
            .node_at(&format!("{ROOT}/Solo/NoPics.nocover"))
            .is_none(),
        "no marker file in the cloud"
    );
    assert!(!root.exists(), "nothing on disk under the synthetic root");
    assert!(!env.services.library.is_stopped());
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .expect("the services stop with the token")
        .unwrap();
}

/// No sign-in yet: the server still starts, with an empty library, and the admin
/// status says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconnected_cloud_library_serves_an_empty_library() {
    let dir = tempfile::tempdir().unwrap();
    let config = cloud_config(dir.path().join("storage"), true);
    let opts = ServeOptions::default();
    let services = Services::new(config, None, &opts).unwrap();
    services
        .db
        .create_user("boss", "pass1234", Role::Admin, UserStatus::Active, "")
        .unwrap();
    let storage = services.storage.clone().unwrap();
    assert!(!storage.connected());
    let app = assemble(&services, &opts);
    let get = |method: &str, path: &str| {
        Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:8080")
            .header("authorization", basic("boss"))
            .header("depth", "1")
            .body(Body::empty())
            .unwrap()
    };
    let r = app
        .clone()
        .oneshot(get("PROPFIND", "/mokuro-reader/"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::MULTI_STATUS);
    let r = app
        .clone()
        .oneshot(get("GET", "/_admin/api/status"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let st = &v["library"]["storage"];
    assert_eq!(st["connected"], false, "{st}");
    assert_eq!(st["health"]["state"], "needs-reauth");
    assert!(
        st["problem"]
            .as_str()
            .is_some_and(|p| p.contains("library connect gdrive")),
        "{st}"
    );
    assert!(!dir.path().join("storage/library").exists());
}

/// A cloud library opened and mounted outside a server, with the scheduler's deps.
struct CloudSched {
    _dir: tempfile::TempDir,
    layout: bunko_core::StorageLayout,
    remote: Arc<bunko_remote::RemoteStore<FakeBackend>>,
    _mount: bunko_store::MountGuard,
    _handle: Arc<bunko_server::storage::StoreHandle>,
}

fn cloud_sched() -> CloudSched {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let (fake, _) = fake_library();
    bunko_server::storage::testing::register(&base, fake);
    let config = cloud_config(base, true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();
    CloudSched {
        _dir: dir,
        layout,
        remote,
        _mount: mount,
        _handle: handle,
    }
}

fn sched_over(layout: &bunko_core::StorageLayout, exec: Exec) -> Scheduler {
    sched_with(layout, exec, Arc::new(FileFacts)).0
}

/// [`sched_over`] with the library facts given, and its clock.
fn sched_with(
    layout: &bunko_core::StorageLayout,
    exec: Exec,
    facts: Arc<dyn LibraryFacts>,
) -> (Scheduler, Arc<bunko_sched::rate::ManualClock>) {
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(ocr_common::t0()));
    let sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts,
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec,
            upgrade: None,
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        settings(vec![primary()]),
    );
    (sched, clock)
}

/// Wait (blocking) until `f` holds.
fn eventually_sync(what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Spec §8: on a remote store an arrival is judged on a helper thread (it reads the
/// zip directory over the network); the actor answers at once and takes the verdict
/// when it comes back.
#[test]
fn remote_arrivals_are_judged_off_the_actor() {
    let c = cloud_sched();
    let fake = c.remote.backend();
    fake.reader_put(&format!("{ROOT}/Series/Vol 3.cbz"), &cbz(2, 100));
    c.remote.feed().poll_now();
    let vol3 = c.layout.library().join("Series/Vol 3.cbz");
    eventually_sync("the new archive in the index", || {
        bunko_store::fs::is_file(&vol3)
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let mut sched = sched_over(&c.layout, Exec::Threads(tx));
    fake.set_latency(Duration::from_millis(300));
    let t = Instant::now();
    sched.handle(Msg::ArchiveArrived(vol3.clone()));
    assert!(
        t.elapsed() < Duration::from_millis(250),
        "the actor did not wait for the network ({:?})",
        t.elapsed()
    );
    assert!(!sched.owed.volumes.contains_key("Series/Vol 3.cbz"));
    let msg = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the verdict");
    assert!(matches!(msg, Msg::ArrivalJudged { .. }), "{msg:?}");
    sched.handle(msg);
    let v = &sched.owed.volumes["Series/Vol 3.cbz"];
    assert_eq!(v.pages, Some(2), "the page count came with it");
    assert_eq!(v.rows.len(), 1);
}

/// Finding: until a cloud arrival's judgement came back, the scheduler did not know
/// the volume, and its manifest said `pending: []`, which a reader takes as finished
/// (it stops watching the volume). It is busy (503) until the judgement is in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cloud_arrival_is_busy_until_it_is_judged() {
    use bunko_server::library::OutlookSource;
    /// Judging `Vol 3` takes 3 s (a slow provider read).
    struct SlowVol3;
    impl LibraryFacts for SlowVol3 {
        fn missing_pages(&self, cbz: &std::path::Path) -> i64 {
            LibraryFacts::missing_pages(&FileFacts, cbz)
        }
        fn page_count(&self, cbz: &std::path::Path) -> Option<i64> {
            if cbz.ends_with("Vol 3.cbz") {
                std::thread::sleep(Duration::from_secs(3));
            }
            None
        }
    }
    let c = bunko_core::mem::spawn_blocking(cloud_sched).await.unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let db = Arc::new(
        bunko_db::Database::open_with(
            db_dir.path().join("db.sqlite"),
            &bunko_db::DbOptions {
                bcrypt_cost: 4,
                ..bunko_db::DbOptions::default()
            },
        )
        .unwrap(),
    );
    let mut config = cloud_config(c.layout.base.clone(), true);
    config.ocr.autobench = false;
    let backend = Arc::new(bunko_server::backend::DbAuthBackend::new(
        db.clone(),
        c.layout.clone(),
    ));
    let core = bunko_server::core::Core::with_layout(
        Arc::new(parking_lot::RwLock::new(config)),
        None,
        backend,
        c.layout.clone(),
    );
    let ocr = bunko_server::ocr::OcrControl::new(bunko_server::ocr::OcrDeps {
        core,
        db: Some(db),
        facts: Arc::new(SlowVol3),
        locks: Arc::new(bunko_library::service::NoPathLocks),
        local: None,
        clock: None,
    });
    let stop = tokio_util::sync::CancellationToken::new();
    ocr.start(stop.clone());
    // The first walk is in (Vol 2 owes its OCR).
    eventually("the first walk", Duration::from_secs(20), || {
        ocr.owed_pending("Series/Vol 2.cbz")
            .is_some_and(|p| !p.is_empty())
    })
    .await;

    let vol3 = c.layout.library().join("Series/Vol 3.cbz");
    let c = bunko_core::mem::spawn_blocking(move || {
        let fake = c.remote.backend();
        fake.reader_put(&format!("{ROOT}/Series/Vol 3.cbz"), &cbz(2, 100));
        c.remote.feed().poll_now();
        let vol3 = c.layout.library().join("Series/Vol 3.cbz");
        eventually_sync("the new archive in the index", || {
            bunko_store::fs::is_file(&vol3)
        });
        c
    })
    .await
    .unwrap();
    ocr.archive_arrived(&vol3);
    let glue = bunko_server::glue::OcrGlue(ocr.clone());
    let answer = glue.volume_outlook(&vol3, "Series", "Vol 3");
    assert!(
        answer.busy,
        "a cloud arrival not judged yet is unknown, not finished: {:?}",
        answer.pending
    );
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let answer = glue.volume_outlook(&vol3, "Series", "Vol 3");
        if !answer.busy {
            assert!(!answer.pending.is_empty(), "judged: it owes its OCR");
            break;
        }
        assert!(Instant::now() < until, "never judged");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.cancel();
    bunko_core::mem::spawn_blocking(move || drop(c))
        .await
        .unwrap();
}

/// Spec §3.5 / §9.1: while the store needs a new sign-in the queue holds with
/// `storage-auth` (no new claims); it takes work again once the store is back.
#[test]
fn a_store_that_needs_a_sign_in_holds_the_queue() {
    use bunko_remote::BErr;
    use bunko_remote::fake::FakeOp;
    let c = cloud_sched();
    let mut sched = sched_over(&c.layout, Exec::Inline);
    sched.handle(Msg::Tick);
    assert_eq!(sched.storage_hold(), None);
    c.remote
        .backend()
        .fail_next(FakeOp::Changes, BErr::AuthRevoked);
    c.remote.feed().poll_now();
    eventually_sync("the store to need a sign-in", || {
        sched.storage_hold() == Some("storage-auth")
    });
    assert_eq!(sched.queue_hold(), Some("storage-auth"));
    assert!(sched.held("local"), "no new claims");
    sched.handle(Msg::Tick);
    assert_eq!(sched.storage_held, Some("storage-auth"));
    // Signing in again clears the governor's hold and resumes the feed.
    c.remote.reauthorized();
    c.remote.feed().resume();
    eventually_sync("the store back online", || sched.storage_hold().is_none());
    sched.handle(Msg::Tick);
    assert_eq!(sched.storage_held, None);
    assert_ne!(sched.queue_hold(), Some("storage-auth"));
}

/// Spec §5.4: a sidecar the reader just deleted (its archive stayed) is being
/// replaced: the volume is not owed until the quiet period is over.
#[test]
fn a_sidecar_removed_in_the_cloud_holds_its_volume_for_the_quiet_period() {
    let c = cloud_sched();
    let library = c.layout.library();
    let sidecar = library.join("Series/Vol 1.mokuro");
    assert!(!bunko_server::ocr::owed::still_owed(
        &library,
        "Series/Vol 1.cbz",
        &primary(),
        false
    ));
    c.remote
        .backend()
        .reader_delete(&format!("{ROOT}/Series/Vol 1.mokuro"));
    c.remote.feed().poll_now();
    eventually_sync("the delete in the index", || {
        !bunko_store::fs::exists(&sidecar)
    });
    assert!(bunko_server::ocr::owed::sidecar_recently_removed(
        &library.join("Series/Vol 1.cbz"),
        &primary()
    ));
    assert!(
        !bunko_server::ocr::owed::still_owed(&library, "Series/Vol 1.cbz", &primary(), false),
        "held while the reader replaces it"
    );
    // The other volume is unaffected.
    assert!(bunko_server::ocr::owed::still_owed(
        &library,
        "Series/Vol 2.cbz",
        &primary(),
        false
    ));
}

fn no_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
}

/// The scheduler over a cloud library: the census sees the one volume owed, a local
/// claim spools the archive before it is submitted, and the result lands in the cloud.
#[test]
fn local_claims_spool_the_cloud_archive_and_install_into_the_cloud() {
    run_local_claim(false);
}

/// The same, with the store refusing the install (it stopped): the claim goes back to
/// the queue, the volume is neither lost nor recorded as failed.
#[test]
fn an_install_the_cloud_store_refuses_is_held() {
    run_local_claim(true);
}

fn run_local_claim(refuse: bool) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let (fake, lib) = fake_library();
    bunko_server::storage::testing::register_tuned(&base, fake, Some(no_lease));
    let config = cloud_config(base.clone(), true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();
    remote.backend().reset_calls();
    let vol2 = remote
        .backend()
        .node_at(&format!("{ROOT}/Series/Vol 2.cbz"))
        .unwrap();

    let t0 = ocr_common::t0();
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(t0));
    let mut s = settings(vec![primary()]);
    s.local_processing = true;
    let mut sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts: Arc::new(FileFacts),
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: None,
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        s,
    );
    sched.handle(Msg::Tick);
    // The census: only the un-OCR'd volume is owed.
    let owed: Vec<String> = sched.owed.volumes.keys().cloned().collect();
    assert_eq!(owed, ["Series/Vol 2.cbz"]);

    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    clock.set(t0 + 1.0);
    sched.handle(Msg::Tick);
    let mut sent = Vec::new();
    while let Ok(op) = ops.try_recv() {
        sent.push(op);
    }
    let sid = sent
        .iter()
        .find_map(|o| match o {
            Op::OpenSession { sid, .. } => Some(sid.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a local session opens: {sent:?}"));
    let vol = sent
        .iter()
        .find_map(|o| match o {
            Op::Volume(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the volume is submitted once spooled: {sent:?}"));
    // The runner reads a local spool file, not the synthetic library path.
    let archive = PathBuf::from(&vol.archive);
    assert!(
        !archive.starts_with(layout.library()),
        "{}",
        archive.display()
    );
    assert!(
        archive.starts_with(base.join("cloud")),
        "{}",
        archive.display()
    );
    assert_eq!(std::fs::read(&archive).unwrap(), lib.vol2);
    assert_eq!(vol.size, Some(lib.vol2.len() as u64));
    // One whole download of that archive (the spool).
    let reads = remote.backend().read_log();
    assert!(
        reads.iter().any(|r| r.pid == vol2.pid && r.range.is_none()),
        "{reads:?}"
    );
    let job = sched
        .claims
        .keys()
        .next()
        .cloned()
        .expect("the claim is held");
    assert!(sched.claims[&job].spool.is_some(), "pinned while claimed");

    if refuse {
        // The store stops at STAGED, where the op is already in the outbox: the gate
        // is shut first, so the worker cannot send it before the store has stopped.
        remote.set_lease_gate(Arc::new(|| false));
        remote.set_failpoint(Some(Arc::new(|at: &str| at == "STAGED")));
    }
    // The runner finishes.
    let local = sched
        .machines
        .values()
        .find(|m| m.local)
        .unwrap()
        .pid
        .clone();
    let event = |sched: &mut Scheduler, event: Event| {
        sched.handle(Msg::Event {
            pid: local.clone(),
            event,
        })
    };
    event(&mut sched, ready(&sid));
    event(&mut sched, started(&sid, &vol.claim, 3));
    let result_dir = base.join(".processing").join(&sid).join(&vol.claim);
    std::fs::create_dir_all(&result_dir).unwrap();
    let result = result_dir.join(bunko_proto::RESULT_FILE);
    std::fs::write(&result, mokuro("vol-2-uuid", 3)).unwrap();
    let sha = bunko_server::ocr::collect::sha256_file(&result).unwrap();
    event(
        &mut sched,
        Event::VolumeDone {
            sid: sid.clone(),
            id: vol.claim.clone(),
            pages: 3,
            failed_pages: 0,
            seconds: 2.0,
            stats: serde_json::Value::Null,
            cpu_pressure: None,
            other_cpu: None,
            sidecar_sha256: Some(sha),
        },
    );
    assert!(sched.claims.is_empty(), "the claim ended");
    assert!(sched.failures.is_empty(), "no failure recorded");
    if !refuse {
        assert!(!sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
        assert!(remote.wait_outbox_idle(Duration::from_secs(20)));
        let node = remote
            .backend()
            .node_at(&format!("{ROOT}/Series/Vol 2.mokuro"))
            .expect("the sidecar is in the cloud");
        let bytes = remote.backend().content(&node.pid).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["volume"], "Vol 2", "normalised before the upload");
        assert!(
            bunko_store::fs::metadata(layout.library().join("Series/Vol 2.mokuro"))
                .unwrap()
                .own()
        );
        return;
    }
    // Returned to the queue, not lost and not a failure of the volume.
    assert!(
        sched.owed.volumes.contains_key("Series/Vol 2.cbz"),
        "the volume is still owed"
    );
    assert!(sched.failures.is_empty(), "no failure recorded");
    assert!(
        remote
            .backend()
            .node_at(&format!("{ROOT}/Series/Vol 2.mokuro"))
            .is_none(),
        "nothing was written to the cloud"
    );
}

/// This server's OCR on a cloud library starts replacing its worker while a session
/// still fetches its archive: the session is closed at once, not when the download ends,
/// and the claim the download was for goes back to the queue when it arrives, sent to no
/// worker and recorded nowhere.
#[test]
fn a_replacement_does_not_wait_for_an_archive_being_fetched() {
    let c = cloud_sched();
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut sched, clock) = sched_with(&c.layout, Exec::Threads(tx), Arc::new(FileFacts));
    sched.settings.local_processing = true;
    let (ops_tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: ops_tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    clock.set(ocr_common::t0() + 1.0);
    sched.handle(Msg::Tick);
    // Everything off the actor is answered, but the archive's download is held.
    let fetched = loop {
        match rx.recv_timeout(Duration::from_secs(10)).expect("a fetch") {
            msg @ Msg::Spooled { .. } => break msg,
            msg => sched.handle(msg),
        }
    };
    let sent = drain(&mut ops);
    let sid = sent
        .iter()
        .find_map(|o| match o {
            Op::OpenSession { sid, .. } => Some(sid.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a local session opens: {sent:?}"));
    assert!(volume_ops(&sent).is_empty(), "{sent:?}");
    let job = sched.claims.keys().next().cloned().expect("the claim");
    let replacing: Event = serde_json::from_value(serde_json::json!({
        "event": "availability", "paused": true, "reason": "replacing",
    }))
    .unwrap();
    sched.handle(Msg::Event {
        pid: "local".into(),
        event: replacing,
    });
    let sent = drain(&mut ops);
    assert!(
        sent.iter()
            .any(|o| matches!(o, Op::CloseSession { sid: s } if *s == sid)),
        "closed at once: {sent:?}"
    );
    sched.handle(fetched);
    assert!(!sched.claims.contains_key(&job), "back in the queue");
    sched.handle(Msg::Event {
        pid: "local".into(),
        event: Event::Exit {
            sid: sid.clone(),
            returncode: Some(0),
            unfinished: Some(Vec::new()),
        },
    });
    let sent = drain(&mut ops);
    assert!(volume_ops(&sent).is_empty(), "{sent:?}");
    assert!(sched.sessions.is_empty());
    assert!(sched.failures.is_empty() && sched.strikes.is_empty());
    assert!(sched.owed.volumes.contains_key(&*job.rel), "still owed");
}

/// A spool with room for two of [`local_volume_jobs`]' archives, not three. A new
/// archive may wait for room while the download that filled the one it evicts still
/// holds it (it lets go just after the fill ends): the wait is long enough for a
/// loaded machine, and ends as soon as the room is freed.
fn two_archive_spool(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.spool_bytes = Some(cbz(3, 1000).len() as u64 * 5 / 2);
    c.spool_wait = Duration::from_secs(30);
}

/// By volume, this server's own OCR on a cloud library fetches a volume's archive once
/// for all its jobs: the spooled copy stays pinned between them while other archives
/// take the spool's room. By generation the second job fetches it again once the
/// copy was evicted.
#[test]
fn local_volume_mode_fetches_a_cloud_archive_once_for_all_its_jobs() {
    assert_eq!(local_volume_jobs(true), 1, "by volume");
    assert_eq!(local_volume_jobs(false), 2, "by generation");
}

/// Run both jobs (main file, then a layer) of `Series/Vol 2.cbz` on this server's own
/// OCR, spooling other archives between them: how many times the provider sent the
/// whole archive.
fn local_volume_jobs(by_volume: bool) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3, 1000));
    // Done volumes: what other work spools meanwhile.
    for f in ["F1", "F2"] {
        fake.reader_put(&format!("{ROOT}/Filler/{f}.cbz"), &cbz(3, 1000));
        fake.reader_put(&format!("{ROOT}/Filler/{f}.mokuro"), &mokuro("f", 3));
        fake.reader_put(&format!("{ROOT}/Filler/{f}.Lines.mokuro"), &mokuro("f", 3));
    }
    bunko_server::storage::testing::register_tuned(&base, fake, Some(two_archive_spool));
    let config = cloud_config(base.clone(), true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();
    remote.backend().reset_calls();
    let vol2 = remote
        .backend()
        .node_at(&format!("{ROOT}/Series/Vol 2.cbz"))
        .unwrap();

    let t0 = ocr_common::t0();
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(t0));
    let mut s = settings(vec![primary(), layer("g-2", "Lines")]);
    s.local_processing = true;
    s.by_volume = by_volume;
    let mut sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts: Arc::new(FileFacts),
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: None,
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        s,
    );
    sched.handle(Msg::Tick);
    let owed: Vec<String> = sched.owed.volumes.keys().cloned().collect();
    assert_eq!(owed, ["Series/Vol 2.cbz"]);
    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    let event = |sched: &mut Scheduler, event: Event| {
        sched.handle(Msg::Event {
            pid: "local".into(),
            event,
        })
    };
    // One job: (session, its volume op), run to its end; the session closes.
    let run_next = |sched: &mut Scheduler, ops: &mut tokio::sync::mpsc::UnboundedReceiver<Op>| {
        let sent = drain(ops);
        let sid = sent
            .iter()
            .find_map(|o| match o {
                Op::OpenSession { sid, .. } => Some(sid.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("a local session opens: {sent:?}"));
        let vol = sent
            .iter()
            .find_map(|o| match o {
                Op::Volume(v) => Some(v.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the volume is submitted once spooled: {sent:?}"));
        assert_eq!(std::fs::read(&vol.archive).unwrap(), cbz(3, 1000));
        event(sched, ready(&sid));
        event(sched, started(&sid, &vol.claim, 3));
        let result_dir = base.join(".processing").join(&sid).join(&vol.claim);
        std::fs::create_dir_all(&result_dir).unwrap();
        let result = result_dir.join(bunko_proto::RESULT_FILE);
        std::fs::write(&result, mokuro("vol-2-uuid", 3)).unwrap();
        let sha = bunko_server::ocr::collect::sha256_file(&result).unwrap();
        event(
            sched,
            Event::VolumeDone {
                sid: sid.clone(),
                id: vol.claim.clone(),
                pages: 3,
                failed_pages: 0,
                seconds: 2.0,
                stats: serde_json::Value::Null,
                cpu_pressure: None,
                other_cpu: None,
                sidecar_sha256: Some(sha),
            },
        );
        assert!(sched.claims.is_empty(), "the claim ended");
        (sid, vol)
    };
    clock.set(t0 + 1.0);
    sched.handle(Msg::Tick);
    let (sid, first) = run_next(&mut sched, &mut ops);
    assert_eq!(
        sched
            .volume_owners
            .get("Series/Vol 2.cbz")
            .and_then(|h| h.first())
            .is_some_and(|o| o.spool.is_some()),
        by_volume,
        "by volume the owner keeps the archive spooled between the jobs"
    );
    // Other work fills the spool meanwhile. By generation nothing pins the copy, so the
    // pressure evicts it: the spool evicts the least recently used copy, but it times
    // uses in milliseconds, and a filler used in the same millisecond as the copy may go
    // first. The pressure goes on until the copy's file is gone (an evicted copy's file
    // is removed). By volume the owner's hold keeps it through more of the same.
    let copy = std::path::Path::new(&first.archive);
    assert!(copy.exists(), "the first job's copy is spooled");
    for round in 1.. {
        for f in ["F1", "F2"] {
            let path = layout.library().join(format!("Filler/{f}.cbz"));
            drop(store.local_path(&path, None).unwrap());
        }
        let enough = if by_volume {
            round == 3
        } else {
            !copy.exists()
        };
        if enough {
            break;
        }
        assert!(
            round < 50,
            "the copy stayed spooled through {round} rounds of other work"
        );
    }
    assert_eq!(
        copy.exists(),
        by_volume,
        "by volume the copy outlasts the other work"
    );
    event(&mut sched, exit(&sid, Some(0)));
    let (sid, second) = run_next(&mut sched, &mut ops);
    assert_eq!(sched.sessions[&sid].row.id, "g-2");
    if by_volume {
        assert_eq!(second.archive, first.archive, "the same spooled copy");
    }
    event(&mut sched, exit(&sid, Some(0)));
    assert!(sched.claims.is_empty());
    assert!(
        sched.volume_owners.is_empty(),
        "the copy goes once the volume's last job ended"
    );
    assert!(!sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    remote
        .backend()
        .read_log()
        .iter()
        .filter(|r| r.pid == vol2.pid && r.range.is_none())
        .count()
}

/// Register a remote processor of mokuro-bunko `version` and open its socket.
fn connect(
    sched: &mut Scheduler,
    name: &str,
    sessions: u32,
    version: &str,
) -> (String, tokio::sync::mpsc::UnboundedReceiver<Op>) {
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let body = serde_json::json!({
        "protocol": 3,
        "name": name,
        "host": {"cpu": "Test CPU", "gpu": "Test GPU", "backend": "cuda", "version": version},
        "catalog": {"engines": ocr_common::ENGINES, "detectors": ["ppocr-manga"], "devices": [{"id": "cpu", "label": "CPU"}], "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES)},
        "max_sessions": sessions,
    });
    sched.handle(Msg::Register {
        input: bunko_server::ocr::sched::RegisterInput {
            username: format!("acct-{name}"),
            body,
            account_stamp: None,
        },
        reply,
    });
    let pid = match rx.try_recv().unwrap() {
        bunko_server::ocr::sched::RegisterOutcome::Ok(r) => r.processor_id,
        other => panic!("register refused: {other:?}"),
    };
    let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    sched.handle(Msg::SocketOpen {
        pid: pid.clone(),
        username: format!("acct-{name}"),
        ops: tx,
        reply,
    });
    rx.try_recv().unwrap().unwrap();
    (pid, ops)
}

fn drain(ops: &mut tokio::sync::mpsc::UnboundedReceiver<Op>) -> Vec<Op> {
    let mut out = Vec::new();
    while let Ok(op) = ops.try_recv() {
        out.push(op);
    }
    out
}

/// `(sid, claim, library-relative archive)` of every volume op.
fn volume_ops(ops: &[Op]) -> Vec<(String, String, String)> {
    ops.iter()
        .filter_map(|o| match o {
            Op::Volume(v) => Some((
                v.sid.clone(),
                v.claim.clone(),
                v.archive.trim_start_matches("/mokuro-reader/").to_string(),
            )),
            _ => None,
        })
        .collect()
}

/// A remote processor fails `Series/Vol 2.cbz` with "no page images found"; returns
/// its pid and op channel (its session is over).
fn fail_vol2(sched: &mut Scheduler) -> (String, tokio::sync::mpsc::UnboundedReceiver<Op>) {
    sched.handle(Msg::Tick);
    assert!(sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    let (pid, mut ops) = connect(sched, "box", 1, "0.7.6");
    let sent = drain(&mut ops);
    let (sid, claim, rel) = volume_ops(&sent).pop().expect("Vol 2 is offered");
    assert_eq!(rel, "Series/Vol 2.cbz");
    let event = |sched: &mut Scheduler, event: Event| {
        sched.handle(Msg::Event {
            pid: pid.clone(),
            event,
        })
    };
    event(sched, ready(&sid));
    event(
        sched,
        Event::VolumeFailed {
            sid: sid.clone(),
            id: claim,
            error: "no page images found in Vol 2.cbz".into(),
        },
    );
    event(sched, exit(&sid, Some(0)));
    let rec = &sched.failures["Series/Vol 2.cbz"];
    assert_eq!(rec["tried_by"], serde_json::json!(["0.7.6"]));
    (pid, ops)
}

/// Regression: a failure record was kept only while `<library>/<series>/<volume>.cbz`
/// was a file on disk, and a cloud library's root never is, so every scan dropped every
/// record: a volume nothing in which decodes was never parked (each scan offered it to
/// the release that had just failed it), and the catalog never showed it as failing.
#[test]
fn a_cloud_volumes_failure_record_survives_scans_and_parks_it() {
    let c = cloud_sched();
    let (mut sched, clock) = sched_with(&c.layout, Exec::Inline, Arc::new(FileFacts));
    let (_pid, mut ops) = fail_vol2(&mut sched);
    // A day of scans.
    for hours in 1..=24 {
        clock.set(ocr_common::t0() + f64::from(hours) * 3600.0);
        sched.handle(Msg::Tick);
    }
    sched.prune_failures();
    assert!(
        sched.failures.contains_key("Series/Vol 2.cbz"),
        "the record survives the scans"
    );
    assert!(
        volume_ops(&drain(&mut ops)).is_empty(),
        "parked: never retried by the release that failed it"
    );
    assert_eq!(
        sched
            .failing_volumes()
            .get("series/vol 2.cbz")
            .map(String::as_str),
        Some("This volume has no pages that could be decoded."),
        "the catalog's badge"
    );
    // A release that has not tried it gets it at once.
    let (_, mut newer) = connect(&mut sched, "newer", 1, "0.7.7");
    let got: Vec<String> = volume_ops(&drain(&mut newer))
        .into_iter()
        .map(|(_, _, rel)| rel)
        .collect();
    assert_eq!(got, ["Series/Vol 2.cbz"]);
}

/// The other half of the prune rule on a cloud library: a record whose archive left
/// the cloud folder goes at the next scan.
#[test]
fn a_cloud_volumes_failure_record_goes_with_its_archive() {
    let c = cloud_sched();
    let (mut sched, clock) = sched_with(&c.layout, Exec::Inline, Arc::new(FileFacts));
    fail_vol2(&mut sched);
    c.remote
        .backend()
        .reader_delete(&format!("{ROOT}/Series/Vol 2.cbz"));
    c.remote.feed().poll_now();
    let vol2 = c.layout.library().join("Series/Vol 2.cbz");
    eventually_sync("the delete in the index", || {
        !bunko_store::fs::exists(&vol2)
    });
    clock.set(ocr_common::t0() + 3600.0);
    sched.handle(Msg::Tick);
    assert!(
        sched.failures.is_empty(),
        "the record of a removed archive is pruned: {:?}",
        sched.failures
    );
}

/// A `.cbz` of `pages` stored members named `NNN.<suffix>`.
fn cbz_of(pages: usize, suffix: &str) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        z.start_file(format!("{:03}.{suffix}", i + 1), opts)
            .unwrap();
        z.write_all(b"not really an image").unwrap();
    }
    z.finish().unwrap().into_inner()
}

/// Page counts without opening an archive (what the metadata cache gives a server), so
/// nothing but the page-format check reads one.
struct CachedCounts;
impl LibraryFacts for CachedCounts {
    fn missing_pages(&self, cbz: &std::path::Path) -> i64 {
        LibraryFacts::missing_pages(&FileFacts, cbz)
    }
    fn page_count(&self, _cbz: &std::path::Path) -> Option<i64> {
        Some(3)
    }
}

/// Spec §8 with the page-format rule (0.7.6): whether an older processor's release
/// reads a cloud volume's pages is learnt from its zip directory on a helper thread,
/// never on the actor; until then the volume waits. A volume of JPEG XL pages is then
/// not offered to a release older than 0.7.5, and is offered to one that reads them.
#[test]
fn a_cloud_volumes_page_formats_are_read_off_the_actor() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let c = cloud_sched();
    let fake = c.remote.backend().clone();
    fake.reader_put(&format!("{ROOT}/Series/Vol 3.cbz"), &cbz_of(3, "jxl"));
    c.remote.feed().poll_now();
    let vol3 = c.layout.library().join("Series/Vol 3.cbz");
    eventually_sync("the new archive in the index", || {
        bunko_store::fs::is_file(&vol3)
    });
    // A read the actor makes while it handles a message would hold the actor here
    // (the helper's reads wait until it is done): it is recorded, never waited out.
    let on_actor = Arc::new(AtomicBool::new(false));
    let read_on_actor = Arc::new(AtomicBool::new(false));
    let hook = {
        let (on_actor, read_on_actor) = (on_actor.clone(), read_on_actor.clone());
        Arc::new(move |op: bunko_remote::fake::FakeOp| {
            if op != bunko_remote::fake::FakeOp::Read {
                return;
            }
            let until = Instant::now() + Duration::from_secs(2);
            while on_actor.load(Ordering::SeqCst) {
                if Instant::now() > until {
                    read_on_actor.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    fake.set_call_hook(Some(hook));
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut sched, _clock) = sched_with(&c.layout, Exec::Threads(tx), Arc::new(CachedCounts));
    let mut handle = |sched: &mut Scheduler, msg: Msg| {
        on_actor.store(true, Ordering::SeqCst);
        sched.handle(msg);
        on_actor.store(false, Ordering::SeqCst);
    };
    // Take helper messages until `done` holds.
    let helpers = |sched: &mut Scheduler,
                   handle: &mut dyn FnMut(&mut Scheduler, Msg),
                   done: &dyn Fn(&Scheduler) -> bool| {
        while !done(sched) {
            let msg = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("a helper's answer");
            handle(sched, msg);
        }
    };
    handle(&mut sched, Msg::Tick);
    helpers(&mut sched, &mut handle, &|s| s.walks > 0);
    let owed: Vec<&String> = sched.owed.volumes.keys().collect();
    assert_eq!(owed, ["Series/Vol 2.cbz", "Series/Vol 3.cbz"]);
    fake.reset_calls();

    // 0.7.4 reads no JPEG XL: offered nothing until the formats are known, then only
    // the volume of JPEG pages.
    on_actor.store(true, Ordering::SeqCst);
    let (_, mut old) = connect(&mut sched, "old", 2, "0.7.4");
    on_actor.store(false, Ordering::SeqCst);
    assert!(
        volume_ops(&drain(&mut old)).is_empty(),
        "offered before its pages were known"
    );
    helpers(&mut sched, &mut handle, &|s| {
        s.owed.volumes["Series/Vol 3.cbz"].page_suffixes.is_some()
    });
    let got: Vec<String> = volume_ops(&drain(&mut old))
        .into_iter()
        .map(|(_, _, rel)| rel)
        .collect();
    assert_eq!(got, ["Series/Vol 2.cbz"], "0.7.4 cannot read JPEG XL pages");
    let (_, read) = sched.owed.volumes["Series/Vol 3.cbz"]
        .page_suffixes
        .clone()
        .unwrap();
    assert_eq!(
        read,
        bunko_server::ocr::owed::PageSuffixes::Read(Arc::from(vec![".jxl".to_string()]))
    );
    let vol3_pid = fake
        .node_at(&format!("{ROOT}/Series/Vol 3.cbz"))
        .unwrap()
        .pid;
    assert!(
        fake.read_log().iter().any(|r| r.pid == vol3_pid),
        "a helper read the archive: {:?}",
        fake.read_log()
    );
    assert!(sched.failures.is_empty());

    // A release that reads them is offered it at once (nothing more to read).
    on_actor.store(true, Ordering::SeqCst);
    let (_, mut new) = connect(&mut sched, "new", 1, "0.7.5");
    on_actor.store(false, Ordering::SeqCst);
    let got: Vec<String> = volume_ops(&drain(&mut new))
        .into_iter()
        .map(|(_, _, rel)| rel)
        .collect();
    assert_eq!(got, ["Series/Vol 3.cbz"]);
    fake.set_call_hook(None);
    assert!(
        !read_on_actor.load(Ordering::SeqCst),
        "the actor read an archive"
    );
}

/// An older processor facing a long backlog of cloud volumes whose page formats are not
/// known yet is offered the first it reads after one helper batch
/// ([`bunko_server::ocr::sched::SUFFIX_BATCH`] reads), not after the whole backlog has
/// been read, and the batch reports on its own.
#[test]
fn an_older_processor_is_offered_work_after_one_batch_of_page_format_reads() {
    use bunko_server::ocr::sched::SUFFIX_BATCH;
    const BACKLOG: usize = 40;
    let c = cloud_sched();
    let fake = c.remote.backend().clone();
    for i in 0..BACKLOG {
        fake.reader_put(
            &format!("{ROOT}/Backlog/Vol {:02}.cbz", i + 1),
            &cbz_of(3, "jpg"),
        );
    }
    c.remote.feed().poll_now();
    let last = c
        .layout
        .library()
        .join(format!("Backlog/Vol {BACKLOG:02}.cbz"));
    eventually_sync("the backlog in the index", || {
        bunko_store::fs::is_file(&last)
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut sched, _clock) = sched_with(&c.layout, Exec::Threads(tx), Arc::new(CachedCounts));
    sched.handle(Msg::Tick);
    while sched.walks == 0 {
        let msg = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("a helper's answer");
        sched.handle(msg);
    }
    assert!(
        sched.owed.volumes.len() > BACKLOG,
        "{:?}",
        sched.owed.volumes.keys()
    );
    fake.reset_calls();

    let (_, mut old) = connect(&mut sched, "old", 2, "0.7.4");
    assert!(volume_ops(&drain(&mut old)).is_empty());
    assert!(sched.suffixes_reading, "a batch is being read");
    assert!(sched.suffixes_wanted.len() <= SUFFIX_BATCH);
    // The first batch's answer arrives once its reads are done, and the next batch
    // cannot start before the actor has taken it: the read log, taken as the answer
    // arrives, holds that batch's archives only. (Taking the answer starts the next
    // batch on a helper at once, so the log is read before it is handled.)
    let (batch, read) = loop {
        let msg = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("a helper's answer");
        if let Msg::PageSuffixesRead(answer) = &msg {
            let read: std::collections::HashSet<_> =
                fake.read_log().iter().map(|r| r.pid.clone()).collect();
            let batch: Vec<String> = answer.iter().map(|(rel, _, _)| rel.clone()).collect();
            sched.handle(msg);
            break (batch, read);
        }
        sched.handle(msg);
    };
    assert!(
        (1..=SUFFIX_BATCH).contains(&batch.len()),
        "batch of {}",
        batch.len()
    );
    let batch_pids: std::collections::HashSet<_> = batch
        .iter()
        .map(|rel| fake.node_at(&format!("{ROOT}/{rel}")).unwrap().pid)
        .collect();
    assert!(
        read.len() <= SUFFIX_BATCH && read.is_subset(&batch_pids),
        "{} archives read before the first offer, not all of the batch {batch:?}",
        read.len()
    );
    let got = volume_ops(&drain(&mut old));
    assert!(!got.is_empty(), "offered nothing after the first batch");
    assert!(sched.failures.is_empty());
}

/// The lease runs (its claim holds the library once the marker is written; the tests
/// hold that write with [`FakeBackend::hold_marker_writes`]).
fn claim_in_seconds(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = true;
    c.retry_base = Duration::from_millis(50);
}

/// An old main sidecar (no `ocr_engine`): the generation upgrade replaces it.
const LEGACY: &str = r#"{"version": "0.2.1", "title": "Series", "volume": "Vol 1", "pages": [{"img_path": "001.jpg", "blocks": []}, {"img_path": "002.jpg", "blocks": []}, {"img_path": "003.jpg", "blocks": []}]}"#;

/// While this Bunko is still claiming a cloud library (its marker write, spec §9.2), an
/// upgrade job is not handed out: its swap replaces the cloud's current version with a
/// Sync write, which the store refuses until this Bunko holds the library, so the OCR
/// run would be thrown away and the volume recorded as failed. The other jobs run (a
/// new OCR file waits in the outbox), the queue page says why the upgrade waits and
/// the queue file shows it held, and once the lease is held the upgrade is handed out.
#[test]
fn upgrade_jobs_wait_while_this_bunko_claims_the_cloud_library() {
    use bunko_remote::status::LeaseEvent;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3, 100));
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), LEGACY.as_bytes());
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3, 100));
    let hold = fake.hold_marker_writes();
    bunko_server::storage::testing::register_tuned(&base, fake, Some(claim_in_seconds));
    let config = cloud_config(base.clone(), true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();
    let claiming = || remote.lease().map(|l| l.event()) == Some(LeaseEvent::Claiming);
    eventually_sync("the claim", claiming);

    let upgrade = Arc::new(bunko_server::ocr::upgrade::Upgrade::new(
        layout.library(),
        None,
        Arc::new(FileFacts),
        Arc::new(bunko_library::service::NoPathLocks),
        "mokuro-bunko test".into(),
    ));
    upgrade.configure(
        &bunko_core::config::UpgradeConfig {
            enabled: true,
            replace: vec!["mokuro-legacy".into(), "mokuro".into()],
        },
        &[primary()],
    );
    let t0 = ocr_common::t0();
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(t0));
    let mut s = settings(vec![primary()]);
    s.local_processing = true;
    let mut sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts: Arc::new(FileFacts),
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: Some(upgrade),
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        s,
    );
    sched.handle(Msg::Tick);
    let upgrade_job = Job::upgrade("Series/Vol 1.cbz", "g-1");
    let plain_job = Job::new("Series/Vol 2.cbz", "g-1");
    assert!(
        sched.owed.volumes["Series/Vol 1.cbz"].upgrade,
        "an upgrade is owed"
    );
    assert!(sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    clock.set(t0 + 1.0);
    sched.handle(Msg::Tick);
    let sent = drain(&mut ops);
    let sid = sent
        .iter()
        .find_map(|o| match o {
            Op::OpenSession { sid, .. } => Some(sid.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("a local session opens: {sent:?}"));
    let vol = sent
        .iter()
        .find_map(|o| match o {
            Op::Volume(v) => Some(v.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("the plain job is handed out: {sent:?}"));
    assert!(
        sched.claims.contains_key(&plain_job),
        "{:?}",
        sched.claims.keys()
    );
    assert!(
        !sched.claims.contains_key(&upgrade_job),
        "no upgrade job while claiming"
    );
    // The library is not held as a whole: the claim holds only the upgrades.
    assert_eq!(sched.storage_hold(), None);
    assert_eq!(sched.queue_hold(), None);

    // The plain job finishes and is installed (a Deferred write, held in the outbox
    // until the lease); the free lane still gets no upgrade job.
    let local = sched
        .machines
        .values()
        .find(|m| m.local)
        .unwrap()
        .pid
        .clone();
    let event = |sched: &mut Scheduler, event: Event| {
        sched.handle(Msg::Event {
            pid: local.clone(),
            event,
        })
    };
    event(&mut sched, ready(&sid));
    event(&mut sched, started(&sid, &vol.claim, 3));
    let result_dir = base.join(".processing").join(&sid).join(&vol.claim);
    std::fs::create_dir_all(&result_dir).unwrap();
    let result = result_dir.join(bunko_proto::RESULT_FILE);
    std::fs::write(&result, mokuro("vol-2-uuid", 3)).unwrap();
    let sha = bunko_server::ocr::collect::sha256_file(&result).unwrap();
    event(
        &mut sched,
        Event::VolumeDone {
            sid: sid.clone(),
            id: vol.claim.clone(),
            pages: 3,
            failed_pages: 0,
            seconds: 2.0,
            stats: serde_json::Value::Null,
            cpu_pressure: None,
            other_cpu: None,
            sidecar_sha256: Some(sha),
        },
    );
    clock.set(t0 + 2.0);
    sched.handle(Msg::Tick);
    assert!(
        !sched.owed.volumes.contains_key("Series/Vol 2.cbz"),
        "installed"
    );
    let sent = drain(&mut ops);
    assert!(
        !sched.claims.contains_key(&upgrade_job) && volume_ops(&sent).is_empty(),
        "no upgrade job while claiming: {sent:?}"
    );
    assert!(sched.failures.is_empty(), "no failure recorded");
    // With nothing it may run, the session closes.
    if sent
        .iter()
        .any(|o| matches!(o, Op::CloseSession { sid: s } if *s == sid))
    {
        event(&mut sched, exit(&sid, Some(0)));
    }

    // The queue page says why it waits; the queue file shows it held.
    let pending = sched.pending_jobs();
    let entry = pending
        .iter()
        .find(|e| e.get("kind").and_then(|k| k.as_str()) == Some("upgrade"))
        .unwrap_or_else(|| panic!("the upgrade is listed: {pending:?}"));
    assert_eq!(entry["held"], true, "{entry:?}");
    let reason = entry["reason"].as_str().unwrap();
    assert_eq!(
        reason,
        "Upgrades wait until this Bunko holds the library; it is still claiming it"
    );
    let (held, volumes, _) = sched.queue_document();
    assert_eq!(held, None, "the queue as a whole is not held");
    let vol1 = volumes
        .iter()
        .find(|v| v["volume"] == "Vol 1")
        .unwrap_or_else(|| panic!("{volumes:?}"));
    assert_eq!(vol1["jobs"][0]["state"], "held", "{vol1}");
    assert!(claiming(), "all of the above ran while claiming");

    // Once this Bunko holds the library, the upgrade is handed out.
    drop(hold);
    eventually_sync("the lease", || {
        remote.lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
    });
    clock.set(t0 + 3.0);
    sched.handle(Msg::Tick);
    let sent = drain(&mut ops);
    assert!(
        sched.claims.contains_key(&upgrade_job),
        "the upgrade runs once the lease is held: {:?} {sent:?}",
        sched.claims.keys()
    );
    let pending = sched.pending_jobs();
    assert!(
        pending.iter().all(|e| e.get("held").is_none()),
        "{pending:?}"
    );
}

/// hayai-nova's output for `Series/Vol 3` at `revision`, as the generation `layer`
/// when given (the main sidecar otherwise), sealed as Bunko's install leaves it.
fn hayai_vol3(revision: u32, layer: Option<&str>) -> String {
    let generation = layer.map_or(String::new(), |g| format!(r#","generation":"{g}""#));
    ocr_common::sealed(&format!(
        r#"{{"version":"0.2.5","title":"Series","volume":"Vol 3","volume_uuid":"vu-3","ocr_engine":{{"id":"hayai-nova","revision":{revision},"detector":"ppocr-manga","patch_budget":512{generation}}},"pages":[{{"img_path":"001.jpg","blocks":[]}},{{"img_path":"002.jpg","blocks":[]}},{{"img_path":"003.jpg","blocks":[]}}]}}"#
    ))
}

/// A generation layer Bunko wrote at an older revision of its engine is owed again
/// (critique C10), and its result replaces that file in place: a Sync write, as an
/// upgrade's swap is. While this Bunko is still claiming the cloud library such a job
/// waits with the upgrades (its result could only be refused, its OCR run thrown away,
/// scan after scan), and the queue page says why; a new layer of the volume being
/// upgraded is not held. Once the lease is held it waits no more.
#[test]
fn layers_written_again_in_place_wait_while_this_bunko_claims_the_cloud_library() {
    use bunko_remote::status::LeaseEvent;
    let current = bunko_layout::sidecar::engine_revision("hayai-nova");
    assert!(current > 1, "an older revision exists");
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = Arc::new(FakeBackend::drive_like());
    // Vol 1: an old main (an upgrade) and no "fast" layer (a new file).
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3, 100));
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), LEGACY.as_bytes());
    // Vol 3: a current main and Bunko's own "fast" layer of an older revision.
    fake.reader_put(&format!("{ROOT}/Series/Vol 3.cbz"), &cbz(3, 100));
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 3.mokuro"),
        hayai_vol3(current, None).as_bytes(),
    );
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 3.fast.mokuro"),
        hayai_vol3(current - 1, Some("fast")).as_bytes(),
    );
    let hold = fake.hold_marker_writes();
    bunko_server::storage::testing::register_tuned(&base, fake, Some(claim_in_seconds));
    let config = cloud_config(base.clone(), true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();
    let claiming = || remote.lease().map(|l| l.event()) == Some(LeaseEvent::Claiming);
    eventually_sync("the claim", claiming);

    let rows = vec![primary(), ocr_common::layer("g-2", "fast")];
    let upgrade = Arc::new(bunko_server::ocr::upgrade::Upgrade::new(
        layout.library(),
        None,
        Arc::new(FileFacts),
        Arc::new(bunko_library::service::NoPathLocks),
        "mokuro-bunko test".into(),
    ));
    upgrade.configure(
        &bunko_core::config::UpgradeConfig {
            enabled: true,
            replace: vec!["mokuro-legacy".into(), "mokuro".into()],
        },
        &rows,
    );
    let t0 = ocr_common::t0();
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(t0));
    let mut s = settings(rows);
    s.local_processing = true;
    // A lane for each job: the queue runs a layer's outdated files after its missing
    // ones, so with fewer lanes the refresh would wait for Vol 1's jobs, not the lease.
    s.concurrency = 3;
    let mut sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts: Arc::new(FileFacts),
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: Some(upgrade),
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        s,
    );
    sched.handle(Msg::Tick);
    let upgrade_job = Job::upgrade("Series/Vol 1.cbz", "g-1");
    let new_layer = Job::new("Series/Vol 1.cbz", "g-2");
    let refresh = Job::new("Series/Vol 3.cbz", "g-2");
    assert!(sched.owed.volumes["Series/Vol 1.cbz"].upgrade);
    assert_eq!(
        sched.owed.volumes["Series/Vol 3.cbz"].rows,
        [Arc::<str>::from("g-2")],
        "the outdated layer is owed again"
    );
    assert!(sched.replaces_in_place(&upgrade_job) && sched.replaces_in_place(&refresh));
    assert!(!sched.replaces_in_place(&new_layer));

    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    let local = sched
        .machines
        .values()
        .find(|m| m.local)
        .unwrap()
        .pid
        .clone();
    // A few rounds while claiming: every session is made ready; the claims are kept.
    let mut claimed: Vec<Job> = Vec::new();
    for step in 1..=4 {
        clock.set(t0 + f64::from(step));
        sched.handle(Msg::Tick);
        for op in drain(&mut ops) {
            if let Op::OpenSession { sid, .. } = op {
                sched.handle(Msg::Event {
                    pid: local.clone(),
                    event: ready(&sid),
                });
            }
        }
        claimed.extend(sched.claims.keys().cloned());
    }
    assert!(claiming(), "all of the above ran while claiming");
    assert!(claimed.contains(&new_layer), "{claimed:?}");
    assert!(
        !claimed.contains(&upgrade_job) && !claimed.contains(&refresh),
        "nothing that replaces a file in place while claiming: {claimed:?}"
    );
    assert!(sched.failures.is_empty(), "no failure recorded");
    assert_eq!(sched.storage_hold(), None);
    let pending = sched.pending_jobs();
    let entry = pending
        .iter()
        .find(|e| e["volume"] == "Vol 3")
        .unwrap_or_else(|| panic!("the layer is listed: {pending:?}"));
    assert_eq!(entry["held"], true, "{entry:?}");
    assert!(
        entry["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("Upgrades wait until this Bunko holds the library")),
        "{entry:?}"
    );

    // Once this Bunko holds the library, the layer is handed out (the upgrades too:
    // `upgrade_jobs_wait_while_this_bunko_claims_the_cloud_library`).
    drop(hold);
    eventually_sync("the lease", || {
        remote.lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
    });
    let mut claimed: Vec<Job> = Vec::new();
    for step in 5..=8 {
        clock.set(t0 + f64::from(step));
        sched.handle(Msg::Tick);
        for op in drain(&mut ops) {
            if let Op::OpenSession { sid, .. } = op {
                sched.handle(Msg::Event {
                    pid: local.clone(),
                    event: ready(&sid),
                });
            }
        }
        claimed.extend(sched.claims.keys().cloned());
    }
    assert!(
        claimed.contains(&refresh),
        "it runs once the lease is held: {claimed:?}"
    );
    let pending = sched.pending_jobs();
    assert!(
        pending.iter().all(|e| e.get("held").is_none()),
        "{pending:?}"
    );
}

/// Free bytes of [`short_disk`]'s disk (it is 10 GiB, its floor 512 MiB).
static SHORT_DISK_FREE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(5 << 30);

/// No lease, a 10 GiB disk whose free space the test sets, and an outbox hold of
/// 10 bytes.
fn short_disk(c: &mut bunko_remote::RemoteStoreConfig) {
    struct Short;
    impl bunko_remote::disk::DiskSpace for Short {
        fn space(&self, _: &std::path::Path) -> std::io::Result<bunko_remote::disk::Space> {
            Ok(bunko_remote::disk::Space {
                total: 10 << 30,
                available: SHORT_DISK_FREE.load(std::sync::atomic::Ordering::SeqCst),
            })
        }
    }
    c.lease = false;
    c.disk = bunko_remote::disk::DiskProbe::new(Short);
    c.outbox_hold_bytes = Some(10);
    c.outbox_max_bytes = Some(1 << 20);
}

/// The store's answer "claims are held, and why" holds the scheduler's claims: an
/// outbox over its hold (`storage-outbox-full`), then a disk under its floor with
/// nothing to evict (`storage-disk-low`) keep the owed volume unclaimed and say so
/// in the queue's hold; once the outbox drains and space returns, the next tick
/// claims it.
#[test]
fn an_outbox_over_its_hold_or_a_short_disk_holds_new_claims_until_it_clears() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let (fake, _lib) = fake_library();
    bunko_server::storage::testing::register_tuned(&base, fake, Some(short_disk));
    let config = cloud_config(base.clone(), true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let layout = layout.with_library_root(store.root());
    let remote = handle.fake_store().unwrap().clone();

    let t0 = ocr_common::t0();
    let clock = Arc::new(bunko_sched::rate::ManualClock::new(t0));
    let mut s = settings(vec![primary()]);
    s.local_processing = true;
    let mut sched = Scheduler::new(
        SchedDeps {
            layout: layout.clone(),
            db: None,
            facts: Arc::new(FileFacts),
            locks: Arc::new(bunko_library::service::NoPathLocks),
            clock: clock.clone(),
            exec: Exec::Inline,
            upgrade: None,
            generator: "mokuro-bunko test".into(),
            version: "0.8.0-test".into(),
        },
        s,
    );
    sched.handle(Msg::Tick);
    let job = Job::new("Series/Vol 2.cbz", "g-1");
    assert!(sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    assert_eq!(sched.storage_hold(), None);

    // A Deferred write the outbox keeps (its uploads gated shut): over the hold.
    let open = Arc::new(AtomicBool::new(false));
    let o = open.clone();
    remote.set_lease_gate(Arc::new(move || o.load(SeqCst)));
    let src = dir.path().join("thumb.webp");
    std::fs::write(&src, [7u8; 20]).unwrap();
    let w = bunko_store::WriteIntent::new(
        bunko_store::Mode::CreateNew,
        bunko_store::Origin::Thumbs,
        bunko_store::Durability::Deferred,
    );
    bunko_store::fs::publish(&src, layout.library().join("Series/thumb.webp"), &w).unwrap();
    assert_eq!(remote.outbox_bytes(), 20);

    let (tx, mut ops) = tokio::sync::mpsc::unbounded_channel();
    let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    }))
    .unwrap();
    sched.handle(Msg::LocalUp {
        ops: tx,
        catalog,
        host: bunko_proto::HostInfo {
            cpu: "Test CPU".into(),
            backend: "cpu".into(),
            ..Default::default()
        },
    });
    let local = sched
        .machines
        .values()
        .find(|m| m.local)
        .unwrap()
        .pid
        .clone();
    let mut step = 0.0;
    let mut tick = |sched: &mut Scheduler| {
        step += 1.0;
        clock.set(t0 + step);
        sched.handle(Msg::Tick);
        let sent = drain(&mut ops);
        for op in &sent {
            if let Op::OpenSession { sid, .. } = op {
                sched.handle(Msg::Event {
                    pid: local.clone(),
                    event: ready(sid),
                });
            }
        }
        sent
    };
    for _ in 0..3 {
        let sent = tick(&mut sched);
        assert!(
            !sent.iter().any(|o| matches!(o, Op::Volume(_))),
            "nothing handed out over the hold: {sent:?}"
        );
    }
    assert!(sched.claims.is_empty(), "{:?}", sched.claims.keys());
    assert_eq!(sched.storage_held, Some("storage-outbox-full"));
    assert_eq!(sched.queue_hold(), Some("storage-outbox-full"));
    let (held, _, _) = sched.queue_document();
    assert_eq!(held, Some("storage-outbox-full"), "the queue file says why");

    // The outbox drains; the disk is now under its floor, with nothing to evict.
    SHORT_DISK_FREE.store(100 << 20, SeqCst);
    open.store(true, SeqCst);
    assert!(remote.wait_outbox_idle(Duration::from_secs(20)));
    for _ in 0..3 {
        let sent = tick(&mut sched);
        assert!(
            !sent.iter().any(|o| matches!(o, Op::Volume(_))),
            "nothing handed out under the floor: {sent:?}"
        );
    }
    assert!(sched.claims.is_empty(), "{:?}", sched.claims.keys());
    assert_eq!(sched.storage_held, Some("storage-disk-low"));
    assert_eq!(sched.queue_hold(), Some("storage-disk-low"));

    // Space returns: the next tick lifts the hold and claims the volume.
    SHORT_DISK_FREE.store(5 << 30, SeqCst);
    let mut handed = false;
    for _ in 0..3 {
        handed |= tick(&mut sched).iter().any(|o| matches!(o, Op::Volume(_)));
    }
    assert_eq!(sched.storage_held, None);
    assert!(sched.claims.contains_key(&job), "{:?}", sched.claims.keys());
    assert!(handed, "the volume is handed out");
}

/// No lease, and a roomy disk (no test depends on the real one).
fn roomy_no_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.disk = bunko_remote::disk::DiskProbe::roomy();
}

/// The library budgets set in `config.yaml` reach the store, the outbox ones too, and
/// the admin status shows each part against them.
#[test]
fn library_budgets_from_the_config_reach_the_store_and_its_status() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let (fake, _lib) = fake_library();
    bunko_server::storage::testing::register_tuned(&base, fake, Some(roomy_no_lease));
    let mut config = cloud_config(base.clone(), true);
    let lib = &mut config.storage.library;
    (lib.cache_mb, lib.spool_gb) = (Some(100), Some(3));
    (lib.outbox_hold_mb, lib.outbox_max_gb) = (Some(300), Some(2));
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (_store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    assert!(handle.wait_steady(Duration::from_secs(20)));
    let disk = &handle.status_json()["disk"];
    let budget = |k: &str| disk["parts"][k]["budget_bytes"].as_u64();
    assert_eq!(budget("blobs"), Some(100 << 20), "{disk}");
    assert_eq!(budget("spool"), Some(3 << 30), "{disk}");
    assert_eq!(budget("outbox"), Some(2 << 30), "{disk}");
    assert_eq!(
        disk["outbox_hold_bytes"].as_u64(),
        Some(300 << 20),
        "{disk}"
    );
    assert!(
        disk["parts"]["index_file"]["bytes"].as_u64() > Some(0),
        "{disk}"
    );
}

/// A cloud library, its store open, and a scheduler over it whose local OCR worker the
/// test plays ([`Played::tick`]).
struct Played {
    dir: tempfile::TempDir,
    fake: Arc<FakeBackend>,
    remote: Arc<bunko_remote::RemoteStore<FakeBackend>>,
    handle: Arc<bunko_server::storage::StoreHandle>,
    sched: Scheduler,
    clock: Arc<bunko_sched::rate::ManualClock>,
    now: f64,
    ops: tokio::sync::mpsc::UnboundedReceiver<Op>,
    local: String,
    /// The jobs whose OCR ran, in order.
    ran: Vec<Job>,
    _mount: bunko_store::MountGuard,
}

impl Played {
    fn start(
        fake: Arc<FakeBackend>,
        tune: fn(&mut bunko_remote::RemoteStoreConfig),
        rows: Vec<bunko_core::generations::Generation>,
        upgrades: bool,
    ) -> Played {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(tune));
        let config = cloud_config(base.clone(), true);
        let layout = config.storage.layout();
        layout.ensure_directories().unwrap();
        let (store, mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
            .unwrap()
            .unwrap();
        assert!(handle.wait_steady(Duration::from_secs(20)));
        let layout = layout.with_library_root(store.root());
        let remote = handle.fake_store().unwrap().clone();
        let upgrade = Arc::new(bunko_server::ocr::upgrade::Upgrade::new(
            layout.library(),
            None,
            Arc::new(FileFacts),
            Arc::new(bunko_library::service::NoPathLocks),
            "mokuro-bunko test".into(),
        ));
        upgrade.configure(
            &bunko_core::config::UpgradeConfig {
                enabled: upgrades,
                replace: vec!["mokuro-legacy".into(), "mokuro".into()],
            },
            &rows,
        );
        let now = ocr_common::t0();
        let clock = Arc::new(bunko_sched::rate::ManualClock::new(now));
        let mut s = settings(rows);
        s.local_processing = true;
        let mut sched = Scheduler::new(
            SchedDeps {
                layout,
                db: None,
                facts: Arc::new(FileFacts),
                locks: Arc::new(bunko_library::service::NoPathLocks),
                clock: clock.clone(),
                exec: Exec::Inline,
                upgrade: Some(upgrade),
                generator: "mokuro-bunko test".into(),
                version: "0.8.0-test".into(),
            },
            s,
        );
        if remote.config().lease {
            // The claim's answer, before any work is handed out.
            eventually_sync("the claim's answer", || {
                remote
                    .lease()
                    .is_some_and(|l| l.event() != bunko_remote::status::LeaseEvent::Claiming)
            });
        }
        sched.handle(Msg::Tick);
        let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
        let catalog: bunko_proto::Catalog = serde_json::from_value(serde_json::json!({
            "engines": ocr_common::ENGINES,
            "detectors": ["ppocr-manga"],
            "devices": [{"id": "cpu", "label": "CPU"}],
            "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
        }))
        .unwrap();
        sched.handle(Msg::LocalUp {
            ops: tx,
            catalog,
            host: bunko_proto::HostInfo {
                cpu: "Test CPU".into(),
                backend: "cpu".into(),
                ..Default::default()
            },
        });
        let local = sched
            .machines
            .values()
            .find(|m| m.local)
            .unwrap()
            .pid
            .clone();
        Played {
            dir,
            fake,
            remote,
            handle,
            sched,
            clock,
            now,
            ops,
            local,
            ran: Vec::new(),
            _mount: mount,
        }
    }

    fn event(&mut self, event: Event) {
        let pid = self.local.clone();
        self.sched.handle(Msg::Event { pid, event });
    }

    /// `seconds` later: a tick, and the worker does at once whatever it is handed.
    fn tick(&mut self, seconds: f64) {
        self.now += seconds;
        self.clock.set(self.now);
        self.sched.handle(Msg::Tick);
        while let Ok(op) = self.ops.try_recv() {
            match op {
                Op::OpenSession { sid, .. } => self.event(ready(&sid)),
                Op::CloseSession { sid } => self.event(exit(&sid, Some(0))),
                Op::Volume(v) => {
                    let job = self.sched.sessions[&v.sid].jobs[&v.claim].job.clone();
                    self.ran.push(job);
                    self.event(started(&v.sid, &v.claim, 3));
                    let out = self
                        .dir
                        .path()
                        .join("storage/.processing")
                        .join(&v.sid)
                        .join(&v.claim);
                    std::fs::create_dir_all(&out).unwrap();
                    let result = out.join(bunko_proto::RESULT_FILE);
                    let current = bunko_layout::sidecar::engine_revision("hayai-nova");
                    std::fs::write(&result, hayai_vol3(current, None)).unwrap();
                    let sha = bunko_server::ocr::collect::sha256_file(&result).unwrap();
                    self.event(Event::VolumeDone {
                        sid: v.sid,
                        id: v.claim,
                        pages: 3,
                        failed_pages: 0,
                        seconds: 2.0,
                        stats: serde_json::Value::Null,
                        cpu_pressure: None,
                        other_cpu: None,
                        sidecar_sha256: Some(sha),
                    });
                }
                _ => {}
            }
        }
    }

    fn cloud_bytes(&self, rel: &str) -> Vec<u8> {
        let node = self.fake.node_at(&format!("{ROOT}/{rel}")).unwrap();
        self.fake.content(&node.pid).unwrap()
    }

    /// The kinds in the storage status' list of problems.
    fn problems(&self) -> Vec<String> {
        bunko_server::storage::storage_problems(&self.handle, &self.handle.health(), 0, None)
            .iter()
            .map(|p| p["kind"].as_str().unwrap().to_string())
            .collect()
    }
}

/// One folder refuses writes while the library works. OCR that has to go to the cloud at
/// once there (an outdated main replaced, new OCR beside an EDITED main, an outdated
/// layer written again) fails with a record, and is tried again after its growing
/// back-off, not with every scan; what is in the folder stays as it is.
#[test]
fn replacing_a_file_in_a_folder_that_refuses_backs_off() {
    let fake = Arc::new(FakeBackend::drive_like());
    let old = bunko_layout::sidecar::engine_revision("hayai-nova") - 1;
    let edited = LEGACY.replacen('{', r#"{"edited": {"by": "mokuro-reader"}, "#, 1);
    let files = [
        ("Vol 1.mokuro", LEGACY.to_string()),
        ("Vol 2.mokuro", edited),
        ("Vol 3.mokuro", hayai_vol3(old + 1, None)),
        ("Vol 3.fast.mokuro", hayai_vol3(old, Some("fast"))),
        // Not what is asked about: the "fast" layer of the others.
        ("Vol 1.fast.mokuro", "{}".into()),
        ("Vol 2.fast.mokuro", "{}".into()),
    ];
    for (name, text) in &files {
        fake.reader_put(&format!("{ROOT}/Series/{name}"), text.as_bytes());
    }
    for v in 1..=3 {
        fake.reader_put(&format!("{ROOT}/Series/Vol {v}.cbz"), &cbz(3, 100));
    }
    fake.refuse_writes_in(&[&format!("{ROOT}/Series")]);
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.retry_base = Duration::from_millis(1);
        },
        vec![primary(), layer("g-2", "fast")],
        true,
    );
    let polls = 40;
    for _ in 0..polls * 5 {
        p.tick(p.sched.settings.poll_interval / 5.0);
    }
    for (job, record) in [
        (
            Job::upgrade("Series/Vol 1.cbz", "g-1"),
            "Series/Vol 1.cbz@upgrade",
        ),
        (
            Job::upgrade("Series/Vol 2.cbz", "g-1"),
            "Series/Vol 2.cbz@upgrade",
        ),
        (Job::new("Series/Vol 3.cbz", "g-2"), "Series/Vol 3.cbz@fast"),
    ] {
        let runs = p.ran.iter().filter(|j| **j == job).count();
        // After 1, 4 and 16 polls: far from one run a poll.
        assert!(
            (2..=4).contains(&runs),
            "{job:?}: {runs} runs in {polls} polls"
        );
        assert!(
            p.sched.failures[record].to_string().contains("403"),
            "{:?}",
            p.sched.failures
        );
    }
    assert_eq!(
        bunko_store::LibraryStore::health(&*p.remote),
        bunko_store::Health::Online
    );
    for (name, text) in &files {
        assert_eq!(
            p.cloud_bytes(&format!("Series/{name}")),
            text.as_bytes(),
            "{name}"
        );
    }

    // Once the folder takes writes, the next tries land.
    p.fake.refuse_writes_in(&[]);
    p.tick(3601.0);
    for _ in 0..20 {
        p.tick(1.0);
    }
    assert_ne!(p.cloud_bytes("Series/Vol 1.mokuro"), files[0].1.as_bytes());
    assert_ne!(
        p.cloud_bytes("Series/Vol 3.fast.mokuro"),
        files[3].1.as_bytes()
    );
    assert!(p.sched.failures.is_empty(), "{:?}", p.sched.failures);
}

/// The same while the store holds back many removals for the admin (`Suspect`): work is
/// claimed then too, for days perhaps.
#[test]
fn replacing_a_file_in_a_folder_that_refuses_backs_off_while_suspect() {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), LEGACY.as_bytes());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(3, 100));
    for i in 0..10 {
        fake.reader_put(&format!("{ROOT}/Other/f{i}.jpg"), b"x");
    }
    fake.refuse_writes_in(&[&format!("{ROOT}/Series")]);
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.retry_base = Duration::from_millis(1);
            c.suspect_min_removals = 3;
        },
        vec![primary()],
        true,
    );
    let health = |p: &Played| bunko_store::LibraryStore::health(&*p.remote);
    for i in 0..10 {
        p.fake.reader_delete(&format!("{ROOT}/Other/f{i}.jpg"));
    }
    p.remote.feed().poll_now();
    eventually_sync("suspect", || health(&p) == bunko_store::Health::Suspect);
    let polls = 20;
    for _ in 0..polls * 5 {
        p.tick(p.sched.settings.poll_interval / 5.0);
    }
    assert_eq!(health(&p), bunko_store::Health::Suspect);
    // After 1, 4 and 16 polls.
    let runs = p.ran.len();
    assert!((2..=4).contains(&runs), "{runs} runs in {polls} polls");
    assert!(
        p.sched.failures["Series/Vol 1.cbz@upgrade"]
            .to_string()
            .contains("403"),
        "{:?}",
        p.sched.failures
    );
    assert_eq!(p.cloud_bytes("Series/Vol 1.mokuro"), LEGACY.as_bytes());
}

/// While many removals are held back, the storage status says what Bunko does by itself and
/// what to do about files that should not be gone; for the library folder itself too.
#[test]
fn held_back_removals_are_among_the_storage_problems() {
    let (fake, _lib) = fake_library();
    for i in 0..10 {
        fake.reader_put(&format!("{ROOT}/Other/f{i}.jpg"), b"x");
    }
    let p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.suspect_min_removals = 3;
        },
        vec![primary()],
        false,
    );
    let suspect = |root: bool| {
        eventually_sync("suspect", || {
            use bunko_remote::EngineState::Suspect;
            matches!(p.remote.engine_state(), Suspect { root_changed, .. } if root_changed == root)
        });
        let problems =
            bunko_server::storage::storage_problems(&p.handle, &p.handle.health(), 0, None);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0]["kind"], "storage-conflict");
        let word = |key: &str| problems[0][key].as_str().unwrap().to_string();
        (word("text"), word("hint"))
    };
    for i in 0..10 {
        p.fake.reader_delete(&format!("{ROOT}/Other/f{i}.jpg"));
    }
    p.remote.feed().poll_now();
    let files = suspect(false);
    assert_eq!(
        files.0,
        "Many files disappeared from the cloud folder at once: Bunko holds those removals"
    );
    assert_eq!(
        files.1,
        "Bunko lists the folder again every 10 minutes. When two lists in a row miss the same files, it takes them out of the library by itself. If they should not be gone, put them back before that, for example from the provider's trash."
    );
    p.fake.reader_rename(ROOT, "elsewhere");
    p.remote.feed().poll_now();
    let root = suspect(true);
    assert_eq!(
        root.0,
        "The cloud folder was removed, renamed or moved: Bunko holds the removal of its files"
    );
    assert_eq!(
        root.1,
        "Put it back in its place, under its old name. Bunko looks every 10 minutes and then goes on by itself; until then it removes nothing. If you moved it on purpose, disconnect the library in Storage and connect it again."
    );
}

/// A result whose name the provider refuses (new OCR beside an EDITED main of a volume with
/// a `?`, on a provider that takes no new `?`) fails the same way: a record and a growing
/// back-off, not a run with every scan. The conflicts name it once.
#[test]
fn a_result_with_a_name_the_provider_refuses_backs_off() {
    let fake = Arc::new(FakeBackend::onedrive_like());
    let edited = LEGACY.replacen('{', r#"{"edited": {"by": "mokuro-reader"}, "#, 1);
    fake.reader_put(&format!("{ROOT}/Series/Who? 1.mokuro"), edited.as_bytes());
    fake.reader_put(&format!("{ROOT}/Series/Who? 1.cbz"), &cbz(3, 100));
    fake.refuse_in_new_names("?");
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.retry_base = Duration::from_millis(1);
        },
        vec![primary()],
        true,
    );
    let polls = 20;
    for _ in 0..polls * 5 {
        p.tick(p.sched.settings.poll_interval / 5.0);
    }
    // After 1, 4 and 16 polls.
    let runs = p.ran.len();
    assert!((2..=4).contains(&runs), "{runs} runs in {polls} polls");
    assert!(
        p.sched.failures["Series/Who? 1.cbz@upgrade"]
            .to_string()
            .contains("invalid name"),
        "{:?}",
        p.sched.failures
    );
    let conflicts = p.remote.conflicts();
    assert!(
        conflicts.len() == 1
            && conflicts[0].0 == "failed-op"
            && conflicts[0].1.starts_with("Series/Who? 1."),
        "{conflicts:?}"
    );
    assert!(p.remote.outbox().is_empty(), "{:?}", p.remote.outbox());
    assert_eq!(p.cloud_bytes("Series/Who? 1.mokuro"), edited.as_bytes());
}

/// The first OCR result of a volume the storage lists and would not take a new file for: the
/// volume is not read with every scan either. Whether the storage says so when it is asked
/// about the name or only when the file is made, and for whichever reason, there is one
/// record, at most one entry, and no copy of the result left.
#[test]
fn a_volume_whose_first_result_is_refused_backs_off() {
    use bunko_remote::BErr;
    for (made, why) in [
        (None, "invalid name"),
        (Some(BErr::InvalidName), "invalid name"),
        (Some(BErr::TooLarge), "too large"),
        // Nothing listed has the name: something Bunko does not list, say.
        (Some(BErr::NameConflict), "name already exists"),
        (Some(BErr::PreconditionFailed), "precondition failed"),
        (Some(BErr::NotFound), "not found"),
    ] {
        let asked = made.is_none();
        let fake = Arc::new(FakeBackend::drive_like());
        fake.reader_put(&format!("{ROOT}/Series/Re:Zero 1.cbz"), &cbz(3, 100));
        if let Some(e) = made {
            let f = Arc::downgrade(&fake);
            fake.set_call_hook(Some(Arc::new(move |op| {
                if op == bunko_remote::fake::FakeOp::Upload
                    && let Some(f) = f.upgrade()
                {
                    f.fail_next(op, e.clone());
                }
            })));
        } else {
            fake.refuse_in_new_names(":");
        }
        let mut p = Played::start(
            fake,
            |c| {
                c.lease = false;
                c.retry_base = Duration::from_millis(1);
            },
            vec![primary()],
            false,
        );
        let polls = 20;
        for _ in 0..polls * 5 {
            p.tick(p.sched.settings.poll_interval / 5.0);
            assert!(p.remote.wait_outbox_idle(Duration::from_secs(20)));
        }
        // After 1, 4 and 16 polls, and once more where the first was handed over.
        let runs = p.ran.len();
        assert!(
            (2..=5).contains(&runs),
            "{why}, {asked}: {runs} runs in {polls} polls"
        );
        assert!(
            p.sched.failures["Series/Re:Zero 1.cbz"]
                .to_string()
                .contains(why),
            "{asked}: {:?}",
            p.sched.failures
        );
        let conflicts = p.remote.conflicts();
        assert_eq!(conflicts.len(), usize::from(!asked), "{conflicts:?}");
        assert!(p.remote.outbox().is_empty(), "{:?}", p.remote.outbox());

        // Once the storage takes the name, the next try lands, and nothing is left to say.
        p.fake.refuse_in_new_names("");
        p.fake.set_call_hook(None);
        p.tick(3601.0);
        for _ in 0..20 {
            p.tick(1.0);
        }
        assert!(p.remote.wait_outbox_idle(Duration::from_secs(20)));
        assert!(!p.cloud_bytes("Series/Re:Zero 1.mokuro").is_empty());
        assert!(p.sched.failures.is_empty(), "{:?}", p.sched.failures);
        assert!(
            p.remote.conflicts().is_empty(),
            "{:?}",
            p.remote.conflicts()
        );
    }
}

/// The account may read the library and write nowhere: the marker is refused, so no
/// result could ever land. New OCR work waits and the status says why; once the library
/// takes writes, both end by themselves.
#[test]
fn a_library_that_takes_no_writes_holds_new_work_and_says_so() {
    let (fake, _lib) = fake_library();
    fake.refuse_writes_in(&[ROOT]);
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = true;
            // Tried again a second after a refusal.
            c.lease_ttl = Some(Duration::from_secs(12));
        },
        vec![primary()],
        false,
    );
    assert!(p.remote.claim_refused().unwrap().contains("403"));
    assert_eq!(
        bunko_store::LibraryStore::health(&*p.remote),
        bunko_store::Health::Online
    );
    for _ in 0..5 {
        p.tick(1.0);
    }
    assert!(p.sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    assert_eq!(p.ran, [], "no OCR whose result could not land");
    assert_eq!(p.sched.queue_hold(), Some("storage-not-writable"));
    assert_eq!(p.problems(), ["storage-not-writable"]);

    p.fake.refuse_writes_in(&[]);
    eventually_sync("the lease", || p.remote.claim_refused().is_none());
    p.tick(1.0);
    p.tick(1.0);
    assert_eq!(p.sched.queue_hold(), None);
    assert_eq!(p.ran, [Job::new("Series/Vol 2.cbz", "g-1")]);
    assert_eq!(p.problems(), Vec::<String>::new());
    assert!(p.remote.wait_outbox_idle(Duration::from_secs(20)));
}

/// Another Bunko held the library when this one started, and has now left it: this one's
/// claim is refused, and that holds new work and shows as well as at a first claim. Once
/// this one lets the library go, it says no more about it.
#[test]
fn a_former_standby_that_may_not_write_holds_new_work_and_says_so() {
    use bunko_remote::status::LeaseEvent;
    let (fake, _lib) = fake_library();
    let marker = format!("{ROOT}/{}", bunko_remote::status::MARKER_NAME);
    let other = |state: &str| {
        serde_json::json!({
            "kind": "mokuro-bunko", "instance_id": "other", "instance_name": "laptop",
            "epoch": 5, "state": state, "ttl_s": 900,
        })
        .to_string()
    };
    fake.reader_put(&marker, other("active").as_bytes());
    fake.refuse_writes_in(&[ROOT]);
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = true;
            // Tried again a second after a refusal.
            c.lease_ttl = Some(Duration::from_secs(12));
        },
        vec![primary()],
        false,
    );
    let event = |p: &Played| p.remote.lease().map(|l| l.event());
    assert!(
        matches!(event(&p), Some(LeaseEvent::Standby { .. })),
        "{:?}",
        event(&p)
    );
    assert_eq!(p.remote.claim_refused(), None);

    p.fake.reader_put(&marker, other("released").as_bytes());
    eventually_sync("the claim to be refused", || {
        matches!(event(&p), Some(LeaseEvent::HeartbeatFailed { .. }))
    });
    assert_eq!(
        bunko_store::LibraryStore::health(&*p.remote),
        bunko_store::Health::Online
    );
    for _ in 0..5 {
        p.tick(1.0);
    }
    assert!(p.sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    assert_eq!(p.ran, [], "no OCR whose result could not land");
    assert_eq!(p.sched.queue_hold(), Some("storage-not-writable"));
    assert_eq!(p.problems(), ["storage-not-writable"]);

    // From the moment the fence shuts, before the lease task has answered.
    p.remote.lease().unwrap().fence().shut();
    assert_eq!(p.remote.claim_refused(), None);
    p.remote.release_lease(Duration::from_secs(20)).unwrap();
    assert_eq!(p.remote.claim_refused(), None);
    assert_eq!(p.problems(), Vec::<String>::new());
}

/// The library as [`fake_library`], held by another Bunko (`laptop`) whose marker is fresh.
fn library_of_another() -> Arc<FakeBackend> {
    let (fake, _lib) = fake_library();
    let other = serde_json::json!({
        "kind": "mokuro-bunko", "instance_id": "other", "instance_name": "laptop",
        "epoch": 5, "state": "active", "ttl_s": 900,
    });
    fake.reader_put(
        &format!("{ROOT}/{}", bunko_remote::status::MARKER_NAME),
        other.to_string().as_bytes(),
    );
    fake
}

/// A standby whose look at the other Bunko's marker fails wrote nothing and was refused
/// nothing: the library is still the other one's, as far as this one knows.
#[test]
fn a_standby_whose_look_at_the_marker_fails_still_names_the_other_bunko() {
    use bunko_remote::fake::FakeOp;
    use bunko_remote::status::LeaseEvent;
    let mut p = Played::start(
        library_of_another(),
        |c| {
            c.lease = true;
            // Looked again a second after a failure.
            c.lease_ttl = Some(Duration::from_secs(12));
        },
        vec![primary()],
        false,
    );
    assert_eq!(p.problems(), ["storage-lease"]);
    for _ in 0..3 {
        p.fake.fail_next(
            FakeOp::FindNamed,
            bunko_remote::BErr::Transient("connection reset".into()),
        );
    }
    let before = p.fake.calls(FakeOp::FindNamed);
    p.remote.lease().unwrap().check_now();
    // The second look starts once the first one's failure is told.
    eventually_sync("a failed look", || {
        p.fake.calls(FakeOp::FindNamed) >= before + 2
    });
    let event = p.remote.lease().unwrap().event();
    assert!(matches!(event, LeaseEvent::Standby { .. }), "{event:?}");
    assert_eq!(p.problems(), ["storage-lease"]);
    p.tick(1.0);
    assert_eq!(p.sched.queue_hold(), Some("storage-lease"));
    assert_eq!(p.ran, []);
}

/// The first claim cannot read who uses the library: new work waits until it can, and the
/// status speaks of the look, not of write access.
#[test]
fn a_first_claim_that_cannot_look_holds_new_work_without_blaming_write_access() {
    use bunko_remote::fake::FakeOp;
    let (fake, _lib) = fake_library();
    for _ in 0..3 {
        fake.fail_next(
            FakeOp::FindNamed,
            bunko_remote::BErr::Transient("connection reset".into()),
        );
    }
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = true;
            c.lease_ttl = Some(Duration::from_secs(12));
        },
        vec![primary()],
        false,
    );
    assert_eq!(p.problems(), ["storage-offline"]);
    assert_eq!(p.remote.claim_refused(), None);
    p.tick(1.0);
    assert_eq!(p.sched.queue_hold(), Some("storage-offline"));
    assert_eq!(p.ran, []);

    eventually_sync("the claim", || {
        !bunko_store::LibraryStore::claiming(&*p.remote)
    });
    p.tick(1.0);
    p.tick(1.0);
    assert_eq!(p.sched.queue_hold(), None);
    assert_eq!(p.ran, [Job::new("Series/Vol 2.cbz", "g-1")]);
    assert_eq!(p.problems(), Vec::<String>::new());
}

/// A standby takes no new work either while many removals wait for the admin (`Suspect`).
#[test]
fn a_standby_holds_new_work_while_suspect() {
    let fake = library_of_another();
    for i in 0..10 {
        fake.reader_put(&format!("{ROOT}/Other/f{i}.jpg"), b"x");
    }
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = true;
            c.suspect_min_removals = 3;
        },
        vec![primary()],
        false,
    );
    for i in 0..10 {
        p.fake.reader_delete(&format!("{ROOT}/Other/f{i}.jpg"));
    }
    p.remote.feed().poll_now();
    eventually_sync("suspect", || {
        bunko_store::LibraryStore::health(&*p.remote) == bunko_store::Health::Suspect
    });
    for _ in 0..5 {
        p.tick(1.0);
    }
    assert!(p.sched.owed.volumes.contains_key("Series/Vol 2.cbz"));
    assert_eq!(p.sched.queue_hold(), Some("storage-lease"));
    assert_eq!(p.ran, [], "the other Bunko reads it");
}

/// A first claim that failed because the sign-in lapsed under it is no library that takes
/// no writes: once the account is signed in again, work goes on without waiting for the
/// lease's next try.
#[test]
fn a_claim_that_failed_on_a_lapsed_sign_in_holds_no_work_after_it() {
    use bunko_remote::status::LeaseEvent;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let (fake, _lib) = fake_library();
    // The first upload is the marker: nothing else may be sent before it.
    fake.fail_next(
        bunko_remote::fake::FakeOp::Upload,
        bunko_remote::BErr::AuthRevoked,
    );
    bunko_server::storage::testing::register(&base, fake);
    let config = cloud_config(base, true);
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let (_store, _mount, handle) = bunko_server::storage::open_library_store(&config, &layout)
        .unwrap()
        .unwrap();
    let remote = handle.fake_store().unwrap().clone();
    eventually_sync("the claim to fail", || {
        matches!(
            remote.lease().map(|l| l.event()),
            Some(LeaseEvent::HeartbeatFailed { .. })
        )
    });
    remote.reauthorized();
    eventually_sync("the store back online", || {
        bunko_store::LibraryStore::health(&*remote) == bunko_store::Health::Online
    });
    assert!(
        bunko_store::LibraryStore::claiming(&*remote),
        "the lease's next try is not due yet"
    );
    assert_eq!(remote.claims_held(), None);
}

/// A folder that refuses keeps its results waiting, and the storage status names it.
#[test]
fn a_refusing_folder_is_among_the_storage_problems() {
    let (fake, _lib) = fake_library();
    fake.refuse_writes_in(&[&format!("{ROOT}/Series")]);
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.retry_base = Duration::from_millis(1);
        },
        vec![primary()],
        false,
    );
    assert_eq!(p.problems(), Vec::<String>::new());
    p.tick(1.0);
    p.tick(1.0);
    assert_eq!(p.ran, [Job::new("Series/Vol 2.cbz", "g-1")]);
    eventually_sync("the problem", || p.problems() == ["storage-refused"]);
    assert!(p.sched.failures.is_empty(), "{:?}", p.sched.failures);
    p.fake.refuse_writes_in(&[]);
    assert!(p.remote.wait_outbox_idle(Duration::from_secs(20)));
    assert_eq!(p.problems(), Vec::<String>::new());
}

/// The page keeps the line breaks of a problem, so the storage's own answer is put on one
/// line of it.
#[test]
fn a_storages_answer_of_several_lines_is_shown_on_one() {
    use bunko_remote::fake::FakeOp;
    let (fake, _lib) = fake_library();
    let again = Arc::downgrade(&fake);
    fake.set_call_hook(Some(Arc::new(move |op| {
        if op == FakeOp::Upload
            && let Some(fake) = again.upgrade()
        {
            let answer = "<html>\n  <h1>Busy</h1>\r\n</html>\n";
            fake.fail_next(op, bunko_remote::BErr::Transient(answer.into()));
        }
    })));
    let mut p = Played::start(
        fake,
        |c| {
            c.lease = false;
            c.retry_base = Duration::from_millis(1);
        },
        vec![primary()],
        false,
    );
    p.tick(1.0);
    p.tick(1.0);
    eventually_sync("the problem", || p.problems() == ["storage-refused"]);
    let shown =
        bunko_server::storage::storage_problems(&p.handle, &p.handle.health(), 0, None).remove(0);
    let hint = shown["hint"].as_str().unwrap();
    assert!(hint.contains("<html> <h1>Busy</h1> </html>"), "{hint}");
    assert!(!hint.contains('\n'), "{hint}");
}

/// The same while many removals wait for the admin (`Suspect`), and while the whole
/// library is listed again: the pause between two tries grows, and the status names the
/// folder.
#[test]
fn a_refusing_folder_backs_off_and_is_named_while_suspect_or_listing() {
    for listing in [false, true] {
        let (fake, _lib) = fake_library();
        for i in 0..10 {
            fake.reader_put(&format!("{ROOT}/Other/f{i}.jpg"), b"x");
        }
        fake.refuse_writes_in(&[&format!("{ROOT}/Series")]);
        let mut p = Played::start(
            fake,
            |c| {
                c.lease = false;
                c.retry_base = Duration::from_millis(50);
                c.suspect_min_removals = 3;
            },
            vec![primary()],
            false,
        );
        let (go_on, wait) = std::sync::mpsc::channel::<()>();
        if listing {
            let wait = std::sync::Mutex::new(wait);
            p.fake.set_list_hook(Some(Arc::new(move |_| {
                let _ = wait.lock().unwrap().recv();
            })));
            p.fake.lose_cursor();
        } else {
            for i in 0..10 {
                p.fake.reader_delete(&format!("{ROOT}/Other/f{i}.jpg"));
            }
        }
        let there = |p: &Played| match bunko_store::LibraryStore::health(&*p.remote) {
            bunko_store::Health::Syncing { .. } => listing,
            bunko_store::Health::Suspect => !listing,
            _ => false,
        };
        p.remote.feed().poll_now();
        eventually_sync("the state", || there(&p));
        p.tick(1.0);
        p.tick(1.0);
        assert_eq!(p.ran, [Job::new("Series/Vol 2.cbz", "g-1")]);
        // Pauses of 0.1, 0.2, 0.4, 0.8 and 1.6 s. One that does not grow is 0.3 s at most.
        let uploads = || p.fake.calls(bunko_remote::fake::FakeOp::Upload);
        eventually_sync("the first try", || uploads() > 0);
        std::thread::sleep(Duration::from_secs(3));
        let tries = uploads();
        assert!(tries <= 6, "listing: {listing}: {tries} tries in 3 s");
        eventually_sync("the problem", || {
            p.problems().iter().any(|k| k == "storage-refused")
        });
        assert!(there(&p), "listing: {listing}");
        drop(go_on);
    }
}
