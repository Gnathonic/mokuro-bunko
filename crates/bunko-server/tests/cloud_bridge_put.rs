//! Writes through the bridge WebDAV into a cloud library (0.8 §10), over real HTTP: a
//! whole server (its own OCR processor on `FakePipeline`) listens on a TCP port, and
//! `reqwest` PUTs, MOVEs and COPYs into the in-memory `FakeBackend`.
//!
//! - A new volume lands in the cloud with its exact bytes (digest checked, verdict
//!   headers, ETag), and is then OCR'd: its `.mokuro` appears in the cloud too.
//! - An overwrite replaces the cloud file (one copy), `If-Match` travels with it, and
//!   a stale `If-Match` is a 412 that changes nothing.
//! - A reader's sidecar `.mokuro` PUT lands; re-sending it unchanged edits nothing.
//! - A damaged body (bad `Content-Digest`) is refused and leaves nothing behind.
//! - While this Bunko is still claiming the library (its marker write), a PUT (and a
//!   MOVE) is a clean 503 with a short `Retry-After`, saying so, and the admin storage
//!   status says the same; while another Bunko holds the lease it is a 503 naming that.
//! - No PUT, failed or not, leaves a staging file or a `state.sqlite` staging row.
//! - A volume's MOVE answers with the cover Bunko made for it already moved along;
//!   a cover Bunko made at the new name gives way to it (its node moves).

// Fixtures are checked with std::fs on purpose (the store's state folder is local).
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::{TokenKind, UserStatus};
use bunko_remote::fake::FakeBackend;
use bunko_server::app::{ServeOptions, Services, assemble, start_library_services};
use serde_json::Value;
use sha2::Digest as _;
use tokio_util::sync::CancellationToken;

const ROOT: &str = "mokuro-reader";

/// A `.cbz` of `pages` small PNG pages (real images: covers and OCR decode them).
fn cbz(pages: usize, seed: u8) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        let img = image::RgbImage::from_fn(24, 32, |x, y| {
            image::Rgb([
                (x * 9) as u8,
                (y * 7) as u8,
                (i as u8 * 40).wrapping_add(seed),
            ])
        });
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        z.start_file(format!("{:03}.png", i + 1), opts).unwrap();
        z.write_all(&png).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn mokuro(volume: &str, pages: usize, text: &str) -> Vec<u8> {
    let pages: Vec<Value> = (0..pages)
        .map(|i| {
            serde_json::json!({"img_path": format!("{:03}.png", i + 1), "img_width": 24,
                "img_height": 32, "blocks": [{"box": [1, 1, 5, 5], "lines": [text]}]})
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "version": "0.2.5", "title": "Series", "title_uuid": "t-uuid",
        "volume": volume, "volume_uuid": format!("{volume}-uuid"), "pages": pages,
    }))
    .unwrap()
}

fn fake_library(fake: FakeBackend) -> Arc<FakeBackend> {
    let fake = Arc::new(fake);
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(2, 1));
    fake.reader_put(
        &format!("{ROOT}/Series/Vol 1.mokuro"),
        &mokuro("Vol 1", 2, "first"),
    );
    fake
}

/// No lease (writes may leave at once); quick retries and queue-file floor.
fn no_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.queue_floor = Some(Duration::from_millis(200));
    c.retry_base = Duration::from_millis(50);
}

/// The lease runs (a claim holds the library once its marker is written).
fn quick_claim(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = true;
    c.retry_base = Duration::from_millis(50);
}

struct FakeLocal(bunko_processor::FakePipeline);

impl bunko_server::ocr::LocalProcessorFactory for FakeLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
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

fn config(base: PathBuf) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.storage.library.backend = LibraryBackend::GDrive;
    c.server.serve_readers = true;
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

/// One server over the cloud library, listening on a loopback port.
struct Server {
    _dir: tempfile::TempDir,
    services: Services,
    stop: CancellationToken,
    running: tokio::task::JoinHandle<()>,
    url: String,
    http: reqwest::Client,
    token: String,
}

struct Resp {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Server {
    async fn start(fake: &Arc<FakeBackend>, tune: bunko_server::storage::testing::Tune) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(tune));
        let opts = options();
        let services = Services::new(config(base), None, &opts).unwrap();
        services
            .db
            .create_user("boss", "pass1234", Role::Admin, UserStatus::Active, "")
            .unwrap();
        let token = services
            .db
            .create_auth_token("boss", TokenKind::Web, "test", None)
            .unwrap()
            .0;
        let storage = services.storage.clone().expect("a cloud library");
        let steady =
            bunko_core::mem::spawn_blocking(move || storage.wait_steady(Duration::from_secs(20)))
                .await
                .unwrap();
        assert!(steady, "the first sync finishes");
        let stop = CancellationToken::new();
        let running = start_library_services(&services, stop.clone());
        let app = assemble(&services, &opts);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server {
            _dir: dir,
            services,
            stop,
            running,
            url: format!("http://{addr}"),
            http: reqwest::Client::new(),
            token,
        }
    }

    fn store(&self) -> Arc<bunko_remote::RemoteStore<FakeBackend>> {
        self.services
            .storage
            .as_ref()
            .unwrap()
            .fake_store()
            .unwrap()
            .clone()
    }

    /// `<base>/cloud/<store>/staging/`.
    fn staging_dir(&self) -> PathBuf {
        let h = self.services.storage.as_ref().unwrap();
        h.cloud_dir
            .join(h.store_id.as_deref().unwrap())
            .join("staging")
    }

    /// Nothing is left staged: no staging file on disk, no `state.sqlite` row. The
    /// server's own writers (a cover being made) stage for a moment too, so this waits
    /// for them; an upload's leftover never goes away and fails it.
    async fn assert_no_staging_leak(&self) {
        let list = || -> (Vec<String>, Vec<String>) {
            let files = std::fs::read_dir(self.staging_dir())
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            (files, self.store().staging_rows())
        };
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let (files, rows) = list();
            if files.is_empty() && rows.is_empty() {
                return;
            }
            assert!(
                Instant::now() < until,
                "staging left: files {files:?}, rows {rows:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn dav(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Resp {
        self.dav_as("boss", method, path, headers, body).await
    }

    async fn dav_as(
        &self,
        user: &str,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Vec<u8>>,
    ) -> Resp {
        let login = format!("{user}:pass1234");
        let auth = base64::engine::general_purpose::STANDARD.encode(login);
        let mut b = self
            .http
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
                format!("{}{path}", self.url),
            )
            .header("authorization", format!("Basic {auth}"));
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        if let Some(body) = body {
            b = b.body(body);
        }
        let r = b.send().await.unwrap();
        Resp {
            status: r.status().as_u16(),
            headers: r.headers().clone(),
            body: r.bytes().await.unwrap().to_vec(),
        }
    }

    async fn put(&self, path: &str, bytes: &[u8], headers: &[(&str, &str)]) -> Resp {
        self.dav("PUT", path, headers, Some(bytes.to_vec())).await
    }

    /// A PUT stating `len` bytes whose body is never sent: the first poll of it waits
    /// half a minute and then fails. Answered within ten seconds, or the test fails.
    async fn put_unread(&self, path: &str, len: u64) -> Resp {
        let auth = base64::engine::general_purpose::STANDARD.encode("boss:pass1234");
        let body = futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Err::<bytes::Bytes, _>(std::io::Error::other("the body was read"))
        });
        let send = self
            .http
            .put(format!("{}{path}", self.url))
            .header("authorization", format!("Basic {auth}"))
            .header("content-length", len.to_string())
            .body(reqwest::Body::wrap_stream(body))
            .send();
        let r = tokio::time::timeout(Duration::from_secs(10), send)
            .await
            .expect("answered without the body")
            .unwrap();
        Resp {
            status: r.status().as_u16(),
            headers: r.headers().clone(),
            body: r.bytes().await.unwrap().to_vec(),
        }
    }

    async fn admin_storage(&self) -> Value {
        let r = self
            .http
            .get(format!("{}/_admin/api/storage", self.url))
            .header("authorization", format!("Bearer {}", self.token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        r.json().await.unwrap()
    }

    async fn idle(&self) {
        let s = self.store();
        let idle =
            bunko_core::mem::spawn_blocking(move || s.wait_outbox_idle(Duration::from_secs(30)))
                .await
                .unwrap();
        assert!(idle, "the outbox drains: {:?}", self.store().outbox());
    }

    async fn stop(self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.running).await;
        self.services.ocr.stop().await;
        self.services.library.stop().await;
    }
}

