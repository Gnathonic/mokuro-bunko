//! A whole server on each cloud provider, played by cloudsim (`bunko-cloudsim`) through
//! the test-only `MOKURO_TEST_CLOUD_*` settings: the stores are built exactly as a
//! connected server builds them (credentials file, refreshing tokens, the MEGA session
//! from a password login), only their addresses point at the simulator. Per provider:
//! the catalog lists a seeded two-volume series, the bridge serves an archive (whole
//! and ranged), and a sidecar PUT through WebDAV lands in the simulator's account.
//!
//! And a server that starts while its storage is away: on MEGA, and on a WebDAV server
//! played by bunko-dav.
//!
//! The variables are process-wide, so the tests take turns.

// Fixtures are checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use bunko_cloudsim::{CloudSim, Provider};
use bunko_core::config::LibraryBackend;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_remote::auth::{CredentialStore, StoredCredential};
use bunko_server::app::{ServeOptions, Services, assemble, start_library_services};
use bunko_server::storage::{StoreHandle, pairing_of, store_id, test_cloud};
use bunko_store::Health;
use http::{Request, StatusCode};
use tower::ServiceExt;

const ROOT: &str = "mokuro-reader";
const ACCOUNT: &str = "bunko";

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A `.cbz` of `pages` small PNG pages.
fn cbz(pages: usize, seed: u8) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        let img = image::RgbImage::from_fn(24, 32, |x, y| {
            image::Rgb([(x * 9) as u8 ^ seed, (y * 7) as u8, (i * 40) as u8])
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

struct Series {
    vol1: Vec<u8>,
}

fn seed(sim: &CloudSim, p: Provider) -> Series {
    let vol1 = cbz(2, 1);
    sim.seed(
        p,
        ACCOUNT,
        &[
            (format!("{ROOT}/Series/Vol 1.cbz"), vol1.clone()),
            (format!("{ROOT}/Series/Vol 1.mokuro"), mokuro("Vol 1", 2)),
            (format!("{ROOT}/Series/Vol 2.cbz"), cbz(3, 2)),
        ],
    );
    Series { vol1 }
}

/// No lease (writes may leave at once) and quick retries.
fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.queue_floor = Some(Duration::from_millis(200));
    c.retry_base = Duration::from_millis(50);
}

fn config(base: PathBuf, backend: LibraryBackend) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.storage.library.backend = backend;
    c.server.serve_readers = true;
    c.catalog.enabled = true;
    c.catalog.enrich_community = false;
    c.ocr.autobench = false;
    c.ocr.local_processing = false;
    c
}

