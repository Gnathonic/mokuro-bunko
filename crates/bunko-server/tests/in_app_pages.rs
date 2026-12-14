//! A library server the desktop app made (`admin.in_app`): its setup wizard and admin
//! panel are the desktop app's, served through the app's private control channel
//! (`bunko_server::app::app_pages`, which the binary mounts behind the control token
//! and marks `InApp`), and its network port is not opened at all until readers connect
//! with an admin account that has a password. Hosting servers keep the web pages.

// Fixtures are set up with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use axum::Router;
use axum::body::Body;
use bunko_core::{Config, Role};
use bunko_db::UserStatus;
use bunko_server::accounts::local::InApp;
use bunko_server::app::{Assembled, ServeOptions, Services, assemble_all, serve_router};
use http::{Request, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

#[derive(Default)]
struct Machine;

impl bunko_server::machine::Machine for Machine {
    fn add_processor(&self, form: &Value) -> Result<Value, String> {
        assert_eq!(form, &json!({"username":"helper"}));
        Ok(json!({"stopping":false}))
    }
    fn open_library(&self) -> Result<(), String> {
        Ok(())
    }
    fn overview(&self) -> Value {
        json!({})
    }
    fn setup_options(&self) -> Value {
        json!({"default_on": true, "choices": [{"id": "auto"}]})
    }
    fn backend_locked(&self) -> Option<String> {
        None
    }
    fn ocr_changed(&self, _: &Config, _: bool, _: bool) -> Value {
        json!({})
    }
    fn install(&self, _: bool) -> Result<Value, String> {
        Ok(json!({}))
    }
    fn remove(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    fn start_job(&self, _: &str, _: Option<&str>) -> Result<Value, String> {
        Err("no".into())
    }
    fn job(&self, _: u64, _: u64) -> Option<Value> {
        None
    }
    fn logs(&self, _: usize) -> Value {
        json!({})
    }
}

struct Server {
    _dir: tempfile::TempDir,
    services: Services,
    routers: Assembled,
}

fn config(base: std::path::PathBuf, edit: impl FnOnce(&mut Config)) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.server.port = 0;
    c.update.check = false;
    // Nothing in a test run may look for a release or install one.
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    c.analytics.enabled = false;
    edit(&mut c);
    c
}

fn server(edit: impl FnOnce(&mut Config)) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path().join("storage"), edit);
    std::fs::create_dir_all(c.storage.layout().library()).unwrap();
    let opts = ServeOptions {
        machine: Some(Arc::new(Machine)),
        ..ServeOptions::default()
    };
    let services = Services::new(c, Some(dir.path().join("config.yaml")), &opts).unwrap();
    let routers = assemble_all(&services, &opts);
    Server {
        _dir: dir,
        services,
        routers,
    }
}

/// A server the desktop app made, before its setup (readers are on by default and
/// there is no admin account yet).
fn made_by_the_app() -> Server {
    server(|c| c.admin.in_app = true)
}

struct Resp {
    status: StatusCode,
    headers: http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// What the request carries: the desktop app's mark (the control channel's), a bearer
/// token, a Basic login.
#[derive(Clone, Copy, Default)]
struct Who<'a> {
    in_app: bool,
    bearer: Option<&'a str>,
    basic: Option<(&'a str, &'a str)>,
}