async fn eventually(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn cloud(fake: &FakeBackend, rel: &str) -> Option<Vec<u8>> {
    let n = fake.node_at(&format!("{ROOT}/{rel}"))?;
    fake.content(&n.pid)
}

async fn copies(fake: &FakeBackend, dir: &str, name: &str) -> usize {
    use bunko_remote::Backend as _;
    let parent = fake.node_at(&format!("{ROOT}/{dir}")).unwrap().pid;
    fake.find_named(&parent, name).await.unwrap().0.len()
}

fn digest(bytes: &[u8]) -> String {
    let d = sha2::Sha256::digest(bytes);
    format!(
        "sha-256=:{}:",
        base64::engine::general_purpose::STANDARD.encode(d)
    )
}

/// A new volume PUT through the bridge lands in the cloud with its bytes, then this
/// server OCRs it into the cloud; a damaged body before it leaves nothing. On a
/// Drive-like provider and on a WebDAV one (path ids, If-Match CAS).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_volume_put_lands_in_the_cloud_and_is_ocrd() {
    for (label, fake) in [
        ("drive", FakeBackend::drive_like()),
        ("webdav", FakeBackend::webdav_cas()),
    ] {
        let fake = fake_library(fake);
        let server = Server::start(&fake, no_lease).await;
        let vol = cbz(3, 7);
        let url = "/mokuro-reader/Series/Vol%202.cbz";

        // A body damaged on the way: refused, nothing in the cloud, nothing staged.
        let mut bad = vol.clone();
        let mid = bad.len() / 2;
        bad[mid] ^= 0xff;
        let r = server
            .put(url, &bad, &[("content-digest", &digest(&vol))])
            .await;
        assert_eq!(r.status, 422, "{label}: {}", r.text());
        assert_eq!(r.json()["reason"], "corrupted-in-transit", "{label}");
        assert!(cloud(&fake, "Series/Vol 2.cbz").is_none(), "{label}");
        server.assert_no_staging_leak().await;

        let r = server
            .put(url, &vol, &[("content-digest", &digest(&vol))])
            .await;
        assert_eq!(r.status, 201, "{label}: {}", r.text());
        assert_eq!(r.header("x-mokuro-upload"), Some("verified"), "{label}");
        assert_eq!(r.header("x-mokuro-digest-verified"), Some("sha-256"));
        assert_eq!(
            r.header("x-mokuro-size"),
            Some(vol.len().to_string().as_str())
        );
        let etag = r.header("etag").expect("an ETag").to_string();
        // COMMITTED before the answer (Sync, D6): the provider already has the bytes.
        assert!(
            cloud(&fake, "Series/Vol 2.cbz").as_deref() == Some(vol.as_slice()),
            "{label}: the cloud file holds the uploaded bytes"
        );
        server.assert_no_staging_leak().await;
        // The bridge serves it back with the same validator.
        let got = server.dav("GET", url, &[], None).await;
        assert_eq!(got.status, 200, "{label}");
        assert!(got.body == vol, "{label}");
        assert_eq!(got.header("etag"), Some(etag.as_str()), "{label}");
        let lib = server.services.core.layout.library();
        let meta = bunko_store::fs::metadata(lib.join("Series/Vol 2.cbz")).unwrap();
        assert!(meta.own(), "{label}: Bunko's own version (ledgered)");

        // The arrival is OCR'd, and the result reaches the cloud.
        eventually(
            &format!("{label}: the OCR result in the cloud"),
            Duration::from_secs(60),
            || cloud(&fake, "Series/Vol 2.mokuro").is_some(),
        )
        .await;
        let sidecar: Value =
            serde_json::from_slice(&cloud(&fake, "Series/Vol 2.mokuro").unwrap()).unwrap();
        assert_eq!(sidecar["volume"], "Vol 2", "{label}");
        assert_eq!(sidecar["pages"].as_array().map(Vec::len), Some(3));
        server.idle().await;
        assert_eq!(copies(&fake, "Series", "Vol 2.cbz").await, 1, "{label}");
        assert_eq!(copies(&fake, "Series", "Vol 2.mokuro").await, 1, "{label}");
        server.assert_no_staging_leak().await;
        // The upload is on record as the admin's.
        let owner = server
            .services
            .db
            .get_volume_owner("Series/Vol 2.cbz")
            .unwrap();
        assert_eq!(owner.as_deref(), Some("boss"), "{label}");
        server.stop().await;
    }
}

/// The file `name` in `folder`, both as the cloud has them, below the library.
async fn in_cloud(fake: &FakeBackend, folder: &str, name: &str) -> Option<Vec<u8>> {
    use bunko_remote::Backend as _;
    let root = fake.node_at(ROOT)?.pid;
    let folder = fake.find_named(&root, folder).await.ok()?.0;
    let file = fake.find_named(&folder.first()?.pid, name).await.ok()?.0;
    assert!(file.len() < 2, "one copy of {name}");
    fake.content(&file.first()?.pid)
}