/// The process environment for one test, put back on drop.
struct Vars(Vec<&'static str>);

impl Vars {
    fn set(sim: &CloudSim) -> Vars {
        let vals = [
            sim.drive_api_base(),
            sim.graph_api_base(),
            sim.mega_origin(),
            sim.token_url(Provider::Google),
            sim.token_url(Provider::Microsoft),
        ];
        for (k, v) in test_cloud::VARS.into_iter().zip(vals) {
            // SAFETY: the tests in this binary take turns (TURN) and nothing else in
            // it reads or writes the environment meanwhile.
            unsafe { std::env::set_var(k, v) };
        }
        Vars(test_cloud::VARS.to_vec())
    }
}

impl Drop for Vars {
    fn drop(&mut self) {
        for k in &self.0 {
            // SAFETY: as in `set`.
            unsafe { std::env::remove_var(k) };
        }
    }
}

/// Store the credential a connected server would have, under the id it looks for.
fn sign_in(base: &Path, config: &Config, cred: StoredCredential) {
    let lib = &config.storage.library;
    let account = cred.account_id.clone().unwrap();
    let id = store_id(
        lib.backend.as_str(),
        &pairing_of(lib),
        &account,
        &lib.folder,
    );
    let creds = CredentialStore::open(&base.join("cloud")).unwrap();
    creds.put(&id, cred).unwrap();
}

async fn oauth_credential(sim: &CloudSim, p: Provider) -> StoredCredential {
    let t = sim.token(p, ACCOUNT);
    StoredCredential {
        provider: if p == Provider::Google {
            "gdrive"
        } else {
            "onedrive"
        }
        .into(),
        refresh_token: Some(t.refresh_token),
        // Expired already: the server's first call refreshes it at the simulator.
        access_token: Some(t.access_token),
        expires_at: Some(time::OffsetDateTime::now_utc() - Duration::from_secs(60)),
        account_id: Some("sim-account".into()),
        account_label: Some("bunko@cloudsim.test".into()),
        client_id: Some("cloudsim-client".into()),
        ..Default::default()
    }
}

async fn mega_credential(sim: &CloudSim) -> StoredCredential {
    sim.mega_account(ACCOUNT, "bunko@cloudsim.test", "cloudsim");
    let mut mc = bunko_remote::mega::MegaConfig::new(PathBuf::new());
    mc.client.api_origin = sim.mega_origin();
    let blob = bunko_remote::mega::MegaSession::login_with(
        mc.client,
        "bunko@cloudsim.test",
        "cloudsim",
        None,
    )
    .await
    .unwrap();
    StoredCredential {
        provider: "mega".into(),
        account_id: Some("sim-account".into()),
        account_label: Some("bunko@cloudsim.test".into()),
        mega_session: Some(blob.expose().to_string()),
        ..Default::default()
    }
}

fn basic(user: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:pass1234"))
    )
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    user: Option<&str>,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, Vec<u8>) {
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
    let r = app
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = r.status();
    let body = axum::body::to_bytes(r.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn run(p: Provider) {
    let _turn = TURN.lock().await;
    let sim = bunko_cloudsim::start().await;
    let series = seed(&sim, p);
    let backend = match p {
        Provider::Google => LibraryBackend::GDrive,
        Provider::Microsoft => LibraryBackend::OneDrive,
        Provider::Mega => LibraryBackend::Mega,
    };
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let config = config(base.clone(), backend);
    let cred = match p {
        Provider::Mega => mega_credential(&sim).await,
        _ => oauth_credential(&sim, p).await,
    };
    sign_in(&base, &config, cred);
    let _vars = Vars::set(&sim);
    test_cloud::register_tune(&base, quick);

    let opts = ServeOptions::default();
    let services = Services::new(config, None, &opts).unwrap();
    for (name, role) in [("reader", Role::Registered), ("boss", Role::Admin)] {
        services
            .db
            .create_user(name, "pass1234", role, UserStatus::Active, "")
            .unwrap();
    }
    let storage = services.storage.clone().expect("a cloud library");
    assert!(storage.connected(), "{p:?}: {:?}", storage.problem());
    let st = storage.clone();
    let steady = bunko_core::mem::spawn_blocking(move || st.wait_steady(Duration::from_secs(30)))
        .await
        .unwrap();
    assert!(steady, "{p:?}: the first sync finishes");
    let stop = tokio_util::sync::CancellationToken::new();
    let running = start_library_services(&services, stop.clone());
    let app = assemble(&services, &opts);

    // The catalog lists the series.
    let (s, body) = send(&app, "GET", "/catalog/api/library", None, &[], vec![]).await;
    assert_eq!(s, StatusCode::OK, "{p:?}");
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let list = v["series"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{p:?}: {v}");
    assert_eq!(list[0]["name"], "Series");
    assert_eq!(list[0]["volume_count"], 2, "{p:?}: {v}");

    // The bridge serves an archive, whole and ranged.
    let url = format!("/{ROOT}/Series/Vol%201.cbz");
    let (s, body) = send(&app, "GET", &url, Some("reader"), &[], vec![]).await;
    assert_eq!(s, StatusCode::OK, "{p:?}");
    assert!(body == series.vol1, "{p:?}: the archive's bytes");
    let (s, body) = send(
        &app,
        "GET",
        &url,
        Some("reader"),
        &[("range", "bytes=10-19")],
        vec![],
    )
    .await;
    assert_eq!(s, StatusCode::PARTIAL_CONTENT, "{p:?}");
    assert!(body == series.vol1[10..20], "{p:?}");

    // A sidecar PUT lands in the simulator's account.
    let sidecar = mokuro("Vol 2", 3);
    let (s, body) = send(
        &app,
        "PUT",
        &format!("/{ROOT}/Series/Vol%202.mokuro"),
        Some("boss"),
        &[("content-type", "application/json")],
        sidecar.clone(),
    )
    .await;
    assert!(
        s == StatusCode::CREATED || s == StatusCode::NO_CONTENT,
        "{p:?}: {s} {}",
        String::from_utf8_lossy(&body)
    );
    let want = format!("{ROOT}/Series/Vol 2.mokuro");
    let digest = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&sidecar))
    };
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let files = sim.files(p, ACCOUNT);
        if let Some(f) = files.iter().find(|f| f.path == want) {
            assert_eq!(f.sha256, digest, "{p:?}");
            break;
        }
        assert!(
            Instant::now() < until,
            "{p:?}: the sidecar never reached the simulator: {files:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Everything went to the simulator, the OAuth stores through its token endpoint.
    let log = sim.log();
    assert!(log.iter().all(|e| e.provider == p), "{p:?}");
    assert!(
        log.iter()
            .any(|e| e.class == "list" && e.account == ACCOUNT),
        "{p:?}"
    );
    if p != Provider::Mega {
        assert!(
            sim.refreshes() >= 1,
            "{p:?}: the expired token was refreshed"
        );
    }

    stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), running).await;
    drop(app);
    drop(services);
    test_cloud::clear_tune(&base);
    sim.assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_on_google_drive() {
    run(Provider::Google).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_on_onedrive() {
    run(Provider::Microsoft).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_on_mega() {
    run(Provider::Mega).await;
}

/// A WebDAV server of somebody's (bunko-dav, without the header that names a Bunko).
struct Nas {
    _dir: tempfile::TempDir,
    lib: PathBuf,
    url: String,
    state: Arc<NasState>,
}

struct NasState {
    dav: bunko_dav::Dav,
    /// 503 to everything.
    away: AtomicBool,
    /// The requests with another password than `secret`: 401.
    refused: AtomicUsize,
}

async fn nas(State(st): State<Arc<NasState>>, req: Request<Body>) -> http::Response<Body> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let status = |s: u16| {
        http::Response::builder()
            .status(s)
            .body(Body::empty())
            .unwrap()
    };
    if st.away.load(Ordering::SeqCst) {
        return status(503);
    }
    let auth = req.headers().get("authorization").map(|v| v.as_bytes());
    if auth != Some(format!("Basic {}", engine.encode("me:secret")).as_bytes()) {
        st.refused.fetch_add(1, Ordering::SeqCst);
        return status(401);
    }
    let ctx = bunko_dav::DavContext::user("me", Role::Admin, Arc::new(bunko_dav::NoHooks));
    let mut resp = st.dav.handle(req, ctx).await;
    resp.headers_mut().remove("x-mokuro-put");
    resp
}

impl Nas {
    async fn start() -> Nas {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        let lib = base.join("library");
        std::fs::create_dir_all(lib.join("Series")).unwrap();
        let layout = bunko_core::StorageLayout::new(&base);
        let state = Arc::new(NasState {
            dav: bunko_dav::Dav::new(&layout, bunko_dav::DavConfig::default()).unwrap(),
            away: AtomicBool::new(false),
            refused: AtomicUsize::new(0),
        });
        let app = Router::new().fallback(nas).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Nas {
            _dir: dir,
            lib,
            url,
            state,
        }
    }

    fn put(&self, rel: &str, data: &[u8]) {
        std::fs::write(self.lib.join(rel), data).unwrap();
        self.state.dav.propfind_cache().invalidate();
    }

    /// The configuration of a server whose library is here, signed in with `password`.
    fn config(&self, base: &Path, password: &str) -> Config {
        let mut c = config(base.to_path_buf(), LibraryBackend::WebDav);
        c.storage.library.webdav.url = Some(self.url.clone());
        c.storage.library.webdav.username = Some("me".into());
        let cred = StoredCredential {
            provider: "webdav".into(),
            account_id: Some(format!("me@{}", self.url)),
            webdav_password: Some(password.into()),
            ..Default::default()
        };
        sign_in(base, &c, cred);
        c
    }
}

/// `ready` holds within a minute.
async fn eventually(what: &str, ready: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < until, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A server that starts while its WebDAV storage is away (after a power cut, say) serves
/// the library as it was last seen and says that the storage is away. Once the storage
/// answers, the library is current again without a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_starts_before_its_webdav_storage_waits_for_it() {
    let _turn = TURN.lock().await;
    let nas = Nas::start().await;
    nas.put("Series/Vol 1.cbz", &cbz(2, 1));
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    test_cloud::register_tune(&base, quick);
    let opts = ServeOptions::default();
    let start = || Services::new(nas.config(&base, "secret"), None, &opts).unwrap();

    let services = start();
    let storage = services.storage.clone().unwrap();
    let online = |s: &StoreHandle| s.health() == Health::Online;
    eventually("the first sync", || online(&storage)).await;
    services
        .db
        .create_user("boss", "pass1234", Role::Admin, UserStatus::Active, "")
        .unwrap();
    drop((storage, services));

    nas.state.away.store(true, Ordering::SeqCst);
    let services = start();
    let storage = services.storage.clone().unwrap();
    assert!(storage.connected(), "{:?}", storage.problem());
    let app = assemble(&services, &opts);
    let list = async || {
        let url = format!("/{ROOT}/Series/");
        let depth = [("depth", "1")];
        let (s, body) = send(&app, "PROPFIND", &url, Some("boss"), &depth, vec![]).await;
        assert_eq!(s, StatusCode::MULTI_STATUS);
        String::from_utf8(body).unwrap()
    };
    assert!(list().await.contains("Vol%201.cbz"));
    // 503, not 404: the volume is there, its storage is not.
    let vol1 = format!("/{ROOT}/Series/Vol%201.cbz");
    let (s, _) = send(&app, "GET", &vol1, Some("boss"), &[], vec![]).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    eventually("the outage is seen", || storage.health() == Health::Offline).await;
    let st = bunko_core::mem::block_in_place(|| storage.status_json());
    let problems = st["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0]["kind"], "storage-offline");
    assert!(
        problems[0]["hint"].as_str().unwrap().contains("503"),
        "{problems:?}"
    );

    nas.put("Series/Vol 2.cbz", &cbz(2, 2));
    nas.state.away.store(false, Ordering::SeqCst);
    let vol2 = services.core.layout.library().join("Series/Vol 2.cbz");
    eventually("the library is current", || bunko_store::fs::exists(&vol2)).await;
    assert_eq!(storage.health(), Health::Online);
    let now = list().await;
    assert!(
        now.contains("Vol%201.cbz") && now.contains("Vol%202.cbz"),
        "{now}"
    );
    let (s, body) = send(&app, "GET", &vol1, Some("boss"), &[], vec![]).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body == cbz(2, 1));
    let st = bunko_core::mem::block_in_place(|| storage.status_json());
    assert_eq!(st["problems"], serde_json::json!([]));
    drop((app, storage, services));
    test_cloud::clear_tune(&base);
}

/// A password the storage refuses at start: the library is not connected, the admin reads
/// why, and the password is not tried again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_webdav_password_is_said_and_not_tried_again() {
    let _turn = TURN.lock().await;
    let nas = Nas::start().await;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let opts = ServeOptions::default();
    let services = Services::new(nas.config(&base, "wrong"), None, &opts).unwrap();
    let storage = services.storage.clone().unwrap();
    assert!(!storage.connected());
    assert_eq!(storage.health(), Health::NeedsReauth);
    let st = storage.status_json();
    assert_eq!(st["problems"][0]["kind"], "storage-auth", "{st}");
    let hint = st["problems"][0]["hint"].as_str().unwrap();
    assert!(hint.contains("refused the sign-in"), "{hint}");
    let library = services.core.layout.library();
    assert!(bunko_store::fs::File::create(library.join("x")).is_err());
    assert_eq!(nas.state.refused.load(Ordering::SeqCst), 1);
}