const APP: Who<'static> = Who {
    in_app: true,
    bearer: None,
    basic: None,
};
const NOBODY: Who<'static> = Who {
    in_app: false,
    bearer: None,
    basic: None,
};

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    who: Who<'_>,
    body: Option<Value>,
) -> Resp {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:45001");
    if let Some(t) = who.bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    if let Some((u, p)) = who.basic {
        use base64::Engine;
        b = b.header(
            "authorization",
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
            ),
        );
    }
    let body = match body {
        Some(v) => {
            b = b
                .header("content-type", "application/json")
                .header("origin", "http://127.0.0.1:45001");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let mut req = b.body(body).unwrap();
    if who.in_app {
        req.extensions_mut().insert(InApp);
    }
    let resp = router.clone().oneshot(req).await.unwrap();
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

/// The simple setup's answers: OCR for a Mokuro Reader library on this disk.
fn simple() -> Value {
    json!({"purpose": "simple",
           "admin": {"username": "", "password": ""},
           "registration": {"mode": "disabled"},
           "library": {"serve_readers": false, "link_progress": false},
           "ocr": {"on": true}})
}

/// Every path the network port has: in this mode, all 404.
async fn network_port_serves_nothing(s: &Server, who: Who<'_>) {
    for path in [
        "/",
        "/setup",
        "/setup/api/status",
        "/_admin",
        "/_admin/",
        "/_admin/api/status",
        "/login",
        "/login/api/me",
        "/api/health",
        "/queue",
        "/queue/api/status",
        "/mokuro-reader/",
    ] {
        let r = send(&s.routers.main, "GET", path, who, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {}", r.text());
    }
    let r = send(
        &s.routers.main,
        "POST",
        "/setup/api/complete",
        who,
        Some(simple()),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// Before its setup: no network port, the wizard is the app's, and only requests the
/// control channel marked get anything from it.
#[tokio::test]
async fn before_setup_the_wizard_is_the_apps_alone() {
    let s = made_by_the_app();
    assert!(s.services.core.app_interface());
    network_port_serves_nothing(&s, NOBODY).await;
    network_port_serves_nothing(&s, APP).await;

    let app = &s.routers.app;
    // Unmarked (not through the control channel): the setup gate and the admin API
    // refuse, as to a stranger.
    let r = send(app, "GET", "/setup/api/status", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let r = send(app, "GET", "/_admin/api/status", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let r = send(app, "POST", "/setup/api/complete", NOBODY, Some(simple())).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    assert!(s.services.db.list_users(None).unwrap().is_empty());

    // Marked: the wizard, which offers the simple setup with no password.
    let r = send(app, "GET", "/", APP, None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.headers["location"], "setup");
    let r = send(app, "GET", "/setup/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["needs_setup"], true);
    let r = send(app, "GET", "/setup/api/options", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let o = r.json();
    assert_eq!(o["in_app"], true);
    assert_eq!(o["simple"]["offered"], true);
    assert_eq!(o["simple"]["passwordless"], true);
    // The admin panel's page (the tray's "Open admin panel" and "Open library") leads
    // to the wizard too: there is nothing to administer yet. Its files and API stay.
    for (path, to) in [
        ("/_admin", "setup"),
        ("/_admin/", "../setup"),
        ("/_admin/index.html", "../setup"),
    ] {
        let r = send(app, "GET", path, APP, None).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(r.headers["location"], to, "{path}");
        assert_eq!(r.headers["cache-control"], "no-store", "{path}");
    }
    let r = send(app, "GET", "/_admin/admin.js", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(app, "GET", "/_admin/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    // The page carries the app's mark and its base.
    let r = send(app, "GET", "/setup", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    let html = r.text();
    assert!(html.contains("<meta name=\"mokuro-in-app\" content=\"1\">"));
    assert!(html.contains("<base href=\"./\">"));
    assert_eq!(r.headers["x-frame-options"], "DENY");
}

/// The simple setup in the app: no admin account, nothing moves, no network port; the
/// admin panel is the app's from then on, and the app's owner is its admin.
#[tokio::test]
async fn the_simple_setup_in_the_app_makes_no_admin_account() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    let r = send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let d = r.json();
    assert_eq!(d["in_app"], true);
    assert_eq!(d["admin"], Value::Null);
    assert_eq!(d["passwordless"], false);
    assert_eq!(d["listen"], Value::Null);
    assert_eq!(d["web_admin"], Value::Null);
    assert_eq!(d["restarting"], false);
    assert!(s.services.db.list_users(None).unwrap().is_empty());
    let c = s.services.core.config.read().clone();
    assert!(c.admin.in_app && !c.server.serve_readers);
    assert_eq!(c.registration.mode, "disabled");
    assert_eq!(c.server.host, "0.0.0.0", "the listen address stays");
    let saved = bunko_core::config::load_config(s.services.core.config_path.as_deref()).unwrap();
    assert!(saved.admin.in_app && !saved.server.serve_readers);
    assert!(s.services.core.app_interface());
    network_port_serves_nothing(&s, NOBODY).await;

    // Set up: the wizard is done, `/` is the admin panel.
    let r = send(app, "GET", "/setup/api/status", APP, None).await;
    assert_eq!(r.json()["needs_setup"], false);
    let r = send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    let r = send(app, "GET", "/", APP, None).await;
    assert_eq!(r.headers["location"], "_admin");
    let r = send(app, "GET", "/_admin", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.text().contains("mokuro-in-app"));
    let r = send(app, "GET", "/_admin/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(
        r.json()["panel"],
        json!({"serve_readers": false, "local_only": false, "has_password": false, "in_app": true})
    );
    let r = send(app, "GET", "/_admin/api/machine", APP, None).await;
    assert_eq!(r.json()["can_pair_processor"], true);
    let r = send(
        app,
        "POST",
        "/_admin/api/machine/processor/setup",
        APP,
        Some(json!({"username":"helper","storage":"ignored"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["stopping"], false);
    let folder = "/_admin/api/machine/open-library";
    let r = send(app, "POST", folder, APP, Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = send(app, "POST", folder, NOBODY, Some(json!({}))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(app, "GET", "/_admin/api/machine/utilization", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Unmarked, still nothing.
    let r = send(app, "GET", "/_admin/api/status", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    // A later start of the same config: no setup owed, no network port.
    let again = Services::new(c, None, &ServeOptions::default()).unwrap();
    assert!(again.core.app_interface());
    assert!(!again.setup.needs_setup(&again.db).unwrap());
}

/// What opens Bunko to others is refused to the app's owner, who has no account (and
/// no password): "Let readers connect" first.
#[tokio::test]
async fn opening_bunko_from_the_app_needs_readers_with_an_admin_first() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    for (method, path, body) in [
        (
            "PUT",
            "/_admin/api/settings/registration",
            Some(json!({"mode": "self"})),
        ),
        (
            "PUT",
            "/_admin/api/settings/dyndns",
            Some(json!({"enabled": true})),
        ),
        ("POST", "/_admin/api/dyndns/start", Some(json!({}))),
        ("POST", "/_admin/api/tunnel/start", Some(json!({}))),
    ] {
        let r = send(app, method, path, APP, body).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{path}: {}", r.text());
        assert_eq!(r.json()["password_required"], true, "{path}");
    }
    assert_eq!(s.services.core.config.read().registration.mode, "disabled");
    assert!(!s.services.core.config.read().dyndns.enabled);
    // What opens nothing goes through.
    let r = send(
        app,
        "PUT",
        "/_admin/api/settings/registration",
        APP,
        Some(json!({"mode": "disabled"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
}

#[tokio::test]
async fn conversion_moves_files_to_the_admin_created_by_the_desktop_app() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    let layout = &s.services.core.layout;
    let path = layout.library().join("goals.json");
    std::fs::write(&path, b"reading goals").unwrap();
    let readers = "/_admin/api/storage/readers";
    let body =
        json!({"serve_readers":true, "admin_password":"a long password", "admin_username":"nora"});
    let result = send(app, "PUT", readers, APP, Some(body)).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.text());
    assert_eq!(result.json()["admin_created"], "nora");
    assert!(!path.exists());
    assert_eq!(
        std::fs::read(layout.users().join("nora/goals.json")).unwrap(),
        b"reading goals"
    );
    assert!(!layout.users().join("(desktop app)").exists());
    assert!(s.services.core.config.read().server.serve_readers);
}

/// "Let readers connect" from the app, where no admin account exists: it asks for a
/// password, makes the account `admin` with it, opens the network port (handed to the
/// waiting server) and moves the admin page to it.
#[tokio::test]
async fn letting_readers_connect_from_the_app_makes_the_admin_and_opens_the_port() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    // The serving server waits for its port (as `serve_router` does).
    let waiting = s.services.core.network.wait();
    s.services.core.config.write().server.host = "127.0.0.1".into();

    let readers = |body: Value| send(app, "PUT", "/_admin/api/storage/readers", APP, Some(body));
    let r = readers(json!({"serve_readers": true})).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["password_required"], true);
    let r = readers(json!({"serve_readers": true, "admin_password": "short"})).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    assert!(s.services.db.list_users(None).unwrap().is_empty());
    assert!(!s.services.core.config.read().server.serve_readers);
    assert!(s.services.core.app_interface());

    let r = readers(json!({"serve_readers": true, "admin_password": "a long password"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let d = r.json();
    assert_eq!(d["serve_readers"], true);
    assert_eq!(d["admin_created"], "admin");
    assert_eq!(d["web_admin"], "http://127.0.0.1:0/_admin");
    let admin = s
        .services
        .db
        .authenticate_user("admin", "a long password")
        .unwrap()
        .unwrap();
    assert_eq!(admin.role, Role::Admin);
    assert!(s.services.core.config.read().server.serve_readers);
    assert!(!s.services.core.app_interface());
    // The port was bound and handed to the waiting server.
    let listener = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(listener.local_addr().unwrap().ip().is_loopback());

    // The app's pages say where the admin page is now; the network port serves it,
    // to the admin who signs in.
    let r = send(app, "GET", "/_admin/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::GONE, "{}", r.text());
    assert_eq!(r.json()["web_admin"], "http://127.0.0.1:0/_admin");
    let r = send(app, "GET", "/_admin", APP, None).await;
    assert_eq!(r.status, StatusCode::GONE);
    assert!(r.text().contains("http://127.0.0.1:0/_admin"));
    let main = &s.routers.main;
    let r = send(main, "GET", "/_admin/api/status", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let who = Who {
        basic: Some(("admin", "a long password")),
        ..NOBODY
    };
    let r = send(main, "GET", "/_admin/api/status", who, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["panel"]["in_app"], false);
    assert_eq!(r.json()["panel"]["has_password"], true);
}

/// The real serve path: a server the app made listens on no network port until readers
/// connect; then it serves on the port it was handed.
#[tokio::test(flavor = "multi_thread")]
async fn the_network_port_opens_only_when_readers_connect() {
    let s = server(|c| {
        c.admin.in_app = true;
        c.server.serve_readers = false;
        c.server.host = "127.0.0.1".into();
    });
    let core = s.services.core.clone();
    let stop = s.services.stop.clone();
    let main = s.routers.main.clone();
    let serve = async {
        serve_router(&s.services, main).await.unwrap();
    };
    let check = async {
        let until = Instant::now() + Duration::from_secs(30);
        while !core.network.waiting() {
            assert!(Instant::now() < until, "the server did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(core.listener.read().is_none(), "no network port yet");
        // Readers connect (as `PUT /_admin/api/storage/readers` does it).
        let l = core.bind_network().await.unwrap();
        assert!(l.is_some(), "a server waits for its port");
        core.open_network(l);
        let until = Instant::now() + Duration::from_secs(10);
        while core.listener.read().is_none() {
            assert!(Instant::now() < until, "the port did not open");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.cancel();
    };
    tokio::join!(serve, check);
}

/// A hosting server (not made by the app) is as before: no app pages, the web ones.
#[tokio::test]
async fn a_server_the_app_did_not_make_keeps_its_web_pages() {
    let s = server(|_| {});
    assert!(!s.services.core.app_interface());
    let r = send(&s.routers.main, "GET", "/setup/api/status", NOBODY, None).await;
    assert_ne!(r.status, StatusCode::NOT_FOUND);
    let r = send(&s.routers.main, "GET", "/api/health", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Before its setup the admin panel's page leads to the wizard, as in the app.
    let r = send(&s.routers.main, "GET", "/_admin", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.headers["location"], "setup");
    // Its app pages, even marked, say the admin page is on the web.
    let r = send(&s.routers.app, "GET", "/_admin/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::GONE, "{}", r.text());
    let r = send(&s.routers.app, "GET", "/setup/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::GONE);
    // And the app's mark gives nothing on the network port's router either: the admin
    // API there wants an admin account (this one has none).
    s.services
        .db
        .create_user(
            "boss",
            "boss-password-1",
            Role::Admin,
            UserStatus::Active,
            "",
        )
        .unwrap();
    let r = send(&s.routers.main, "GET", "/_admin/api/status", NOBODY, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// An app-made server whose readers are on and whose admin exists is a hosting server:
/// the network port is open from the start, with its web pages.
#[tokio::test]
async fn an_app_made_server_with_readers_and_an_admin_hosts_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let c = config(dir.path().join("storage"), |c| c.admin.in_app = true);
    {
        let first = Services::new(c.clone(), None, &ServeOptions::default()).unwrap();
        first
            .db
            .create_user(
                "boss",
                "boss-password-1",
                Role::Admin,
                UserStatus::Active,
                "",
            )
            .unwrap();
        assert!(first.core.app_interface(), "decided at the start");
    }
    let s = Services::new(c, None, &ServeOptions::default()).unwrap();
    assert!(!s.core.app_interface());
    let main = assemble_all(&s, &ServeOptions::default()).main;
    let who = Who {
        basic: Some(("boss", "boss-password-1")),
        ..NOBODY
    };
    let r = send(&main, "GET", "/_admin/api/status", who, None).await;
    assert_eq!(r.status, StatusCode::OK);
}

/// The OCR presets (`POST /_admin/api/ocr/generations/preset`) and the routes the
/// picker reads (the generations, their stats, a layer's benchmark, the queue's
/// status) are the app's too: the desktop app's mark is the admin there; unmarked,
/// they refuse, and nothing changes.
#[tokio::test]
async fn presets_through_the_apps_pages() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    let r = send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    // The OCR scheduler answers the list's rates and memory (as `serve` starts it).
    s.services.ocr.start(s.services.stop.child_token());

    let preset = |who, body| {
        send(
            app,
            "POST",
            "/_admin/api/ocr/generations/preset",
            who,
            Some(body),
        )
    };
    // Unmarked: refused, a dry run included.
    let dry = json!({"preset": "open-licences", "dry_run": true});
    let r = preset(NOBODY, dry.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let r = preset(NOBODY, json!({"preset": "open-licences"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    for path in [
        "/_admin/api/ocr/generations",
        "/_admin/api/ocr/generations/stats",
    ] {
        let r = send(app, "GET", path, NOBODY, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: {}", r.text());
    }

    // Marked: the list carries the catalog, the dry run saves nothing, Apply saves.
    let r = send(app, "GET", "/_admin/api/ocr/generations", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let listed = r.json();
    assert_eq!(listed["preset"], "default");
    assert!(listed["preset_catalog"]["presets"].is_array());
    let primary = listed["generations"][0]["id"].as_str().unwrap().to_string();
    let r = preset(APP, dry).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let d = r.json();
    assert_eq!(d["dry_run"], true);
    assert_eq!(
        d["preview"]["order"],
        json!(["hayai-nova", "ppocr-manga", "paddle-manga"])
    );
    assert_eq!(s.services.core.config.read().ocr.preset, "default");
    let r = preset(APP, json!({"preset": "open-licences"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["preset"], "open-licences");
    let saved = bunko_core::config::load_config(s.services.core.config_path.as_deref()).unwrap();
    assert_eq!(saved.ocr.preset, "open-licences");
    assert_eq!(saved.ocr.generations.len(), 3);
    // The unmarked apply above changed nothing: the list is the preset's.
    let r = send(app, "GET", "/_admin/api/ocr/generations/stats", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());

    // A layer's benchmark and the queue's status answer the app (whatever the OCR
    // here says), and refuse the unmarked.
    let bench = format!("/_admin/api/ocr/generations/{primary}/bench");
    let r = send(app, "GET", &bench, APP, None).await;
    assert!(
        !matches!(r.status.as_u16(), 401 | 403 | 410),
        "{}: {}",
        r.status,
        r.text()
    );
    let r = send(app, "GET", &bench, NOBODY, None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text());
    let r = send(app, "GET", "/queue", APP, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.text().contains("mokuro-in-app"));
    assert!(r.text().contains("queue/queue.js"));
    let r = send(app, "GET", "/queue/api/status", APP, None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    s.services.stop.cancel();
}

#[tokio::test]
async fn desktop_conversion_uses_the_existing_admin_and_never_guesses_between_accounts() {
    let s = made_by_the_app();
    let app = &s.routers.app;
    send(app, "POST", "/setup/api/complete", APP, Some(simple())).await;
    let layout = &s.services.core.layout;
    let path = layout.library().join("positions.json");
    std::fs::write(&path, b"last page").unwrap();
    for name in ["caro", "nora"] {
        s.services
            .db
            .create_user(name, "a long password", Role::Admin, UserStatus::Active, "")
            .unwrap();
    }
    let route = "/_admin/api/storage/readers";
    let body = json!({"serve_readers":true,"admin_username":"nora"});
    let result = send(app, "PUT", route, APP, Some(body.clone())).await;
    assert_eq!(result.status, StatusCode::CONFLICT, "{}", result.text());
    assert!(path.exists());
    assert!(!s.services.core.config.read().server.serve_readers);
    s.services
        .db
        .update_user_role("nora", Role::Registered)
        .unwrap();
    let result = send(app, "PUT", route, APP, Some(body)).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.text());
    assert!(!path.exists());
    assert_eq!(
        std::fs::read(layout.users().join("caro/positions.json")).unwrap(),
        b"last page"
    );
    assert!(!layout.users().join("nora/positions.json").exists());
}