/// One part of a request path, each byte of it that is no letter or digit escaped.
fn esc(name: &str) -> String {
    percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// A series whose name has a `:` in it, and one that is shown with a mark, go through
/// everything a server does like any other: read by OCR, given a cover and a
/// `series.json`, on the catalog's pages, served, uploaded to, renamed, deleted and
/// counted. The files Bunko writes get the cloud's own name, not the mark; inside them
/// stands the name as shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_with_a_colon_or_a_mark_is_like_any_other() {
    let names = [
        ("Re:Zero", "Re:Zero"),
        ("Ranma 1/2", "Ranma 1\u{241B}／2"),
        ("D: Gray", "D\u{241B}： Gray"),
        ("AC\\DC", "AC\u{241B}＼DC"),
        ("100\u{241B}", "100\u{241B}\u{241B}"),
    ];
    let fake = fake_library(FakeBackend::drive_like());
    let root = fake.node_at(ROOT).unwrap().pid;
    let vol = cbz(3, 7);
    for (real, _) in names {
        let folder = fake.reader_mkdir_in(&root, real);
        fake.reader_put_in(&folder.pid, &format!("{real} 1.cbz"), &vol);
    }
    let server = Server::start(&fake, no_lease).await;
    server.services.core.config.write().catalog.enabled = true;
    let library = async |path: &str| server.dav("GET", path, &[], None).await;
    for (real, shown) in names {
        // OCR and the cover.
        let until = Instant::now() + Duration::from_secs(60);
        for name in [format!("{real} 1.mokuro"), format!("{real} 1.webp")] {
            while in_cloud(&fake, real, &name).await.is_none() {
                assert!(Instant::now() < until, "{name:?} is in the cloud");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let sidecar = in_cloud(&fake, real, &format!("{real} 1.mokuro")).await;
        let sidecar: Value = serde_json::from_slice(&sidecar.unwrap()).unwrap();
        assert_eq!(sidecar["title"], *shown);
        assert_eq!(sidecar["volume"], format!("{shown} 1"));

        // Served and listed under the shown name.
        let folder = format!("/mokuro-reader/{}", esc(shown));
        let url = format!("{folder}/{}", esc(&format!("{shown} 1.cbz")));
        let got = library(&url).await;
        assert_eq!((got.status, got.body == vol), (200, true), "{url}");
        let list = server
            .dav("PROPFIND", &format!("{folder}/"), &[("depth", "1")], None)
            .await;
        assert_eq!(list.status, 207, "{folder}");
        let hrefs: Vec<String> = list
            .text()
            .split("<D:href>")
            .skip(1)
            .map(|rest| rest.split("</D:href>").next().unwrap().to_string())
            .collect();
        assert!(hrefs.iter().all(|h| h.starts_with('/')), "{hrefs:?}");
        for href in &hrefs {
            assert_ne!(library(href).await.status, 404, "{href}");
        }
        assert!(
            hrefs.iter().any(
                |h| percent_encoding::percent_decode_str(h).decode_utf8_lossy()
                    == format!("/mokuro-reader/{shown}/{shown} 1.mokuro")
            ),
            "{hrefs:?}"
        );
        // The queue file as this server answers it.
        let queue = library(&format!("{folder}/.mokuro-series-queue.json")).await;
        assert_eq!(queue.status, 200, "{folder}: {}", queue.text());
    }

    // The catalog.
    let until = Instant::now() + Duration::from_secs(30);
    let all = loop {
        server.services.library.recompile_all_now().await;
        server.idle().await;
        let all = library("/catalog/api/library").await;
        assert_eq!(all.status, 200, "{}", all.text());
        let all = all.json();
        let rows = all["series"].as_array().unwrap();
        if rows.iter().all(|s| s["cover"].is_string()) {
            break all;
        }
        assert!(Instant::now() < until, "every series has its cover: {all}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    for (real, shown) in names {
        assert!(
            in_cloud(&fake, real, "series.json").await.is_some(),
            "{real:?}"
        );
        let row = all["series"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == *shown)
            .unwrap_or_else(|| panic!("{shown:?} is in {all}"));
        assert_eq!(row["volume_count"], 1, "{row}");
        let cover = row["cover"].as_str().unwrap();
        assert_eq!(cover, format!("{shown}/{shown} 1.webp"));
        let cover = library(&format!("/catalog/api/cover?path={}", esc(cover))).await;
        assert_eq!(cover.status, 200, "{shown:?}: {}", cover.text());
        let series = library(&format!("/catalog/api/series?name={}", esc(shown))).await;
        assert_eq!(series.status, 200, "{shown:?}: {}", series.text());
        assert_eq!(series.json()["volumes"][0]["name"], format!("{shown} 1"));
        let manifest = library(&format!(
            "/catalog/api/manifest?series={}&volume={}",
            esc(shown),
            esc(&format!("{shown} 1"))
        ))
        .await;
        assert_eq!(manifest.status, 200, "{shown:?}: {}", manifest.text());
        assert_ne!(manifest.json()["ocr"], Value::Null, "{}", manifest.text());
    }
    // Analytics counts its files.
    let (_, stats) = server
        .services
        .analytics
        .library_scanner()
        .scan_now(&server.services.analytics)
        .await
        .unwrap();
    let count = names.len() as u64 + 1;
    assert_eq!((stats.series, stats.volumes), (count, count));

    // An upload beside it, a rename, a delete.
    for (real, shown) in names {
        let folder = format!("/mokuro-reader/{}", esc(shown));
        let new = format!("{folder}/{}", esc(&format!("{shown} 2.cbz")));
        let r = server.put(&new, &cbz(2, 9), &[]).await;
        assert_eq!(r.status, 201, "{new}: {}", r.text());
        assert!(
            in_cloud(&fake, real, &format!("{real} 2.cbz"))
                .await
                .is_some(),
            "{new}"
        );
        let to = format!("{folder}/{}", esc(&format!("{shown} two.cbz")));
        let to_url = format!("{}{to}", server.url);
        let r = server
            .dav("MOVE", &new, &[("destination", &to_url)], None)
            .await;
        assert_eq!(r.status, 204, "{new}: {}", r.text());
        assert!(
            in_cloud(&fake, real, &format!("{real} two.cbz"))
                .await
                .is_some(),
            "{to}"
        );
        let r = server.dav("DELETE", &to, &[], None).await;
        assert_eq!(r.status, 204, "{to}: {}", r.text());
        assert!(
            in_cloud(&fake, real, &format!("{real} two.cbz"))
                .await
                .is_none(),
            "{to}"
        );
        let kept = format!("{folder}/{}", esc(&format!("{shown} 3.cbz")));
        let r = server.put(&kept, &cbz(1, 5), &[]).await;
        assert_eq!(r.status, 201, "{kept}: {}", r.text());
    }
    server.services.analytics.flush_now().await.unwrap();
    let counted = server
        .http
        .get(format!(
            "{}/_admin/api/analytics/library?range=7d",
            server.url
        ))
        .header("authorization", format!("Bearer {}", server.token));
    let counted: Value = counted.send().await.unwrap().json().await.unwrap();
    for (_, shown) in names {
        let row = counted["uploads"]["recent"]
            .as_array()
            .unwrap()
            .iter()
            .find(|u| u["series_title"] == *shown)
            .unwrap_or_else(|| panic!("{shown:?} is in {}", counted["uploads"]));
        assert_eq!(row["volume_key"], format!("{shown}/{shown} 3.cbz"), "{row}");
    }
    server.stop().await;
}

/// An overwrite replaces the cloud file in place (one copy); the client's If-Match
/// travels with the publish, so a stale one is a 412 that changes nothing. A reader's
/// sidecar PUT lands too, and re-sending it unchanged edits nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_overwrite_and_a_sidecar_put_land_in_the_cloud() {
    let fake = fake_library(FakeBackend::webdav_cas());
    let server = Server::start(&fake, no_lease).await;
    let url = "/mokuro-reader/Series/Vol%201.cbz";
    let head = server.dav("HEAD", url, &[], None).await;
    let etag = head.header("etag").unwrap().to_string();
    // Bunko holds the archive's name while it writes the cover beside it, and a PUT does not
    // wait for it (423): the cover first.
    let locks = server.services.dav.write_locks();
    eventually("the cover is there", Duration::from_secs(30), || {
        cloud(&fake, "Series/Vol 1.webp").is_some() && locks.held_count() == 0
    })
    .await;

    let v2 = cbz(2, 99);
    let r = server.put(url, &v2, &[("if-match", &etag)]).await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(cloud(&fake, "Series/Vol 1.cbz").as_deref() == Some(v2.as_slice()));
    assert_eq!(copies(&fake, "Series", "Vol 1.cbz").await, 1);
    let new_etag = r.header("etag").unwrap().to_string();
    assert_ne!(new_etag, etag);
    server.assert_no_staging_leak().await;

    // The old ETag is stale now: 412, the cloud keeps v2.
    let v3 = cbz(2, 123);
    let r = server.put(url, &v3, &[("if-match", &etag)]).await;
    assert_eq!(r.status, 412, "{}", r.text());
    assert!(cloud(&fake, "Series/Vol 1.cbz").as_deref() == Some(v2.as_slice()));
    // A create-only PUT over an existing file: 412 as well.
    let r = server.put(url, &v3, &[("if-none-match", "*")]).await;
    assert_eq!(r.status, 412, "{}", r.text());
    server.assert_no_staging_leak().await;

    // The reader uploads a sidecar (backfill, an edit).
    let side_url = "/mokuro-reader/Series/Vol%201.mokuro";
    let edited = mokuro("Vol 1", 2, "edited by the reader");
    let r = server.put(side_url, &edited, &[]).await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert_eq!(r.header("x-mokuro-upload"), Some("stored"));
    assert!(cloud(&fake, "Series/Vol 1.mokuro").as_deref() == Some(edited.as_slice()));
    // The sidecar's uploads only: the overwrite made Bunko's cover stale, and the
    // thumbnail worker may upload a new one at any time.
    let sidecar_uploads = || {
        fake.upload_log()
            .iter()
            .filter(|n| n.as_str() == "Vol 1.mokuro")
            .count()
    };
    let uploads = sidecar_uploads();
    // Sent again unchanged: nothing is rewritten.
    let r = server.put(side_url, &edited, &[]).await;
    assert_eq!(r.status, 204, "{}", r.text());
    server.idle().await;
    assert_eq!(sidecar_uploads(), uploads, "{:?}", fake.upload_log());
    // A new sidecar next to a new volume (a reader that OCR'd it itself).
    let r = server
        .put(
            "/mokuro-reader/Series/Vol%209.mokuro",
            &mokuro("Vol 9", 1, "x"),
            &[],
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(cloud(&fake, "Series/Vol 9.mokuro").is_some());
    server.idle().await;
    server.assert_no_staging_leak().await;

    // A full cloud account: 507 (disk-full, no retry), nothing staged.
    fake.set_quota(Some(1));
    let r = server
        .put("/mokuro-reader/Series/Vol%204.cbz", &cbz(2, 4), &[])
        .await;
    assert_eq!(r.status, 507, "{}", r.text());
    assert_eq!(r.json()["reason"], "disk-full");
    assert_eq!(r.json()["retry"], false);
    assert!(
        r.json()["detail"]
            .as_str()
            .unwrap()
            .contains("library storage is full"),
        "{}",
        r.text()
    );
    assert!(cloud(&fake, "Series/Vol 4.cbz").is_none());
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// Free bytes of [`short_disk`]'s 10 GiB disk (its floor: 5 % of it).
static SHORT_DISK_FREE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(5 << 30);

/// [`no_lease`] on a 10 GiB disk whose free space the test sets.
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
    no_lease(c);
    c.disk = bunko_remote::disk::DiskProbe::new(Short);
}

/// A PUT whose stated length does not fit above the free-space floor is refused (507)
/// before its body is taken in: nothing is staged or sent to the cloud; the same PUT
/// works once there is room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_longer_than_the_room_above_the_floor_is_507_before_its_body() {
    use std::sync::atomic::Ordering::SeqCst;
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, short_disk).await;
    let body = cbz(2, 6);
    assert!(body.len() > 100, "{}", body.len());
    // 100 bytes above the floor (5 % of the disk): less than the body.
    SHORT_DISK_FREE.store((10u64 << 30) / 100 * 5 + 100, SeqCst);
    // The body is never there to read (its first poll waits, then fails): the answer
    // comes from the stated length alone.
    let r = server
        .put_unread("/mokuro-reader/Series/Vol%206.cbz", body.len() as u64)
        .await;
    assert_eq!(r.status, 507, "{}", r.text());
    assert!(
        r.json()["detail"]
            .as_str()
            .is_some_and(|d| d.contains("server's disk is full")),
        "{}",
        r.text()
    );
    assert!(cloud(&fake, "Series/Vol 6.cbz").is_none());
    server.assert_no_staging_leak().await;
    // Room again: the retry lands.
    SHORT_DISK_FREE.store(5 << 30, SeqCst);
    let r = server
        .put("/mokuro-reader/Series/Vol%206.cbz", &body, &[])
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert_eq!(cloud(&fake, "Series/Vol 6.cbz"), Some(body));
    server.idle().await;
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// A new name the provider refuses (OneDrive takes no `?`) is a 400 before the body is
/// read, and nothing of it stays: no staged file, no outbox op, no conflict entry. The
/// same for MKCOL, COPY and MOVE. A file listed under such a name is replaced as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_name_the_provider_refuses_is_400_before_its_body() {
    let fake = fake_library(FakeBackend::onedrive_like());
    fake.reader_put(&format!("{ROOT}/Series/Who?.mokuro"), b"{}");
    for listed in [
        "Series/Why?.cbz",
        "Listed?/Who?.cbz",
        "From/Who?.cbz",
        "To/Old.cbz",
        "Deep/Sub/New?/a.cbz",
        "To/Sub/Old.cbz",
        "Folder/It?/a.cbz",
        "File/It?",
        "Both/Sub?/a.cbz",
        "Onto/Sub?/b.cbz",
    ] {
        fake.reader_put(&format!("{ROOT}/{listed}"), b"listed");
    }
    fake.refuse_in_new_names("?");
    let server = Server::start(&fake, no_lease).await;
    server.idle().await;
    let refused = |r: Resp| {
        assert_eq!(r.status, 400, "{}", r.text());
        let text = r.text();
        assert!(text.contains("does not take this name"), "{text}");
    };
    refused(
        server
            .put_unread("/mokuro-reader/Series/Vol%203%3F.cbz", 1000)
            .await,
    );
    refused(
        server
            .dav("MKCOL", "/mokuro-reader/Why%3F/", &[], None)
            .await,
    );
    let dest = format!("{}/mokuro-reader/Series/Copy%3F.cbz", server.url);
    for method in ["COPY", "MOVE"] {
        let headers = [("destination", dest.as_str())];
        refused(
            server
                .dav(method, "/mokuro-reader/Series/Vol%201.cbz", &headers, None)
                .await,
        );
    }
    // Onto a listed entry of such a name, or with a new one of such a name inside: nothing
    // is removed for a refusal, and nothing is made.
    for (method, from, onto) in [
        ("COPY", "Series/Vol%201.cbz", "Series/Why%3F.cbz"),
        ("MOVE", "Series/Vol%201.cbz", "Series/Why%3F.cbz"),
        ("MOVE", "Series/", "Listed%3F/"),
        ("COPY", "From/", "Listed%3F/"),
        ("COPY", "From/", "To/"),
        ("COPY", "Deep/", "To/"),
        ("COPY", "Folder/", "File/"),
        ("COPY", "File/", "Folder/"),
        ("COPY", "From/", "Made/"),
    ] {
        let dest = format!("{}/mokuro-reader/{onto}", server.url);
        let headers = [("destination", dest.as_str()), ("overwrite", "T")];
        refused(
            server
                .dav(method, &format!("/mokuro-reader/{from}"), &headers, None)
                .await,
        );
        assert!(
            cloud(&fake, "Series/Vol 1.cbz").is_some(),
            "{method} {onto}"
        );
        for kept in [
            "Series/Why?.cbz",
            "Listed?/Who?.cbz",
            "To/Old.cbz",
            "To/Sub/Old.cbz",
            "Folder/It?/a.cbz",
            "File/It?",
        ] {
            assert!(
                cloud(&fake, kept).is_some(),
                "{method} {from} {onto}: {kept}"
            );
        }
        assert!(fake.node_at(&format!("{ROOT}/Made")).is_none(), "{from}");
    }
    let entries = fake.node_at(&format!("{ROOT}/Series/Copy?.cbz"));
    assert!(entries.is_none() && cloud(&fake, "Series/Vol 1.cbz").is_some());
    server.idle().await;
    server.assert_no_staging_leak().await;
    let store = server.store();
    // Bunko writes its own files into the series that is listed under such a name.
    let own = ["Listed?/.mokuro-series-queue.json", "Listed?/series.json"];
    let named = |s: &str| s.contains('?') && !own.contains(&s);
    let queued = store.outbox();
    assert!(!queued.iter().any(|o| named(&o.dest)), "{queued:?}");
    assert!(store.conflicts().is_empty(), "{:?}", store.conflicts());
    // A folder that both sides have keeps its name.
    let dest = format!("{}/mokuro-reader/Onto/", server.url);
    let r = server
        .dav(
            "COPY",
            "/mokuro-reader/Both/",
            &[("destination", dest.as_str()), ("overwrite", "T")],
            None,
        )
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(cloud(&fake, "Onto/Sub?/a.cbz").is_some());
    assert!(cloud(&fake, "Onto/Sub?/b.cbz").is_none());
    let r = server
        .put(
            "/mokuro-reader/Series/Who%3F.mokuro",
            &mokuro("Who?", 1, "mine"),
            &[],
        )
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    server.stop().await;
}

/// What is moved or copied is gone from the cloud, and the library shows it still: the
/// request is refused, and what has the other name stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_gone_from_the_cloud_replaces_nothing() {
    let fake = fake_library(FakeBackend::drive_like());
    for rel in ["From/a.cbz", "To/b.cbz", "Series/c.cbz"] {
        fake.reader_put(&format!("{ROOT}/{rel}"), rel.as_bytes());
    }
    let server = Server::start(&fake, no_lease).await;
    server.idle().await;
    let gone = ["From", "Series/Vol 1.cbz"].map(|rel| format!("{ROOT}/{rel}"));
    let _unread = gone
        .each_ref()
        .map(|p| fake.hold_page_with(&fake.node_at(p).unwrap().pid));
    for p in &gone {
        fake.reader_delete(p);
    }
    for (method, from, onto) in [
        ("MOVE", "From/", "To/"),
        ("MOVE", "Series/Vol%201.cbz", "Series/c.cbz"),
        ("COPY", "Series/Vol%201.cbz", "Series/c.cbz"),
    ] {
        let dest = format!("{}/mokuro-reader/{onto}", server.url);
        let headers = [("destination", dest.as_str()), ("overwrite", "T")];
        let from = format!("/mokuro-reader/{from}");
        let r = server.dav(method, &from, &headers, None).await;
        assert_eq!(r.status, 412, "{method} {from}: {}", r.text());
        for kept in ["To/b.cbz", "Series/c.cbz"] {
            let there = cloud(&fake, kept);
            assert_eq!(
                there.as_deref(),
                Some(kept.as_bytes()),
                "{method} {from}: {kept}"
            );
        }
    }
    assert!(fake.trashed_log().is_empty(), "{:?}", fake.trashed_log());
    server.stop().await;
}