/// The same for MEGA, whose session is resumed at start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_starts_while_mega_is_away_waits_for_it() {
    let _turn = TURN.lock().await;
    let sim = bunko_cloudsim::start().await;
    seed(&sim, Provider::Mega);
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let config = config(base.clone(), LibraryBackend::Mega);
    sign_in(&base, &config, mega_credential(&sim).await);
    let _vars = Vars::set(&sim);
    test_cloud::register_tune(&base, quick);
    // -18, temporarily not available: at start, and once more.
    for _ in 0..2 {
        sim.mega(ACCOUNT).fail_command("us", -18);
    }
    let services = Services::new(config, None, &ServeOptions::default()).unwrap();
    let storage = services.storage.clone().unwrap();
    assert!(storage.connected(), "{:?}", storage.problem());
    eventually("MEGA is back", || storage.health() == Health::Online).await;
    let library = services.core.layout.library();
    assert!(bunko_store::fs::exists(library.join("Series/Vol 1.cbz")));
    drop((storage, services));
    test_cloud::clear_tune(&base);
}

/// The connect probe (`storage::connect::LiveOps`, what the admin's Connect runs)
/// reaches cloudsim through the same settings: the folder check on each provider, and
/// MEGA's password login.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_connect_probe_checks_each_provider_on_cloudsim() {
    use bunko_server::storage::connect::{Auth, LiveOps, ProviderOps};
    let _turn = TURN.lock().await;
    let sim = bunko_cloudsim::start().await;
    for p in [Provider::Google, Provider::Microsoft, Provider::Mega] {
        seed(&sim, p);
    }
    sim.mega_account(ACCOUNT, "bunko@cloudsim.test", "cloudsim");
    let _vars = Vars::set(&sim);
    let scratch = tempfile::tempdir().unwrap();
    let ours = std::collections::HashSet::new();
    let ops = LiveOps;

    for (p, backend) in [
        (Provider::Google, LibraryBackend::GDrive),
        (Provider::Microsoft, LibraryBackend::OneDrive),
    ] {
        let auth = Auth::OAuth {
            access_token: sim.token(p, ACCOUNT).access_token,
        };
        let (_, report) = ops
            .inspect(backend, &auth, ROOT, false, scratch.path(), (&ours).into())
            .await
            .unwrap_or_else(|e| panic!("{p:?}: {e}"));
        assert!(report.found, "{p:?}: {report:?}");
        assert_eq!(report.volumes, 2, "{p:?}: {report:?}");
    }

    let blob = ops
        .mega_login("bunko@cloudsim.test", "cloudsim", None)
        .await
        .unwrap();
    let (account, report) = ops
        .inspect(
            LibraryBackend::Mega,
            &Auth::Mega(blob),
            ROOT,
            false,
            scratch.path(),
            (&ours).into(),
        )
        .await
        .unwrap();
    assert_eq!(account.label, "bunko@cloudsim.test");
    assert!(report.found && report.volumes == 2, "{report:?}");

    let log = sim.log();
    for p in [Provider::Google, Provider::Microsoft, Provider::Mega] {
        assert!(
            log.iter().any(|e| e.provider == p && e.account == ACCOUNT),
            "{p:?} never reached cloudsim"
        );
    }
    assert!(
        log.iter()
            .any(|e| e.provider == Provider::Mega && e.class == "auth")
    );
    sim.assert_clean();
}