/// A new name under which Bunko would show no entry (it shows `D: Gray` and `AC\DC` with a
/// mark, and every `␛` twice) is refused like one the provider does not take, whatever the
/// request; nothing is there to read or delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_name_bunko_would_show_another_way_is_400() {
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, no_lease).await;
    for name in [
        "D: Gray",
        "AC\\DC",
        "a\u{241B}b",
        "a\u{241B}\u{200B}／b",
        "a\tb",
    ] {
        let file = format!("/mokuro-reader/Series/{}", esc(&format!("{name}.cbz")));
        let below = format!("/mokuro-reader/{}/a.cbz", esc(name));
        let dest = format!("{}{file}", server.url);
        let to = [("destination", dest.as_str())];
        let from = "/mokuro-reader/Series/Vol%201.cbz";
        // On Windows it is a path on another drive, outside the library.
        let other_drive = cfg!(windows) && name.starts_with("D:");
        for (what, r) in [
            ("PUT", server.put(&file, &cbz(1, 3), &[]).await),
            (
                "MKCOL",
                server
                    .dav(
                        "MKCOL",
                        &format!("/mokuro-reader/{}/", esc(name)),
                        &[],
                        None,
                    )
                    .await,
            ),
            ("COPY", server.dav("COPY", from, &to, None).await),
            ("MOVE", server.dav("MOVE", from, &to, None).await),
        ] {
            assert!(
                r.status == 400 || (other_drive && r.status == 403),
                "{what} {name:?}: {} {}",
                r.status,
                r.text()
            );
        }
        // Bunko on Windows takes no path with a `\` in it.
        let no_path = cfg!(windows) && name.contains('\\');
        let r = server.put(&below, &cbz(1, 3), &[]).await;
        let status = if no_path { 400 } else { 409 };
        assert_eq!(r.status, status, "PUT below {name:?}: {}", r.text());
        // The library is there, and shows no such volume: it is gone.
        let gone = if other_drive { 404 } else { 204 };
        for (method, status) in [("GET", 404), ("DELETE", gone)] {
            let r = server.dav(method, &file, &[], None).await;
            let status = if no_path { 400 } else { status };
            assert_eq!(r.status, status, "{method} {name:?}: {}", r.text());
        }
    }
    let series = fake.node_at(&format!("{ROOT}/Series")).unwrap().pid;
    use bunko_remote::Backend as _;
    assert_eq!(
        fake.find_named(&series, "Vol 1.cbz").await.unwrap().0.len(),
        1
    );
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// The other bridge writes on a cloud library: MKCOL, COPY (a staged copy published
/// into the cloud), MOVE (by id) and DELETE (to the provider trash).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mkcol_copy_move_and_delete_work_on_a_cloud_library() {
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, no_lease).await;
    let original = cloud(&fake, "Series/Vol 1.cbz").unwrap();
    let r = server
        .dav("MKCOL", "/mokuro-reader/Other/", &[], None)
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(fake.node_at(&format!("{ROOT}/Other")).is_some());
    let dest = format!("{}/mokuro-reader/Other/Copy.cbz", server.url);
    let r = server
        .dav(
            "COPY",
            "/mokuro-reader/Series/Vol%201.cbz",
            &[("destination", &dest)],
            None,
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(cloud(&fake, "Other/Copy.cbz").as_deref() == Some(original.as_slice()));
    server.assert_no_staging_leak().await;
    let dest = format!("{}/mokuro-reader/Other/Moved.cbz", server.url);
    let r = server
        .dav(
            "MOVE",
            "/mokuro-reader/Other/Copy.cbz",
            &[("destination", &dest)],
            None,
        )
        .await;
    // A file MOVE answers 204 (as WsgiDAV's native move did, local libraries too).
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(cloud(&fake, "Other/Moved.cbz").is_some());
    assert!(cloud(&fake, "Other/Copy.cbz").is_none());
    let r = server
        .dav("DELETE", "/mokuro-reader/Other/Moved.cbz", &[], None)
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert!(cloud(&fake, "Other/Moved.cbz").is_none());
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// A client deletes a series right after its upload, while Bunko still writes beside the
/// volume: the DELETE waits until that is over, then all of the series goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_series_is_deleted_while_bunko_writes_beside_its_new_volume() {
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, no_lease).await;
    let locks = server.services.dav.write_locks().clone();
    locks.set_wait(Duration::from_secs(600));
    let r = server.dav("MKCOL", "/mokuro-reader/New/", &[], None).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let r = server
        .put("/mokuro-reader/New/Vol%201.cbz", &cbz(3, 7), &[])
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    // The lock Bunko's cover worker takes, or has already.
    let cover = server.services.dav.clone();
    let cover = cover
        .physical_path("/mokuro-reader/New/Vol 1.webp", None)
        .unwrap();
    let writing = loop {
        match locks.try_lock(&cover) {
            Some(writing) => break writing,
            None => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    };
    let over = async {
        while locks.waiting_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(writing);
    };
    let delete = server.dav("DELETE", "/mokuro-reader/New/", &[], None);
    let r = tokio::select! {
        (r, ()) = async { tokio::join!(delete, over) } => r,
        () = tokio::time::sleep(Duration::from_secs(120)) => panic!("the DELETE never waited"),
    };
    assert_eq!(r.status, 204, "{}", r.text());
    server.idle().await;
    assert!(fake.node_at(&format!("{ROOT}/New")).is_none());
    server.stop().await;
}

type Kind = (&'static str, fn() -> FakeBackend);

/// Every kind of storage a library can be on: three with ids of their own, then those whose
/// ids are paths.
fn every_kind() -> [Kind; 7] {
    [
        ("drive_like", FakeBackend::drive_like),
        ("onedrive_like", FakeBackend::onedrive_like),
        ("mega_like", FakeBackend::mega_like),
        ("webdav_cas", FakeBackend::webdav_cas),
        ("webdav_plain", FakeBackend::webdav_plain),
        ("folder_like", FakeBackend::folder_like),
        ("folder_like_ci", FakeBackend::folder_like_ci),
    ]
}

/// What Bunko remembers of `Series/Vol 1`: its uploader, its id and somebody's correction.
struct Known(PathBuf);

impl Known {
    fn note(server: &Server) -> Known {
        let db = &server.services.db;
        db.record_volume_upload("Series/Vol 1.cbz", "boss").unwrap();
        db.remember_volume_uuid("Series/Vol 1.cbz", "Vol 1-uuid")
            .unwrap();
        let edits = server._dir.path().join("storage/users/other/edits/Series");
        std::fs::create_dir_all(&edits).unwrap();
        let edit = edits.join("Vol 1.edit.mokuro");
        std::fs::write(&edit, br#"{"pages": []}"#).unwrap();
        Known(edit)
    }

    fn left(&self, server: &Server) -> [bool; 3] {
        let db = &server.services.db;
        [
            !db.volume_uploads_by("boss").unwrap().is_empty(),
            db.remembered_volume_uuid("Series/Vol 1.cbz")
                .unwrap()
                .is_some(),
            self.0.exists(),
        ]
    }
}

/// The text [`fake_library`] gave `Series/Vol 1` is in the storage. After a DELETE that left
/// the archive another can be there: Bunko makes one for a volume without.
fn has_its_text(fake: &FakeBackend) -> bool {
    cloud(fake, "Series/Vol 1.mokuro") == Some(mokuro("Vol 1", 2, "first"))
}

/// The archive goes after its text and cover: a volume whose archive the storage does not
/// let go is still one, and keeps its records.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_whose_archive_stays_keeps_its_records() {
    let fake = fake_library(FakeBackend::webdav_plain());
    let server = Server::start(&fake, no_lease).await;
    let volume = ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"];
    let there = |name: &str| cloud(&fake, &format!("Series/{name}")).is_some();
    let long = Duration::from_secs(30);
    eventually("Bunko's cover in the cloud", long, || there("Vol 1.webp")).await;
    server.idle().await;
    let known = Known::note(&server);
    assert!(has_its_text(&fake));
    fake.refuse_writes_in(&[&format!("{ROOT}/Series/Vol 1.cbz")]);
    let delete = || server.dav("DELETE", "/mokuro-reader/Series/Vol%201.cbz", &[], None);
    let r = delete().await;
    assert!(r.status >= 400, "{} {}", r.status, r.text());
    server.idle().await;
    assert_eq!([there("Vol 1.cbz"), has_its_text(&fake)], [true, false]);
    assert_eq!(known.left(&server), [true; 3]);
    fake.refuse_writes_in(&[]);
    let r = delete().await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert_eq!(known.left(&server), [false; 3]);
    server.idle().await;
    eventually("all of it gone", long, || volume.map(there) == [false; 3]).await;
    server.stop().await;
}

/// The storage goes away in the middle of a volume: an error, and everything about the
/// volume is remembered. The next DELETE finishes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_the_storage_breaks_off_is_finished_by_the_next() {
    for (name, mk) in every_kind() {
        let fake = fake_library(mk());
        let server = Server::start(&fake, no_lease).await;
        eventually("Bunko's cover", Duration::from_secs(30), || {
            cloud(&fake, "Series/Vol 1.webp").is_some()
        })
        .await;
        server.idle().await;
        let known = Known::note(&server);
        assert!(has_its_text(&fake), "{name}");
        let (weak, once) = (
            Arc::downgrade(&fake),
            std::sync::atomic::AtomicBool::new(false),
        );
        fake.set_after_hook(Some(Arc::new(move |op| {
            use bunko_remote::fake::FakeOp;
            if matches!(op, FakeOp::Trash | FakeOp::DeletePermanent)
                && !once.swap(true, std::sync::atomic::Ordering::SeqCst)
                && let Some(fake) = weak.upgrade()
            {
                for _ in 0..3 {
                    for op in [FakeOp::Trash, FakeOp::DeletePermanent] {
                        fake.fail_next(op, bunko_remote::BErr::Transient("no answer".into()));
                    }
                }
            }
        })));
        let delete = || server.dav("DELETE", "/mokuro-reader/Series/Vol%201.cbz", &[], None);
        let r = delete().await;
        assert_eq!(r.status, 503, "{name}: {}", r.text());
        assert!(r.header("retry-after").is_some(), "{name}");
        assert!(cloud(&fake, "Series/Vol 1.cbz").is_some(), "{name}");
        assert!(!has_its_text(&fake), "{name}");
        assert_eq!(known.left(&server), [true; 3], "{name}");
        let until = Instant::now() + Duration::from_secs(30);
        let r = loop {
            let r = delete().await;
            if r.status != 503 || Instant::now() > until {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert_eq!(r.status, 204, "{name}: {}", r.text());
        assert_eq!(known.left(&server), [false; 3], "{name}");
        for file in ["Vol 1.cbz", "Vol 1.mokuro"] {
            assert!(cloud(&fake, &format!("Series/{file}")).is_none(), "{name}");
        }
        assert_eq!(delete().await.status, 404, "{name}: a third time");
        server.stop().await;
    }
}

/// The storage lets the archive go and not the correction beside it: an error each time, until
/// a DELETE of the volume or the series, or a COPY that replaces the volume, takes the rest.
/// The records of the volume go with its archive, and nothing of it is listed after a yes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_correction_the_storage_keeps_is_an_error_until_it_goes() {
    let (volume, series) = (
        "/mokuro-reader/Series/Vol%201.cbz",
        "/mokuro-reader/Series/",
    );
    let other = "/mokuro-reader/Series/Vol%200.cbz";
    let correction = "Series/Vol 1.curated.mokuro";
    for (name, mk) in every_kind() {
        for (beside, next) in [
            (true, "DELETE"),
            (false, "DELETE"),
            (false, "DELETE of the series"),
            (true, "COPY"),
        ] {
            let what = format!("{name}, another volume: {beside}, {next}");
            let fake = fake_library(mk());
            fake.reader_put(&format!("{ROOT}/{correction}"), &mokuro("Vol 1", 2, "mine"));
            if beside {
                fake.reader_put(&format!("{ROOT}/Series/Vol 0.cbz"), &cbz(2, 5));
            }
            let server = Server::start(&fake, no_lease).await;
            eventually("Bunko's cover", Duration::from_secs(30), || {
                cloud(&fake, "Series/Vol 1.webp").is_some()
                    && (!beside || cloud(&fake, "Series/Vol 0.webp").is_some())
            })
            .await;
            server.idle().await;
            let known = Known::note(&server);
            let delete = |path: &'static str| server.dav("DELETE", path, &[], None);
            let look = || server.dav("PROPFIND", series, &[("depth", "1")], None);

            fake.refuse_writes_in(&[&format!("{ROOT}/{correction}")]);
            for _ in 0..2 {
                let r = delete(volume).await;
                assert!(r.status >= 400, "{what}: {} {}", r.status, r.text());
                assert!(cloud(&fake, "Series/Vol 1.cbz").is_none(), "{what}");
                assert!(cloud(&fake, correction).is_some(), "{what}");
                assert_eq!(known.left(&server), [false; 3], "{what}");
            }
            assert!(look().await.text().contains("Vol%201.curated"), "{what}");
            // What Mokuro Reader asks for after the archive.
            for path in [
                "/mokuro-reader/Series/Vol%201.mokuro",
                "/mokuro-reader/Series/Vol%201.webp",
            ] {
                let r = delete(path).await;
                assert_eq!(r.status, 204, "{what}, {path}: {}", r.text());
            }

            fake.refuse_writes_in(&[]);
            let (r, code) = match next {
                "DELETE" => (delete(volume).await, 204),
                "COPY" => {
                    let to = format!("{}{volume}", server.url);
                    let to = [("destination", to.as_str())];
                    (server.dav("COPY", other, &to, None).await, 201)
                }
                _ => (delete(series).await, 204),
            };
            assert_eq!(r.status, code, "{what}: {}", r.text());
            assert!(cloud(&fake, correction).is_none(), "{what}");
            if beside {
                assert!(!look().await.text().contains("Vol%201.curated"), "{what}");
                for path in [volume, series] {
                    let r = delete(path).await;
                    assert_eq!(r.status, 204, "{what}, {path}: {}", r.text());
                }
                assert!(cloud(&fake, "Series/Vol 0.cbz").is_none(), "{what}");
            }
            server.stop().await;
        }
    }
}

/// Somebody removed the archive in the storage itself, beside another one: it is forgotten. The
/// correction that is still there goes with a DELETE of the volume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_left_of_a_volume_in_a_storage_goes_when_it_is_deleted() {
    let volume = "/mokuro-reader/Series/Vol%201.cbz";
    let correction = "Series/Vol 1.curated.mokuro";
    for (name, mk) in every_kind() {
        let fake = fake_library(mk());
        fake.reader_put(&format!("{ROOT}/{correction}"), &mokuro("Vol 1", 2, "mine"));
        fake.reader_put(&format!("{ROOT}/Series/Vol 0.cbz"), &cbz(2, 5));
        let server = Server::start(&fake, quick_feed).await;
        eventually("Bunko's cover", Duration::from_secs(30), || {
            cloud(&fake, "Series/Vol 1.webp").is_some()
        })
        .await;
        server.idle().await;
        let known = Known::note(&server);
        fake.reader_delete(&format!("{ROOT}/Series/Vol 1.cbz"));
        eventually("it is forgotten", Duration::from_secs(30), || {
            known.left(&server) == [false; 3]
        })
        .await;
        assert!(cloud(&fake, correction).is_some(), "{name}");
        for _ in 0..2 {
            // Bunko can be taking its cover away at this moment: that is an error once.
            let until = Instant::now() + Duration::from_secs(30);
            let r = loop {
                let r = server.dav("DELETE", volume, &[], None).await;
                if r.status != 503 || Instant::now() > until {
                    break r;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            assert_eq!(r.status, 204, "{name}: {}", r.text());
            assert!(cloud(&fake, correction).is_none(), "{name}");
            assert!(cloud(&fake, "Series/Vol 1.webp").is_none(), "{name}");
        }
        assert!(cloud(&fake, "Series/Vol 0.cbz").is_some(), "{name}");
        server.stop().await;
    }
}

/// The storage finds nothing because the library folder is away: nothing is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_without_the_library_folder_is_a_503() {
    for (name, mk) in every_kind() {
        for path in [
            "/mokuro-reader/Series/Vol%201.cbz",
            "/mokuro-reader/Series/",
        ] {
            let fake = fake_library(mk());
            let server = Server::start(&fake, no_lease).await;
            eventually("Bunko's cover", Duration::from_secs(30), || {
                cloud(&fake, "Series/Vol 1.webp").is_some()
            })
            .await;
            server.idle().await;
            let known = Known::note(&server);
            let root = fake.node_at(ROOT).unwrap().pid;
            let held = fake.hold_page_with(&root);
            fake.reader_delete_pid(&root);
            let r = server.dav("DELETE", path, &[], None).await;
            assert_eq!(r.status, 503, "{name}: {path}: {}", r.text());
            assert_eq!(r.header("retry-after"), Some("60"), "{name}: {path}");
            assert_eq!(known.left(&server), [true; 3], "{name}: {path}");
            drop(held);
            server.stop().await;
        }
    }
}

/// A volume or a series that the storage does not show is no longer listed, and its DELETE is
/// refused. It works again soon after the files are back, with an hour to go to the next poll.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_comes_back_can_be_deleted_before_the_next_poll() {
    let (volume, series) = (
        "/mokuro-reader/Series/Vol%201.cbz",
        "/mokuro-reader/Series/",
    );
    // What is away, what is deleted, and the answer once the library does not list it.
    let cases = [
        ("Series/Vol 1.cbz", volume, 503),
        ("Series/Vol 1.cbz", series, 403),
        ("Series", series, 503),
    ];
    let one = async |(away, path, refused): (&str, &str, u16)| {
        let what = format!("{away} away: DELETE {path}");
        let fake = fake_library(FakeBackend::webdav_plain());
        let server = Server::start(&fake, |c| {
            no_lease(c);
            c.poll_active = Duration::from_secs(3600);
            c.poll_idle = Duration::from_secs(3600);
        })
        .await;
        eventually("Bunko's cover", Duration::from_secs(30), || {
            cloud(&fake, "Series/Vol 1.webp").is_some()
        })
        .await;
        server.idle().await;
        let known = Known::note(&server);
        let files = ["Vol 1.cbz", "Vol 1.mokuro", "Vol 1.webp"]
            .map(|name| (name, cloud(&fake, &format!("Series/{name}")).unwrap()));
        fake.reader_delete(&format!("{ROOT}/{away}"));
        let delete = || server.dav("DELETE", path, &[], None);
        // The feed looks meanwhile, so the library can list it or not: refused either way.
        let r = delete().await;
        assert!([503, 403].contains(&r.status), "{what}: {}", r.text());
        let listed = server.services.core.layout.library().join(away);
        eventually("the look", Duration::from_secs(30), || {
            !bunko_store::fs::exists(&listed)
        })
        .await;
        let r = delete().await;
        assert_eq!(r.status, refused, "{what}: {}", r.text());
        assert_eq!(known.left(&server), [true; 3], "{what}");

        for (name, bytes) in &files {
            if cloud(&fake, &format!("Series/{name}")).is_none() {
                fake.reader_put(&format!("{ROOT}/Series/{name}"), bytes);
            }
        }
        let back = Instant::now();
        let r = loop {
            let r = delete().await;
            if r.status == 204 || back.elapsed() > Duration::from_secs(30) {
                break r;
            }
            assert_eq!(known.left(&server), [true; 3], "{what}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        assert_eq!(r.status, 204, "{what}: {}", r.text());
        assert_eq!(known.left(&server), [false; 3], "{what}");
        assert!(cloud(&fake, "Series/Vol 1.cbz").is_none(), "{what}");
        server.stop().await;
    };
    let [a, b, c] = cases.map(one);
    tokio::join!(a, b, c);
}

/// A connected folder cannot take a series whole that is a disk of its own. Mokuro Reader
/// then deletes what is in it one by one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_series_folder_that_is_a_disk_is_refused_not_failed() {
    use bunko_remote::{BErr, fake::FakeOp};
    let fake = fake_library(FakeBackend::folder_like());
    let server = Server::start(&fake, no_lease).await;
    eventually("Bunko's cover", Duration::from_secs(30), || {
        cloud(&fake, "Series/Vol 1.webp").is_some()
    })
    .await;
    server.idle().await;
    let known = Known::note(&server);
    fake.fail_next(FakeOp::Trash, BErr::Unsupported);
    let r = server
        .dav("DELETE", "/mokuro-reader/Series/", &[], None)
        .await;
    assert_eq!(r.status, 403, "{}", r.text());
    assert!(r.text().contains("one by one"), "{}", r.text());
    assert!(cloud(&fake, "Series/Vol 1.cbz").is_some());
    assert_eq!(known.left(&server), [true; 3]);
    let path = "/mokuro-reader/Series/Vol%201.cbz";
    let r = server.dav("DELETE", path, &[], None).await;
    assert_eq!(r.status, 204, "{}", r.text());
    assert_eq!(known.left(&server), [false; 3]);
    server.stop().await;
}

/// What the feed brings shows at once, and no clean-up waits long.
fn quick_feed(c: &mut bunko_remote::RemoteStoreConfig) {
    no_lease(c);
    c.quiet = Duration::from_millis(200);
    c.poll_active = Duration::from_millis(100);
    c.poll_idle = Duration::from_millis(100);
}

/// A server that has seen `Series/Vol 1`, or all of `Series`, go from the storage by itself.
async fn went_by_itself(mk: fn() -> FakeBackend, rel: &str) -> (Server, Known) {
    let fake = fake_library(mk());
    let server = Server::start(&fake, quick_feed).await;
    eventually("Bunko's cover", Duration::from_secs(30), || {
        cloud(&fake, "Series/Vol 1.webp").is_some()
    })
    .await;
    server.idle().await;
    let known = Known::note(&server);
    fake.reader_delete(&format!("{ROOT}/{rel}"));
    let root = server.services.core.layout.library();
    eventually("the feed", Duration::from_secs(30), || {
        !bunko_store::fs::exists(root.join(rel))
    })
    .await;
    (server, known)
}

/// A folder or a server that lists its only volume no more: the disk can be away. Whoever
/// deletes it gets an error, and everything about it stays for when it is there again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_only_volume_of_a_path_storage_keeps_its_records() {
    for (name, mk) in every_kind().into_iter().skip(3) {
        for rel in ["Series/Vol 1.cbz", "Series"] {
            let (server, known) = went_by_itself(mk, rel).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(known.left(&server), [true; 3], "{name}: {rel}");
            let path = "/mokuro-reader/Series/Vol%201.cbz";
            let r = server.dav("DELETE", path, &[], None).await;
            assert_eq!(r.status, 503, "{name}: {rel}: {}", r.text());
            assert_eq!(known.left(&server), [true; 3], "{name}: {rel}");
            server.stop().await;
        }
    }
}

/// Bunko knows of more series that the storage does not list: what goes now can be on their disk.
fn others_are_away(server: &Server) {
    for n in 1..=2 {
        let volume = format!("Away {n}/Vol 1.cbz");
        server
            .services
            .db
            .record_volume_upload(&volume, "boss")
            .unwrap();
    }
}

/// Whoever sends another file in place of a volume that such a storage does not list now does
/// not become its uploader, nor the owner of its series when the upload makes the folder: only
/// the first uploader or an admin deletes it, before the first file is back and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_sent_in_place_of_an_unlisted_volume_stays_its_uploaders() {
    let series = "/mokuro-reader/Series";
    let volume = |n: u8| format!("{series}/Vol%20{n}.cbz");
    // What is away: one volume; the series; what is in it, with an empty folder left.
    for (away, by) in [
        ("Vol 2.cbz", "alice"),
        ("Vol 2.cbz", "boss"),
        ("", "alice"),
        ("*", "alice"),
    ] {
        let what = format!("{away:?}, {by}");
        let fake = fake_library(FakeBackend::folder_like());
        let server = Server::start(&fake, quick_feed).await;
        let db = &server.services.db;
        for user in ["alice", "bob"] {
            db.create_user(user, "pass1234", Role::Uploader, UserStatus::Active, "")
                .unwrap();
        }
        eventually(
            "who owns the series is settled",
            Duration::from_secs(30),
            || !db.series_folder_adoption_pending().unwrap(),
        )
        .await;
        let ask = async |user: &str, method: &str, path: &str, body: Option<Vec<u8>>| {
            let r = server.dav_as(user, method, path, &[], body).await;
            (r.status, r.text())
        };
        let (first, second) = (cbz(2, 7), cbz(3, 8));
        for n in [2, 3] {
            let r = ask("alice", "PUT", &volume(n), Some(first.clone())).await;
            assert_eq!(r.0, 201, "{what}: {}", r.1);
        }
        server.idle().await;
        others_are_away(&server);
        let root = server.services.core.layout.library().join("Series");
        let there = |name: &str| bunko_store::fs::exists(root.join(name));
        match away {
            "*" => {
                for e in bunko_store::fs::read_dir(&root).unwrap() {
                    let name = e.unwrap().file_name().into_string().unwrap();
                    if cloud(&fake, &format!("Series/{name}")).is_some() {
                        fake.reader_delete(&format!("{ROOT}/Series/{name}"));
                    }
                }
            }
            "" => fake.reader_delete(&format!("{ROOT}/Series")),
            file => fake.reader_delete(&format!("{ROOT}/Series/{file}")),
        }
        eventually("the feed", Duration::from_secs(30), || {
            !there("Vol 2.cbz") && there("Vol 3.cbz") == (away == "Vol 2.cbz")
        })
        .await;
        assert_eq!(bunko_store::fs::exists(&root), !away.is_empty(), "{what}");
        // Bunko can still be at work on the first uploads; a PUT does not wait for it (423).
        let locks = server.services.dav.write_locks();
        eventually("no write is under way", Duration::from_secs(30), || {
            locks.held_count() == 0
        })
        .await;

        let r = ask("bob", "PUT", &volume(2), Some(second)).await;
        assert_eq!(r.0, 201, "{what}: {}", r.1);
        let uploads = |user: &str| db.volume_uploads_by(user).unwrap();
        let refused = async |when: &str| {
            assert_eq!(db.series_folder_owner("Series").unwrap(), None, "{what}");
            assert_eq!(
                uploads("alice"),
                ["Series/Vol 2.cbz", "Series/Vol 3.cbz"],
                "{what}, {when}"
            );
            assert!(uploads("bob").is_empty(), "{what}, {when}");
            for path in [&volume(2), &volume(3), series] {
                let r = ask("bob", "DELETE", path, None).await;
                assert_eq!(r.0, 403, "{what}, {when}, {path}: {}", r.1);
            }
        };
        refused("meanwhile").await;

        server.idle().await;
        for n in [2, 3] {
            fake.reader_put(&format!("{ROOT}/Series/Vol {n}.cbz"), &first);
        }
        eventually("the first files", Duration::from_secs(30), || {
            ["Vol 2.cbz", "Vol 3.cbz"].into_iter().all(|name| {
                bunko_store::fs::metadata(root.join(name))
                    .is_ok_and(|m| m.len() == first.len() as u64)
            })
        })
        .await;
        refused("back").await;
        let r = ask(by, "DELETE", &volume(2), None).await;
        assert_eq!(r.0, 204, "{what}: {}", r.1);
        assert_eq!(uploads("alice"), ["Series/Vol 3.cbz"], "{what}");
        server.stop().await;
    }
}

/// On such a storage too a new series is its maker's, and stays so when its disk was away and
/// it is uploaded again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_series_uploaded_again_is_still_its_makers() {
    let fake = fake_library(FakeBackend::folder_like());
    let server = Server::start(&fake, quick_feed).await;
    let db = &server.services.db;
    for user in ["alice", "bob"] {
        db.create_user(user, "pass1234", Role::Uploader, UserStatus::Active, "")
            .unwrap();
    }
    eventually(
        "who owns the series is settled",
        Duration::from_secs(30),
        || !db.series_folder_adoption_pending().unwrap(),
    )
    .await;
    let (series, v) = ("/mokuro-reader/Mine", "/mokuro-reader/Mine/Vol%201.cbz");
    let owner = || db.series_folder_owner("Mine").unwrap();
    let r = server.dav_as("alice", "MKCOL", series, &[], None).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let put = async |user: &str| {
        let r = server.dav_as(user, "PUT", v, &[], Some(cbz(2, 7))).await;
        r.status
    };
    assert_eq!(put("alice").await, 201);
    assert_eq!(owner().as_deref(), Some("alice"));
    server.idle().await;
    others_are_away(&server);
    fake.reader_delete(&format!("{ROOT}/Mine"));
    let root = server.services.core.layout.library().join("Mine");
    eventually("the feed", Duration::from_secs(30), || {
        !bunko_store::fs::exists(&root)
    })
    .await;
    assert_eq!(put("bob").await, 403);
    assert_eq!(put("alice").await, 201);
    assert_eq!(owner().as_deref(), Some("alice"));
    server.stop().await;
}

/// Where a file has an id of its own, the storage says that somebody deleted it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_deleted_in_a_cloud_is_forgotten() {
    for (name, mk) in every_kind().into_iter().take(3) {
        for rel in ["Series/Vol 1.cbz", "Series"] {
            let (server, known) = went_by_itself(mk, rel).await;
            eventually("it is forgotten", Duration::from_secs(30), || {
                known.left(&server) == [false; 3]
            })
            .await;
            let path = "/mokuro-reader/Series/Vol%201.cbz";
            let r = server.dav("DELETE", path, &[], None).await;
            assert_eq!(r.status, 404, "{name}: {rel}: {}", r.text());
            server.stop().await;
        }
    }
}

/// A second file of the same name is still the volume: only the DELETE that takes the last
/// one says that it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_that_is_there_twice_is_gone_when_both_are() {
    for (name, fake) in [
        ("drive_like", FakeBackend::drive_like()),
        ("mega_like", FakeBackend::mega_like()),
    ] {
        let fake = fake_library(fake);
        let series = fake.node_at(&format!("{ROOT}/Series")).unwrap().pid;
        fake.reader_put_in(&series, "Vol 1.cbz", &cbz(2, 9));
        let server = Server::start(&fake, |c| {
            no_lease(c);
            // Bunko does not clear the second one away by itself meanwhile.
            c.quiet = Duration::from_secs(3600);
        })
        .await;
        eventually("Bunko's cover", Duration::from_secs(30), || {
            cloud(&fake, "Series/Vol 1.webp").is_some()
        })
        .await;
        server.idle().await;
        assert_eq!(copies(&fake, "Series", "Vol 1.cbz").await, 2, "{name}");
        let known = Known::note(&server);
        let delete = || server.dav("DELETE", "/mokuro-reader/Series/Vol%201.cbz", &[], None);
        let r = delete().await;
        assert_eq!(r.status, 412, "{name}: {}", r.text());
        assert_eq!(copies(&fake, "Series", "Vol 1.cbz").await, 1, "{name}");
        assert_eq!(known.left(&server), [true; 3], "{name}");
        let r = delete().await;
        assert_eq!(r.status, 204, "{name}: {}", r.text());
        assert_eq!(copies(&fake, "Series", "Vol 1.cbz").await, 0, "{name}");
        assert_eq!(known.left(&server), [false; 3], "{name}");
        server.stop().await;
    }
}

/// A reader renames a volume over the bridge, the archive alone, after Bunko made its
/// cover: the MOVE answers with that cover already at the new name, so a listing right
/// after it shows no cover beside nothing (which the reader's series rename takes for a
/// volume it does not have). The cover node itself moved: it was not made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bridge_move_answers_with_bunkos_cover_moved_along() {
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, no_lease).await;
    eventually(
        "Bunko's cover in the cloud",
        Duration::from_secs(30),
        || cloud(&fake, "Series/Vol 1.webp").is_some(),
    )
    .await;
    // The upload settled on Bunko's side too: a MOVE of a cover still on its way is a
    // new upload at the new name, not a move of the node.
    server.idle().await;
    let cover = fake
        .node_at(&format!("{ROOT}/Series/Vol 1.webp"))
        .unwrap()
        .pid;
    let dest = format!("{}/mokuro-reader/Series/Vol%201%20renamed.cbz", server.url);
    let r = server
        .dav(
            "MOVE",
            "/mokuro-reader/Series/Vol%201.cbz",
            &[("destination", &dest)],
            None,
        )
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    let r = server
        .dav(
            "PROPFIND",
            "/mokuro-reader/Series/",
            &[("depth", "1")],
            None,
        )
        .await;
    assert_eq!(r.status, 207, "{}", r.text());
    let listing = r.text();
    assert!(!listing.contains("Vol%201.webp"), "{listing}");
    assert!(listing.contains("Vol%201%20renamed.webp"), "{listing}");
    server.idle().await;
    eventually(
        "the cover moved in the cloud",
        Duration::from_secs(30),
        || cloud(&fake, "Series/Vol 1.webp").is_none(),
    )
    .await;
    let moved = fake.node_at(&format!("{ROOT}/Series/Vol 1 renamed.webp"));
    assert_eq!(moved.map(|n| n.pid), Some(cover), "the same node, moved");
    server.stop().await;
}

/// The hook that takes Bunko's cover along finds a cover Bunko made at the new name.
/// Here the MOVE replaces another volume Bunko had covered. It is the state the
/// Windows race left too, before the MOVE's notice kept the cover worker off the new
/// name: the worker, woken by the archive's arrival, covered it before the hook ran
/// (`a_bridge_move_answers_with_bunkos_cover_moved_along` failed there: the moved
/// cover was deleted, and the new name's uploaded as a new node). The moved cover's
/// node takes the name, and the other cover goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bridge_move_over_a_covered_volume_moves_bunkos_cover_node() {
    let fake = fake_library(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3, 2));
    let server = Server::start(&fake, no_lease).await;
    eventually(
        "Bunko's covers in the cloud",
        Duration::from_secs(30),
        || {
            cloud(&fake, "Series/Vol 1.webp").is_some()
                && cloud(&fake, "Series/Vol 2.webp").is_some()
        },
    )
    .await;
    server.idle().await;
    let node = |name: &str| fake.node_at(&format!("{ROOT}/Series/{name}"));
    let (cover, replaced) = (node("Vol 1.webp").unwrap(), node("Vol 2.webp").unwrap());
    let picture = cloud(&fake, "Series/Vol 1.webp");
    assert_ne!(picture, cloud(&fake, "Series/Vol 2.webp"));
    let dest = format!("{}/mokuro-reader/Series/Vol%202.cbz", server.url);
    let r = server
        .dav(
            "MOVE",
            "/mokuro-reader/Series/Vol%201.cbz",
            &[("destination", &dest), ("overwrite", "T")],
            None,
        )
        .await;
    assert_eq!(r.status, 204, "{}", r.text());
    server.idle().await;
    eventually(
        "the cover moved in the cloud",
        Duration::from_secs(30),
        || cloud(&fake, "Series/Vol 1.webp").is_none(),
    )
    .await;
    assert_eq!(
        node("Vol 2.webp").map(|n| n.pid),
        Some(cover.pid),
        "the moved cover's node"
    );
    assert_eq!(cloud(&fake, "Series/Vol 2.webp"), picture);
    assert!(
        fake.deleted_log().contains(&replaced.pid) || fake.trashed_log().contains(&replaced.pid),
        "the replaced volume's cover went"
    );
    server.stop().await;
}

/// While this Bunko is still claiming the library (its marker write, §9.2 step 1, held
/// here by the fake provider), a bridge PUT is a clean 503 — not a 500 — whose detail
/// says this Bunko is claiming the library, with a short Retry-After; nothing reaches
/// the cloud and nothing is left staged. A MOVE gets the same; reads work. The admin
/// storage status shows the claim. Once the marker is written, the PUT goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_during_the_claim_is_a_503_that_says_so() {
    use bunko_remote::status::LeaseEvent;
    let fake = fake_library(FakeBackend::drive_like());
    let hold = fake.hold_marker_writes();
    let server = Server::start(&fake, quick_claim).await;
    let store = server.store();
    eventually("the claim", Duration::from_secs(20), || {
        store.lease().map(|l| l.event()) == Some(LeaseEvent::Claiming)
    })
    .await;

    let vol = cbz(2, 5);
    let r = server
        .put("/mokuro-reader/Series/Vol%203.cbz", &vol, &[])
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    let retry: u64 = r.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=30).contains(&retry), "Retry-After {retry}");
    let body = r.json();
    assert_eq!(body["ok"], false);
    assert_eq!(body["retry"], true);
    let detail = body["detail"].as_str().unwrap();
    assert!(
        detail.contains("this Bunko is claiming the library"),
        "{detail}"
    );
    assert!(!detail.contains("another Bunko"), "{detail}");
    assert!(!detail.contains("left"), "no countdown: {detail}");
    assert!(fake.node_at(&format!("{ROOT}/Series/Vol 3.cbz")).is_none());
    server.assert_no_staging_leak().await;
    // The refused write left no op (the HELD ones are this server's own covers and
    // queue file, waiting for the lease as Deferred ops do).
    let outbox = server.store().outbox();
    assert!(
        outbox
            .iter()
            .all(|o| o.deferred && o.dest != "Series/Vol 3.cbz"),
        "{outbox:?}"
    );

    // An overwrite and a MOVE: the same answer; the cloud file is untouched.
    let before = cloud(&fake, "Series/Vol 1.cbz").unwrap();
    let r = server
        .put("/mokuro-reader/Series/Vol%201.cbz", &vol, &[])
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(r.header("retry-after").is_some());
    assert!(cloud(&fake, "Series/Vol 1.cbz").as_deref() == Some(before.as_slice()));
    let dest = format!("{}/mokuro-reader/Series/Renamed.cbz", server.url);
    let r = server
        .dav(
            "MOVE",
            "/mokuro-reader/Series/Vol%201.cbz",
            &[("destination", &dest)],
            None,
        )
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(r.text().contains("claiming the library"), "{}", r.text());
    // Reads keep working.
    let got = server
        .dav("GET", "/mokuro-reader/Series/Vol%201.cbz", &[], None)
        .await;
    assert_eq!(got.status, 200);
    server.assert_no_staging_leak().await;

    // The admin storage status says the same, with no countdown.
    let st = server.admin_storage().await;
    assert_eq!(st["lease"]["state"], "claiming", "{st}");
    assert!(st["lease"].get("claiming_left_s").is_none(), "{st}");

    // The marker lands: this Bunko holds the library and the PUT goes.
    drop(hold);
    eventually("the lease", Duration::from_secs(20), || {
        store.lease().map(|l| l.event()) == Some(LeaseEvent::Acquired)
    })
    .await;
    let r = server
        .put("/mokuro-reader/Series/Vol%203.cbz", &vol, &[])
        .await;
    assert!(r.status < 300, "{} {}", r.status, r.text());
    server.stop().await;
}

/// Another Bunko's fresh marker: this one is a standby, and a PUT is a 503 that says
/// another Bunko manages the library (with Retry-After), leaving nothing behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_put_while_another_bunko_holds_the_lease_is_a_503() {
    use bunko_remote::status::{LeaseEvent, MARKER_KIND, MARKER_NAME, Marker, MarkerState};
    let fake = fake_library(FakeBackend::drive_like());
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let marker = Marker {
        version: 1,
        kind: MARKER_KIND.into(),
        instance_id: "other-install".into(),
        boot_id: "b".into(),
        instance_name: "nas".into(),
        bunko_version: "0.8.0".into(),
        epoch: 5,
        claimed_at: now.clone(),
        heartbeat_at: now,
        ttl_s: 900,
        state: MarkerState::Active,
        compiles: vec![],
        ocr: true,
        queue: None,
        dedup: false,
        curated: false,
        took_over_from: None,
        sidecar_rule: 2,
        per_user_files: vec![],
        series_queue: None,
    };
    fake.reader_put(
        &format!("{ROOT}/{MARKER_NAME}"),
        &serde_json::to_vec(&marker).unwrap(),
    );
    let server = Server::start(&fake, quick_claim).await;
    let store = server.store();
    eventually("standby", Duration::from_secs(20), || {
        matches!(
            store.lease().map(|l| l.event()),
            Some(LeaseEvent::Standby { .. })
        )
    })
    .await;
    let r = server
        .put("/mokuro-reader/Series/Vol%203.cbz", &cbz(2, 3), &[])
        .await;
    assert_eq!(r.status, 503, "{}", r.text());
    assert!(r.header("retry-after").is_some());
    let detail = r.json()["detail"].as_str().unwrap().to_string();
    assert!(
        detail.contains("another Bunko manages this library"),
        "{detail}"
    );
    assert!(fake.node_at(&format!("{ROOT}/Series/Vol 3.cbz")).is_none());
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// Critique C5 on a cloud library: a 1.10.0 reader's rename uploads the regenerated main
/// (new title, no `ocr_engine` block) beside the sealed main of the same volume; the
/// staged body gets the block back and is sealed before it leaves for the cloud.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renamed_main_keeps_its_sealed_block_in_the_cloud() {
    let fake = Arc::new(FakeBackend::webdav_cas());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(2, 1));
    let mut main: Value = serde_json::from_slice(&mokuro("Vol 1", 2, "first")).unwrap();
    main["ocr_engine"] = serde_json::json!({"id": "hayai-nova", "revision": 1});
    let mut sealed = bunko_layout::json::Value::parse(&main.to_string()).unwrap();
    let sealed = bunko_layout::seal::seal(&mut sealed).unwrap();
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), sealed.as_bytes());
    let server = Server::start(&fake, no_lease).await;

    let mut renamed: Value = serde_json::from_slice(&mokuro("Vol 1", 2, "first")).unwrap();
    renamed["volume"] = "Vol 1 (new)".into();
    let body = serde_json::to_vec_pretty(&renamed).unwrap();
    let r = server
        .put("/mokuro-reader/Series/Vol%201%20(new).mokuro", &body, &[])
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    server.idle().await;
    let got = cloud(&fake, "Series/Vol 1 (new).mokuro").expect("uploaded");
    assert!(bunko_layout::seal::is_sealed(&got));
    let got: Value = serde_json::from_slice(&got).unwrap();
    assert_eq!(got["ocr_engine"]["id"], "hayai-nova");
    assert_eq!(got["volume"], "Vol 1 (new)", "the reader's names are kept");
    server.assert_no_staging_leak().await;
    server.stop().await;
}

/// Regression (§5.3 poll cadence): a bridge request turns the cloud library's change
/// feed to its active interval (Drive: 30 s, from the idle 5 min) and polls at once;
/// the admin storage status shows the cadence and why. Nothing noted bridge requests
/// before, so the feed stayed idle while a reader used the library through Bunko.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bridge_request_turns_the_cloud_feed_to_its_active_interval() {
    use bunko_remote::fake::FakeOp;
    let fake = fake_library(FakeBackend::drive_like());
    let server = Server::start(&fake, no_lease).await;
    let store = server.store();
    eventually("the feed is idle", Duration::from_secs(30), || {
        !store.poll_cadence().active
    })
    .await;
    let st = server.admin_storage().await;
    assert_eq!(
        st["poll"],
        serde_json::json!({"push": false, "every_s": 300, "active": false, "because": []}),
        "{st}"
    );
    // Settle into the idle wait, then a reader asks through the bridge.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let polls = fake.calls(FakeOp::Changes);
    let r = server
        .dav("PROPFIND", "/mokuro-reader/", &[("depth", "1")], None)
        .await;
    assert_eq!(r.status, 207, "{}", r.text());
    let c = store.poll_cadence();
    assert!(c.active, "{c:?}");
    assert_eq!(c.because, vec![bunko_store::Activity::Bridge]);
    assert_eq!(c.every, Duration::from_secs(30));
    eventually("a poll at once", Duration::from_secs(5), || {
        fake.calls(FakeOp::Changes) > polls
    })
    .await;
    let st = server.admin_storage().await;
    assert_eq!(st["poll"]["every_s"], 30, "{st}");
    assert_eq!(st["poll"]["because"], serde_json::json!(["bridge"]), "{st}");
    server.stop().await;
}
