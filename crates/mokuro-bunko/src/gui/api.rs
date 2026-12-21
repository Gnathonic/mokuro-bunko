//! `/app/api/...`: the pages' backend. Every route sits behind `super::guard`.

use super::jobs;
#[cfg(feature = "ocr")]
use super::setup;
use super::setup::ProcessorForm;
use super::spawn;
use super::{AppState, Role, paths, tray};
use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<AppState>>;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/app/api/info", get(info))
        .route("/app/api/autostart", post(set_autostart))
        .route("/app/api/ping", get(|| async { Json(json!({"ok": true})) }))
        .route("/app/api/instances", get(instances))
        .route(
            "/app/api/instances/{slot}/dashboard",
            get(instance_dashboard),
        )
        .route("/app/api/instances/{slot}/status", get(instance_status))
        .route("/app/api/ocr/request", post(ocr_request))
        .route("/app/api/fs", get(fs_list))
        .route("/app/api/server/start", post(server_start))
        .route("/app/api/server/new", post(server_new))
        .route("/app/api/server/health", get(server_health))
        .route("/app/api/processor/test", post(processor_test))
        .route("/app/api/processor/setup", post(processor_setup))
        .route(
            "/app/api/processor/config",
            get(processor_config).post(processor_config_set),
        )
        .route("/app/api/processor/start", post(processor_start))
        .route("/app/api/processor/status", get(processor_status))
        .route("/app/api/ocr/hardware", get(ocr_hardware))
        .route("/app/api/logs", get(logs_list))
        .route("/app/api/logs/tail", get(logs_tail))
        .route("/app/api/update", get(update_check))
        .route("/app/api/jobs", get(jobs_list).post(job_start))
        .route("/app/api/jobs/{id}", get(job_get))
        .route("/app/api/jobs/{id}/events", get(job_events))
        .route("/app/api/jobs/{id}/cancel", post(job_cancel))
        .route("/app/api/handoff", post(handoff))
        .route("/app/api/library/storage", get(library_storage))
        .route(
            "/app/api/library/connect",
            get(library_connect_status).post(library_connect),
        )
        .route(
            "/app/api/library/connect/cancel",
            post(library_connect_cancel),
        )
        .route(
            "/app/api/library/connect/account",
            post(library_connect_account),
        )
        .route(
            "/app/api/library/connect/paste",
            post(library_connect_paste),
        )
        .route(
            "/app/api/library/connect/create",
            post(library_connect_create),
        )
        .route("/app/api/library/disconnect", post(library_disconnect))
}

// ---- the library's storage (`library connect` / `disconnect`, 0.8 §7) ----------------
//
// The running server's Connect and Disconnect, for `mokuro-bunko library connect` and
// `library disconnect` (they ask here when a server runs on this storage, through
// `docker exec` too). The control token guards them like every other route; the
// answers carry the sign-in's code and state, never a secret.

// A refusal is the handler's whole answer.
#[allow(clippy::result_large_err)]
fn storage_of(state: &AppState) -> Result<Arc<bunko_server::storage::StorageControl>, Response> {
    state.storage.clone().ok_or_else(|| {
        fail(
            StatusCode::NOT_FOUND,
            "no library server runs on this control port",
        )
    })
}

async fn library_storage(State(state): S) -> Response {
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match blocking(move || s.status_json()).await {
        Some(v) => ok(v),
        None => fail(StatusCode::INTERNAL_SERVER_ERROR, "status failed"),
    }
}

/// `POST /app/api/library/connect` (a `ConnectRequest`): the flow the body names (the
/// CLI decides: browser, code or pasted address); the server restarts onto the
/// library once connected.
async fn library_connect(State(state): S, Json(body): Json<Value>) -> Response {
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let req: bunko_server::storage::connect::ConnectRequest = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => return bad(format!("invalid connect request: {e}")),
    };
    tracing::info!(
        "[STORAGE] library connect {} (local control API)",
        req.provider
    );
    // This listener is loopback only: the terminal shares the machine with the
    // server's loopback redirect, and opens the browser itself.
    let origin = bunko_server::storage::connect::RequestOrigin::cli();
    match s.connect(req, origin, true) {
        Ok(st) => ok(st.as_json()),
        Err(e) => bad(e),
    }
}

async fn library_connect_status(State(state): S) -> Response {
    match storage_of(&state) {
        Ok(s) => ok(s.connector().status().as_json()),
        Err(r) => r,
    }
}

async fn library_connect_cancel(State(state): S) -> Response {
    match storage_of(&state) {
        Ok(s) => {
            s.connector().cancel();
            ok(s.connector().status().as_json())
        }
        Err(r) => r,
    }
}

/// `POST /app/api/library/connect/paste` `{url}`: the address the browser ended on
/// (`library connect` asks for it on the terminal). Never logged.
async fn library_connect_paste(State(state): S, Json(body): Json<Value>) -> Response {
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some(url) = body["url"].as_str() else {
        return bad("url (the address the browser ended on) is required");
    };
    match s.connector().paste(url.to_string()).await {
        Ok(st) => ok(st.as_json()),
        Err(e) => bad(e),
    }
}

async fn library_connect_account(State(state): S, Json(body): Json<Value>) -> Response {
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let yes = body["use_this_account"].as_bool().unwrap_or(false);
    match s.decide_account(yes, true).await {
        Ok(st) => ok(st.as_json()),
        Err(e) => bad(e),
    }
}

/// `POST /app/api/library/connect/create`: "Create it?" after the Check.
async fn library_connect_create(State(state): S) -> Response {
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match s.connector().create_folder().await {
        Ok(check) => ok(json!({"check": check})),
        Err(e) => bad(e),
    }
}

/// `POST /app/api/library/disconnect` `{mode, wait_s?, folder?}`: 409 with `owed` when
/// results are still owed.
async fn library_disconnect(State(state): S, Json(body): Json<Value>) -> Response {
    use bunko_server::storage::disconnect::{DisconnectError, DisconnectMode};
    let s = match storage_of(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let mode = match DisconnectMode::from_json(&body) {
        Ok(m) => m,
        Err(e) => return bad(e),
    };
    let s2 = s.clone();
    match blocking(move || s2.disconnect(&mode)).await {
        Some(Ok(report)) => {
            let restarting = s.restart_soon();
            ok(json!({"report": report, "restarting": restarting}))
        }
        Some(Err(e @ DisconnectError::Owed(_))) => {
            (StatusCode::CONFLICT, Json(e.as_json())).into_response()
        }
        Some(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(e.as_json())).into_response(),
        None => fail(StatusCode::INTERNAL_SERVER_ERROR, "disconnect failed"),
    }
}

fn fail(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({"error": msg.to_string()}))).into_response()
}

fn bad(msg: impl std::fmt::Display) -> Response {
    fail(StatusCode::BAD_REQUEST, msg)
}

fn ok(v: Value) -> Response {
    Json(v).into_response()
}

#[cfg(not(feature = "ocr"))]
fn lite() -> Response {
    fail(
        StatusCode::NOT_IMPLEMENTED,
        "this is the lite build: OCR and the processor need the full build",
    )
}

/// Blocking work off the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    bunko_core::mem::spawn_blocking(f).await.ok()
}

fn library_url(state: &AppState) -> Option<(String, bunko_core::Config)> {
    let c = bunko_core::config::load_config(Some(&state.config_path)).ok()?;
    Some((spawn::local_server_url(&c), c))
}

/// Where a page of this listener opens the library server's own admin pages when they
/// are the desktop app's (`admin.in_app`): here on `serve`'s own listener, else through
/// the running server's control listener, signed in ([`instance_dashboard`]).
/// What the first screen's "Get started" chose for a library (`/app/api/server/new`):
/// the wizard goes on from its next step with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// "Add OCR to my Mokuro Reader library".
    Simple,
    /// "Host a library for readers".
    Host,
}

impl Purpose {
    /// The choice as the pages send it (`simple`, `host`; empty: host, as before the
    /// first screen asked). "processor" is not a library: nothing is made for it.
    fn parse(s: &str) -> Result<Purpose, String> {
        match s {
            "simple" => Ok(Purpose::Simple),
            "host" | "" => Ok(Purpose::Host),
            "processor" => {
                Err("a processor has no library here: pair it on the processor page".into())
            }
            other => Err(format!("unknown purpose {other:?}")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Purpose::Simple => "simple",
            Purpose::Host => "host",
        }
    }
}

/// The library server's setup wizard (its pages are the desktop app's), from its step
/// after the purpose: `/app/library/setup?purpose=simple`.
fn wizard_page(purpose: Purpose) -> String {
    format!(
        "{}setup?purpose={}",
        crate::control::APP_PAGES,
        purpose.as_str()
    )
}

/// Where the first screen goes once the library server answers: the wizard, signed in
/// on the server's control listener (from `gui`, through [`instance_dashboard`]).
fn wizard_link(state: &AppState, purpose: Purpose) -> String {
    if state.library_pages.is_some() {
        wizard_page(purpose)
    } else {
        format!(
            "/app/api/instances/server/dashboard?page=setup&purpose={}",
            purpose.as_str()
        )
    }
}

/// `s` as one query value (everything but unreserved characters and `/` escaped).
fn query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The header's entries on this machine (`/app/api/info` `nav`): only pages with
/// something behind them. Nothing set up: none (the first screen and the pairing page
/// stand alone). The setup helper (`gui`) has no status of its own worth a page.
fn nav_entries(
    role: Role,
    library: bool,
    processor: bool,
) -> Vec<(&'static str, &'static str, &'static str)> {
    if role == Role::Gui && !library && !processor {
        return Vec::new();
    }
    let mut nav = vec![("home", "Home", "/app/")];
    if processor || role == Role::Processor {
        nav.push(("settings", "Processor", "/app/settings"));
    }
    if role != Role::Gui {
        nav.push(("dashboard", "Status", "/app/dashboard"));
    }
    nav
}

fn app_admin_link(state: &AppState) -> &'static str {
    if state.library_pages.is_some() {
        crate::control::APP_PAGES
    } else {
        "/app/api/instances/server/dashboard?page=library"
    }
}

/// The library server of `config` runs: its control listener answers (its pages are
/// the desktop app's, `admin.in_app`: it has no network port), else its web address.
async fn server_up(state: &AppState, url: &str, config: &bunko_core::Config) -> bool {
    if !config.admin.in_app {
        return spawn::healthy(url).await;
    }
    let storage = role_storage(state, Role::Server);
    let Some(f) = blocking(move || bunko_control::read_control_file(&storage))
        .await
        .flatten()
        .filter(|f| f.role == Role::Server)
    else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
    else {
        return false;
    };
    client
        .get(format!("http://127.0.0.1:{}/control/status", f.port))
        .bearer_auth(&f.token)
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

/// [`server_up`], waiting up to `timeout`.
async fn wait_server_up(
    state: &AppState,
    url: &str,
    config: &bunko_core::Config,
    timeout: Duration,
) -> bool {
    let end = tokio::time::Instant::now() + timeout;
    loop {
        if server_up(state, url, config).await {
            return true;
        }
        if tokio::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

#[derive(Deserialize)]
struct StartAtLogin {
    on: bool,
}

async fn set_autostart(State(state): S, Json(choice): Json<StartAtLogin>) -> Response {
    if state.role != Role::Gui || tray::headless() {
        return fail(
            StatusCode::NOT_FOUND,
            "Start at login requires desktop setup",
        );
    }
    match blocking(move || crate::server_machine::login_item(&state.exe, Some(choice.on))).await {
        Some(Ok(Some(item))) => Json(json!({"on": item.ours})).into_response(),
        Some(Err(e)) => fail(StatusCode::CONFLICT, e),
        _ => fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Start at login is unavailable",
        ),
    }
}

async fn info(State(state): S) -> Response {
    let st = state.clone();
    let v = blocking(move || {
        let config_exists = st.config_path.is_file();
        let processor_exists = st.processor_config.is_file();
        let lib = library_url(&st);
        let autostart = if st.role == Role::Gui && !tray::headless() {
            crate::server_machine::login_item(&st.exe, None).ok().flatten()
                .map(|a| json!({"on": a.ours, "other": a.on && !a.ours}))
        } else {
            None
        };
        json!({
            "autostart": autostart,
            "version": bunko_core::VERSION,
            "flavor": crate::FLAVOR,
            "target": bunko_update::TARGET,
            "os": std::env::consts::OS,
            "role": st.role.as_str(),
            "ocr_build": cfg!(feature = "ocr"),
            "config_path": st.config_path,
            "config_exists": config_exists,
            "processor_config": st.processor_config,
            "processor_config_exists": processor_exists,
            "server_storage": paths::server_storage(&st.config_path),
            "processor_storage": paths::processor_storage(&st.processor_config),
            // Can this user write them? (A root-owned ~/.local cannot.) With a
            // writable alternative and the one-line fix for the pages to offer.
            "server_storage_check": paths::storage_check(&paths::server_storage(&st.config_path)),
            "processor_storage_check": paths::storage_check(&paths::processor_storage(&st.processor_config)),
            // A library server whose pages are the desktop app's (`admin.in_app`): no
            // web address; its admin pages open at `app_admin`.
            "library_url": lib.as_ref().filter(|l| !l.1.admin.in_app).map(|l| l.0.clone()),
            "admin_path": lib.as_ref().map(|l| l.1.admin.path.clone()),
            "in_app": lib.as_ref().is_some_and(|l| l.1.admin.in_app),
            "app_admin": app_admin_link(&st),
            "nav": nav_entries(st.role, config_exists, processor_exists)
                .into_iter()
                .map(|(key, label, href)| json!({"key": key, "label": label, "href": href}))
                .collect::<Vec<_>>(),
        })
    })
    .await
    .unwrap_or(Value::Null);
    ok(v)
}

/// Running instances on this machine (their `.control.json`), with a link to each
/// one's own dashboard ([`instance_dashboard`]: the browser never gets their token).
async fn instances(State(state): S) -> Response {
    let st = state.clone();
    let found = blocking(move || {
        let mut out = Vec::new();
        for (slot, storage) in [
            ("server", paths::server_storage(&st.config_path)),
            ("processor", paths::processor_storage(&st.processor_config)),
        ] {
            let Some(f) = bunko_control::read_control_file(&storage) else {
                continue;
            };
            let alive = f.pid != 0
                && spawn::pid_alive(f.pid)
                && std::net::TcpStream::connect_timeout(
                    &std::net::SocketAddr::from(([127, 0, 0, 1], f.port)),
                    Duration::from_millis(300),
                )
                .is_ok();
            out.push(json!({
                "role": f.role.as_str(),
                "pid": f.pid,
                "port": f.port,
                "version": f.version,
                "started_at": f.started_at,
                "alive": alive,
                "dashboard": alive.then(|| format!("/app/api/instances/{slot}/dashboard")),
            }));
        }
        out
    })
    .await
    .unwrap_or_default();
    // Only a library this machine is set up as (something else may answer on the
    // default port).
    let library = match library_url(&state).filter(|_| state.config_path.is_file()) {
        Some((url, c)) if c.admin.in_app => json!({
            "url": null,
            "up": server_up(&state, &url, &c).await,
            "admin": app_admin_link(&state),
        }),
        Some((url, _)) => json!({"url": url, "up": spawn::healthy(&url).await}),
        None => Value::Null,
    };
    ok(json!({"instances": found, "library": library}))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DashboardQuery {
    /// `library`: the library server's own setup and admin pages (`admin.in_app`), not
    /// its dashboard; `setup`: its setup wizard from the step after the purpose.
    page: Option<String>,
    /// With `page=setup`: `simple` or `host`.
    purpose: Option<String>,
}

/// `GET /app/api/instances/{server|processor}/dashboard[?page=library]`: sign the
/// browser in to the instance running on that storage. A single-use code is asked of it
/// with its bearer token (from its `.control.json`), and the browser is sent to its
/// `/app/login?c=<code>` on `http://127.0.0.1:<port>`, then to its dashboard (or, with
/// `page=library`, a library server's own pages there).
async fn instance_dashboard(
    State(state): S,
    UrlPath(slot): UrlPath<String>,
    Query(q): Query<DashboardQuery>,
) -> Response {
    let role = match slot.as_str() {
        "server" => Role::Server,
        "processor" => Role::Processor,
        _ => return fail(StatusCode::NOT_FOUND, "no such instance"),
    };
    let storage = role_storage(&state, role);
    let Some(f) = blocking(move || bunko_control::read_control_file(&storage))
        .await
        .flatten()
    else {
        return fail(StatusCode::NOT_FOUND, "that instance is not running");
    };
    let next = match (role, q.page.as_deref()) {
        (Role::Server, Some("library")) => crate::control::APP_PAGES.to_string(),
        (Role::Server, Some("setup")) => {
            match Purpose::parse(q.purpose.as_deref().unwrap_or_default()) {
                Ok(p) => wizard_page(p),
                Err(e) => return bad(e),
            }
        }
        _ => "/app/dashboard".to_string(),
    };
    match login_code(f.port, &f.token).await {
        Some(code) => axum::response::Redirect::to(&format!(
            "http://127.0.0.1:{}/app/login?c={code}&next={}",
            f.port,
            query_value(&next)
        ))
        .into_response(),
        None => fail(
            StatusCode::BAD_GATEWAY,
            "that instance did not answer; open its dashboard from the tray",
        ),
    }
}

/// `GET /app/api/instances/{server|processor}/status`: the running instance's
/// `/control/status` (the setup's last page shows its OCR backend install).
async fn instance_status(State(state): S, UrlPath(slot): UrlPath<String>) -> Response {
    let role = match slot.as_str() {
        "server" => Role::Server,
        "processor" => Role::Processor,
        _ => return fail(StatusCode::NOT_FOUND, "no such instance"),
    };
    let storage = role_storage(&state, role);
    let Some(f) = blocking(move || bunko_control::read_control_file(&storage))
        .await
        .flatten()
    else {
        return fail(StatusCode::NOT_FOUND, "that instance is not running");
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
    else {
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "no HTTP client");
    };
    match client
        .get(format!("http://127.0.0.1:{}/control/status", f.port))
        .bearer_auth(&f.token)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => match r.json::<Value>().await {
            Ok(v) => ok(v),
            Err(e) => fail(StatusCode::BAD_GATEWAY, e),
        },
        _ => fail(StatusCode::BAD_GATEWAY, "that instance did not answer"),
    }
}

/// The OCR step's choices (`POST /app/api/ocr/request`).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct OcrRequestBody {
    role: Option<String>,
    variant: Option<String>,
    from: Option<String>,
    no_models: bool,
    force: bool,
}

/// `POST /app/api/ocr/request`: keep the setup's OCR choices for the background
/// install the started server or processor runs (`<backends>/.install-request.json`;
/// it removes the file once an install with them succeeded).
async fn ocr_request(State(state): S, Json(b): Json<OcrRequestBody>) -> Response {
    #[cfg(feature = "ocr")]
    {
        let role = match role_of(b.role.as_deref()) {
            Ok(r) => r,
            Err(e) => return *e,
        };
        let storage = role_storage(&state, role);
        let backends =
            bunko_engines::EngineConfig::new(storage.join("models"), bunko_engines::Backend::Auto)
                .backends_dir();
        let req = crate::ocr_install::InstallRequest {
            variant: b.variant.filter(|v| !v.is_empty() && v != "auto"),
            from: b
                .from
                .filter(|f| !f.trim().is_empty())
                .map(|f| PathBuf::from(f.trim())),
            no_models: b.no_models,
            force: b.force,
            // Asked for on this page: a restart before it ends finishes it.
            asked: true,
            asked_failures: 0,
        };
        if let Some(v) = &req.variant
            && !["cpu", "cu130", "rocm7.1", "vulkan"].contains(&v.as_str())
        {
            return bad(format!("variant: {v}?"));
        }
        let plain = req == crate::ocr_install::InstallRequest::default();
        let path = crate::ocr_install::InstallRequest::path(&backends);
        let written = blocking(move || {
            if plain {
                // Nothing beyond what the configuration decides.
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                    _ => Ok(None),
                }
            } else {
                req.write(&backends)
                    .map(|()| Some(path))
                    .map_err(|e| e.to_string())
            }
        })
        .await;
        match written {
            Some(Ok(p)) => ok(json!({"saved": p})),
            Some(Err(e)) => bad(e),
            None => fail(StatusCode::INTERNAL_SERVER_ERROR, "could not save"),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = (state, b);
        lite()
    }
}

/// The tray runs `role` from now on: its entry goes into tray.json (so the next start
/// of the app runs it too), and a running tray picks it up within seconds; with no
/// tray running on a desktop, the tray is started (it starts the role). None: no tray
/// (the lite build, or headless): the caller starts the role itself.
async fn hand_to_tray(state: &AppState, role: Role) -> Option<String> {
    let log = paths::server_storage(&state.config_path)
        .join("logs")
        .join("tray-start-console.log");
    hand_to_tray_at(state.exe.clone(), role, service_config(state, role), log).await
}

/// Add `role` (run with its config `cfg`) to the tray's managed list and make sure a
/// tray runs it: a note on what happened, or None when no tray will (headless, lite
/// build, no tray.json). `log`: where a tray started here writes its console.
pub(crate) async fn hand_to_tray_at(
    exe: PathBuf,
    role: Role,
    cfg: PathBuf,
    log: PathBuf,
) -> Option<String> {
    blocking(move || -> Option<String> {
        let cmd = tray::tray_command(&exe)?;
        let path = tray::config_path(&exe);
        let mut conf = tray::load(&path).ok()?;
        let entry = tray::entry(role, &cfg);
        if !conf.managed.contains(&entry) {
            tray::set_role(&mut conf, role.as_str(), Some(entry));
            tray::save(&path, &conf).ok()?;
        }
        if tray::tray_running(&exe) {
            return Some(format!("the tray runs the {}", role.as_str()));
        }
        if tray::headless() {
            return None;
        }
        let _ = std::fs::create_dir_all(log.parent()?);
        // The page that hands over is the wizard: the tray opens no second one.
        let envs = [(tray::FROM_SETUP_ENV, "1")];
        match spawn::spawn_detached_env(&cmd.0, &cmd.1, &log, &envs) {
            Ok(pid) => Some(format!(
                "started the tray (pid {pid}); it runs the {}",
                role.as_str()
            )),
            Err(e) => {
                tracing::warn!("could not start the tray: {e}");
                None
            }
        }
    })
    .await
    .flatten()
}

/// A sign-in code from the control listener on `port` (`POST /control/login-code`).
async fn login_code(port: u16, token: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .build()
        .ok()?;
    let resp = client
        .post(format!("http://127.0.0.1:{port}/control/login-code"))
        .bearer_auth(token)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().await.ok()?;
    let code = v["code"].as_str()?;
    (code.len() == 32 && code.bytes().all(|b| b.is_ascii_hexdigit())).then(|| code.to_string())
}

#[derive(Deserialize)]
struct FsQuery {
    path: Option<String>,
    /// Comma-separated extensions of files to list too (`pem,crt`).
    exts: Option<String>,
}

/// The folder picker: subfolders (and chosen files) of a folder on this machine.
async fn fs_list(Query(q): Query<FsQuery>) -> Response {
    let dir = q
        .path
        .filter(|p| !p.trim().is_empty())
        .map(|p| bunko_core::storage::expand_user(Path::new(p.trim())))
        .unwrap_or_else(bunko_core::storage::home_dir);
    let exts: Vec<String> = q
        .exts
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().trim_start_matches('.').to_string())
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .collect();
    match blocking(move || bunko_server::fs_browse::list_dir(&dir, &exts)).await {
        Some(Ok(v)) => ok(v),
        Some(Err(e)) => bad(e),
        None => fail(StatusCode::INTERNAL_SERVER_ERROR, "listing failed"),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ServerNew {
    /// Bunko's own folder (empty: the default; the first screen asks only when the
    /// default cannot be written).
    storage: String,
    /// What the first screen chose: `simple` or `host` (empty: host). `processor` is
    /// refused before anything is written: a processor has no library here.
    purpose: String,
}

/// The first screen's "Get started" for a library: write a config.yaml when there is
/// none (Bunko's folder, a free port), start the server (the tray runs it), and say
/// where the window goes: the server's setup wizard from its step after the purpose
/// (its admin panel once set up).
async fn server_new(State(state): S, Json(b): Json<ServerNew>) -> Response {
    let purpose = match Purpose::parse(b.purpose.trim()) {
        Ok(p) => p,
        Err(e) => return bad(e),
    };
    let path = state.config_path.clone();
    let written = blocking(move || write_first_config(&path, b.storage.trim())).await;
    match written {
        Some(Ok(())) => {}
        Some(Err(e)) => return bad(e),
        None => {
            return fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not write the config",
            );
        }
    }
    // What the setup is for, kept with the server's pending setup: every way into the
    // unfinished wizard (the tray's "Open admin panel" included) resumes past it.
    let path = state.config_path.clone();
    let kept = blocking(move || {
        let base = crate::cfgfile::load_effective_quiet(&path)
            .map_err(|e| e.to_string())?
            .storage
            .base_path;
        bunko_server::accounts::store_purpose(&base, Some(purpose.as_str()))
            .map_err(|e| format!("{}: {e}", base.display()))
    })
    .await;
    if let Some(Err(e)) = kept {
        tracing::warn!("the setup's purpose was not kept: {e}");
    }
    let resp = start_server(&state).await;
    if !resp.0 {
        return ok(resp.1);
    }
    let mut v = resp.1;
    let url = v["url"].as_str().unwrap_or_default().to_string();
    if v["in_app"].as_bool() == Some(true) {
        // Its pages are the desktop app's: the server's control listener, signed in,
        // at the wizard's step after the purpose (the admin panel once set up).
        v["open"] = json!(wizard_link(&state, purpose));
    } else {
        let next = match setup_needed(&url).await {
            Some(false) => "/_admin",
            _ => "/setup",
        };
        v["open"] = json!(format!("{}{next}", url.trim_end_matches('/')));
    }
    if state.role == Role::Gui {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = st.handoff.send(true);
        });
    }
    ok(v)
}

/// A config.yaml for a new library server, unless one exists: `storage` (empty: the
/// default folder), port 8080 or the next free one.
fn write_first_config(path: &Path, storage: &str) -> Result<(), String> {
    if path.is_file() {
        return Ok(());
    }
    let mut config = bunko_core::Config::default();
    if !storage.is_empty() {
        let p = bunko_core::storage::expand_user(Path::new(storage));
        if !p.is_absolute() {
            return Err("library folder: give its full path".into());
        }
        config.storage.base_path = p;
    }
    paths::ensure_writable(&config.storage.base_path)
        .map_err(|e| format!("{}: {e}", config.storage.base_path.display()))?;
    config.server.port =
        free_port(FIRST_PORTS, port_taken_here).ok_or("no free port between 8080 and 8099")?;
    // The desktop app made it: its setup and admin pages are the app's, and it opens
    // its network port only to serve readers (with an admin account).
    config.admin.in_app = true;
    crate::cfgfile::save(&config, path).map_err(|e| e.to_string())?;
    tracing::info!(
        "wrote {} (library folder {}, port {})",
        path.display(),
        config.storage.base_path.display(),
        config.server.port
    );
    Ok(())
}

/// The ports a first config may take: 8080, else the next free one.
const FIRST_PORTS: std::ops::Range<u16> = 8080..8100;

/// The addresses the port probe touches: this computer's loopback only. Binding any
/// other address (`0.0.0.0` above all) is what makes Windows Firewall ask whether
/// Bunko may serve the networks; a desktop config opens no network port until readers
/// connect ("Let readers connect", which refuses a port another program holds).
const PROBE_ADDRS: [std::net::IpAddr; 2] = [
    std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
];

/// The first port of `ports` that `taken` does not claim.
fn free_port(ports: std::ops::Range<u16>, taken: impl Fn(u16) -> bool) -> Option<u16> {
    ports.into_iter().find(|p| !taken(*p))
}

/// Whether a program on this computer holds `port`, asked on the loopback addresses
/// only ([`PROBE_ADDRS`]): something accepts a connection there (a server listening on
/// all addresses answers on loopback too), or the port cannot be bound there. The
/// connection is the test that matters: a loopback bind beside a listener on all
/// addresses succeeds on Windows (same user) and, with `SO_REUSEADDR` (Rust sets it
/// on Unix), on macOS; only Linux refuses it.
fn port_taken_here(port: u16) -> bool {
    PROBE_ADDRS.iter().any(|ip| {
        let addr = std::net::SocketAddr::new(*ip, port);
        // A refused connection is quick on Linux and macOS; Windows retries it for
        // about two seconds, hence the short limit (a listener answers on loopback
        // within milliseconds).
        std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
    }) || std::net::TcpListener::bind((PROBE_ADDRS[0], port)).is_err()
}

/// Does the server at `url` still need its first-run setup? (None: no answer.)
async fn setup_needed(url: &str) -> Option<bool> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .danger_accept_invalid_certs(true)
        .build()
        .ok()?;
    let v: Value = client
        .get(format!("{}/setup/api/status", url.trim_end_matches('/')))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("needs_setup").and_then(Value::as_bool)
}

/// Start `serve` in the background and wait for it to answer.
async fn server_start(State(state): S) -> Response {
    let (_, v) = start_server(&state).await;
    ok(v)
}

/// (up, the answer).
async fn start_server(state: &Arc<AppState>) -> (bool, Value) {
    let Some((url, config)) = library_url(state) else {
        return (
            false,
            json!({"up": false, "error": format!("{} does not load", state.config_path.display())}),
        );
    };
    let in_app = config.admin.in_app;
    if server_up(state, &url, &config).await {
        return (
            true,
            json!({"url": url, "in_app": in_app, "already_running": true, "up": true}),
        );
    }
    let log = spawn::stdout_log(&config.storage.base_path, "serve-console.log");
    // A running tray takes it over (tray.json); it starts it within seconds.
    let tray = hand_to_tray(state, Role::Server).await;
    if let Some(note) = &tray
        && wait_server_up(state, &url, &config, Duration::from_secs(40)).await
    {
        return (
            true,
            json!({"url": url, "in_app": in_app, "up": true, "by_tray": true, "note": note}),
        );
    }
    let args = vec![
        "-c".to_string(),
        state.config_path.display().to_string(),
        "serve".to_string(),
    ];
    // Started for the tray when there is one (it adopts it: Quit stops it).
    let envs: &[(&str, &str)] = if tray.is_some() {
        &[(bunko_control::MANAGED_ENV, "1")]
    } else {
        &[]
    };
    let mark = spawn::file_len(&log);
    let pid = match spawn::spawn_detached_env(&state.exe, &args, &log, envs) {
        Ok(p) => p,
        Err(e) => {
            return (
                false,
                json!({"up": false, "error": format!("could not start the server: {e}")}),
            );
        }
    };
    let up = wait_server_up(state, &url, &config, Duration::from_secs(45)).await;
    let tail = if up {
        String::new()
    } else {
        spawn::start_output(&log, mark, 30)
    };
    (
        up,
        json!({"url": url, "in_app": in_app, "pid": pid, "up": up, "log": log, "output": tail}),
    )
}

async fn server_health(State(state): S) -> Response {
    match library_url(&state) {
        Some((url, c)) => ok(json!({
            "url": (!c.admin.in_app).then_some(&url),
            "up": server_up(&state, &url, &c).await,
        })),
        None => ok(json!({"url": null, "up": false})),
    }
}

async fn processor_test(Json(form): Json<ProcessorForm>) -> Response {
    #[cfg(feature = "ocr")]
    {
        match setup::test_connection(&form).await {
            Ok(v) => ok(v),
            Err(e) => bad(e),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = form;
        lite()
    }
}

async fn processor_setup(State(state): S, Json(form): Json<ProcessorForm>) -> Response {
    #[cfg(feature = "ocr")]
    {
        match setup::write_processor(&form, &state.processor_config).await {
            Ok(v) => ok(v),
            Err(e) => bad(e),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = (form, state);
        lite()
    }
}

async fn processor_config(State(state): S) -> Response {
    #[cfg(feature = "ocr")]
    {
        let p = state.processor_config.clone();
        match blocking(move || setup::read_processor(&p)).await {
            Some(Ok(v)) => ok(v),
            Some(Err(e)) => bad(e),
            None => fail(StatusCode::INTERNAL_SERVER_ERROR, "read failed"),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = state;
        lite()
    }
}

async fn processor_config_set(State(state): S, Json(form): Json<ProcessorForm>) -> Response {
    #[cfg(feature = "ocr")]
    {
        match setup::update_processor(&form, &state.processor_config).await {
            Ok(v) => ok(v),
            Err(e) => bad(e),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = (form, state);
        lite()
    }
}

/// Start `processor serve` in the background; wait for its first status.
async fn processor_start(State(state): S) -> Response {
    #[cfg(feature = "ocr")]
    {
        let log = paths::server_storage(&state.config_path)
            .join("logs")
            .join("tray-start-console.log");
        match start_processor(&state.exe, &state.processor_config, Some(log)).await {
            Ok(v) => ok(v),
            Err(e) => bad(e),
        }
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = state;
        lite()
    }
}

/// Start `processor serve --config <cfg>`: handed to the tray when `tray_log` is set
/// and a tray takes it (`tray_log`: where a tray started here logs), else detached in
/// the background. Waits for its first status; `Err` when it cannot start at all.
#[cfg(feature = "ocr")]
pub(crate) async fn start_processor(
    exe: &Path,
    cfg: &Path,
    tray_log: Option<PathBuf>,
) -> Result<Value, String> {
    let cfg = cfg.to_path_buf();
    let loaded = bunko_processor::load_processor_config(&cfg)
        .map_err(|e| format!("{}: {e}", cfg.display()))?;
    let storage = loaded.processor.storage.clone();
    let before = bunko_processor::status::read_status(&storage)
        .get("updated_at")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let log = spawn::stdout_log(&storage, "processor-console.log");
    // A running tray takes it over (tray.json); it starts it within seconds.
    let tray = match tray_log {
        Some(tl) => hand_to_tray_at(exe.to_path_buf(), Role::Processor, cfg.clone(), tl).await,
        None => None,
    };
    if let Some(note) = &tray {
        let end = tokio::time::Instant::now() + Duration::from_secs(25);
        while tokio::time::Instant::now() < end {
            if let Some(f) = bunko_control::read_control_file(&storage)
                && spawn::pid_alive(f.pid)
            {
                let status = bunko_processor::status::read_status(&storage);
                return Ok(json!({"pid": f.pid, "by_tray": true, "note": note,
                    "state": status.get("state").and_then(Value::as_str).unwrap_or("starting"),
                    "status": status, "running": true, "log": log, "output": ""}));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let args = vec![
        "processor".to_string(),
        "serve".to_string(),
        "--config".to_string(),
        cfg.display().to_string(),
    ];
    let envs: &[(&str, &str)] = if tray.is_some() {
        &[(bunko_control::MANAGED_ENV, "1")]
    } else {
        &[]
    };
    let mark = spawn::file_len(&log);
    let pid = spawn::spawn_detached_env(exe, &args, &log, envs)
        .map_err(|e| format!("could not start the processor: {e}"))?;
    let end = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut status = serde_json::Map::new();
    while tokio::time::Instant::now() < end {
        status = bunko_processor::status::read_status(&storage);
        let fresh = status
            .get("updated_at")
            .and_then(Value::as_f64)
            .is_some_and(|t| t > before);
        if fresh && status.get("state").and_then(Value::as_str) != Some("stopped") {
            break;
        }
        if !spawn::pid_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let state_s = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("starting")
        .to_string();
    let output = if state_s == "connected" {
        String::new()
    } else {
        spawn::start_output(&log, mark, 30)
    };
    Ok(json!({"pid": pid, "state": state_s, "status": status,
              "running": spawn::pid_alive(pid), "log": log, "output": output}))
}

async fn processor_status(State(state): S) -> Response {
    let storage = paths::processor_storage(&state.processor_config);
    #[cfg(feature = "ocr")]
    {
        let s = bunko_processor::status::read_status(&storage);
        ok(
            json!({"status": s, "line": bunko_processor::status::describe(&s),
                  "storage": storage}),
        )
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = storage;
        lite()
    }
}

/// `install-ocr --list` as data: the hardware, the pack it would pick, what is
/// installed for each role.
async fn ocr_hardware(State(state): S) -> Response {
    #[cfg(feature = "ocr")]
    {
        let st = state.clone();
        let v = blocking(move || {
            let hw = crate::hwdetect::detect();
            let choice = crate::hwdetect::choose(&hw, bunko_update::TARGET);
            let mut packs = Vec::new();
            let roots = [
                (
                    "server",
                    paths::server_storage(&st.config_path).join("backends"),
                ),
                (
                    "processor",
                    paths::processor_storage(&st.processor_config).join("backends"),
                ),
            ];
            let mut seen: Vec<PathBuf> = Vec::new();
            for (role, dir) in roots
                .into_iter()
                .chain(crate::cmd::install_ocr::bundled_dir().map(|d| ("bundled", d)))
            {
                for (p, m) in bunko_update::backend::installed(&dir) {
                    if seen.contains(&p) {
                        continue;
                    }
                    seen.push(p.clone());
                    packs.push(json!({"role": role, "dir": p, "name": m.name,
                        "variant": m.variant, "target": m.target,
                        "version": m.bunko_version,
                        "complete": crate::cmd::install_ocr::pack_complete(&p, &m)}));
                }
            }
            json!({
                "target": bunko_update::TARGET,
                "nvidia_driver": hw.nvidia_driver,
                "nvidia_gpus": hw.nvidia_gpus,
                "amd_gfx": hw.amd_gfx,
                "vulkan_gpus": hw.vulkan_gpus.iter().map(crate::hwdetect::Adapter::label).collect::<Vec<_>>(),
                "vulkan_pack": crate::hwdetect::vulkan_wanted("auto", &hw, bunko_update::TARGET),
                "hidden": hw.hidden,
                "auto_variant": choice.variant,
                "reason": choice.reason,
                "hint": choice.hint,
                "variants": ["cpu", "cu130", "rocm7.1", "vulkan"],
                "packs": packs,
                // The offline OCR files shipped with this app (macOS disk image):
                // install-ocr takes them when no folder is given.
                "bundled_offline": crate::cmd::install_ocr::bundled_offline_dir(),
                "engines": bunko_engines::models::ENGINES,
            })
        })
        .await
        .unwrap_or(Value::Null);
        ok(v)
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = state;
        lite()
    }
}

#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn role_of(s: Option<&str>) -> Result<Role, Box<Response>> {
    match s.unwrap_or("server") {
        "server" => Ok(Role::Server),
        "processor" => Ok(Role::Processor),
        other => Err(Box::new(bad(format!("role: {other}?")))),
    }
}

fn service_config(state: &AppState, role: Role) -> PathBuf {
    match role {
        Role::Processor => state.processor_config.clone(),
        _ => state.config_path.clone(),
    }
}

/// The storage a role's running instance keeps its `.control.json` in.
fn role_storage(state: &AppState, role: Role) -> PathBuf {
    match role {
        Role::Processor => paths::processor_storage(&state.processor_config),
        _ => paths::server_storage(&state.config_path),
    }
}

/// The log directories the pages may read: `<storage>/logs` of each role.
fn log_dirs(state: &AppState) -> Vec<(&'static str, PathBuf)> {
    vec![
        (
            "server",
            paths::server_storage(&state.config_path).join("logs"),
        ),
        (
            "processor",
            paths::processor_storage(&state.processor_config).join("logs"),
        ),
    ]
}

async fn logs_list(State(state): S) -> Response {
    let st = state.clone();
    let v = blocking(move || {
        let mut files = Vec::new();
        for (role, dir) in log_dirs(&st) {
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if !md.is_file() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if !paths::plain_file_name(&name) {
                    continue;
                }
                let modified = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                files.push(json!({"id": format!("{role}:{name}"), "role": role,
                    "name": name, "size": md.len(), "modified": modified,
                    "path": dir.join(&name)}));
            }
        }
        files.sort_by(|a, b| b["modified"].as_u64().cmp(&a["modified"].as_u64()));
        let dirs: Vec<Value> = log_dirs(&st)
            .into_iter()
            .map(|(r, d)| json!({"role": r, "dir": d}))
            .collect();
        json!({"files": files, "dirs": dirs})
    })
    .await
    .unwrap_or(Value::Null);
    ok(v)
}

#[derive(Deserialize)]
struct TailQuery {
    id: String,
    lines: Option<usize>,
}

/// The end of one log file, named by the id `logs_list` gave it. The file must be a
/// regular file directly in that role's log directory (no `..`, no symlink out).
pub fn resolve_log(dirs: &[(&str, PathBuf)], id: &str) -> Result<PathBuf, String> {
    let (role, name) = id.split_once(':').ok_or("no such log")?;
    if !paths::plain_file_name(name) {
        return Err("no such log".into());
    }
    let dir = dirs
        .iter()
        .find(|(r, _)| *r == role)
        .map(|(_, d)| d)
        .ok_or("no such log")?;
    let dir = std::fs::canonicalize(dir).map_err(|_| "no such log")?;
    let file = std::fs::canonicalize(dir.join(name)).map_err(|_| "no such log")?;
    if file.parent() != Some(dir.as_path()) || !file.is_file() {
        return Err("no such log".into());
    }
    Ok(file)
}

async fn logs_tail(State(state): S, Query(q): Query<TailQuery>) -> Response {
    let st = state.clone();
    let v = blocking(move || {
        let file = resolve_log(&log_dirs(&st), &q.id)?;
        let n = q.lines.unwrap_or(300).clamp(1, 5000);
        spawn::tail_file(&file, n)
            .map(|text| json!({"id": q.id, "path": file, "text": text}))
            .map_err(|e| e.to_string())
    })
    .await;
    match v {
        Some(Ok(v)) => ok(v),
        Some(Err(e)) => fail(StatusCode::NOT_FOUND, e),
        None => fail(StatusCode::INTERNAL_SERVER_ERROR, "failed"),
    }
}

async fn update_check(State(state): S) -> Response {
    let c = bunko_core::config::load_config(Some(&state.config_path)).unwrap_or_default();
    let updater = bunko_update::Updater::new(
        c.update.manifest_url.clone(),
        c.update.channel.clone(),
        crate::update_flavor(),
    );
    let status = updater.check().await;
    ok(json!({
        "current": status.current,
        "latest": status.latest,
        "available": status.available,
        "notes_url": status.notes_url,
        "install": crate::cmd::update::describe_install(&status.install),
        "can_apply": status.can_apply,
        "docker_image": status.docker_image,
        "error": status.error,
        "channel": updater.channel(),
        "channel_setting": c.update.channel,
        "check": c.update.check,
    }))
}

async fn jobs_list(State(state): S) -> Response {
    let list: Vec<Value> = state.jobs.all().iter().map(|j| j.summary()).collect();
    ok(json!({"jobs": list}))
}

async fn job_get(State(state): S, UrlPath(id): UrlPath<u64>) -> Response {
    match state.jobs.get(id) {
        Some(j) => {
            let mut v = j.summary();
            v["output"] = json!(j.output());
            ok(v)
        }
        None => fail(StatusCode::NOT_FOUND, "no such job"),
    }
}

#[derive(Deserialize)]
struct FromQuery {
    from: Option<u64>,
}

async fn job_events(
    State(state): S,
    UrlPath(id): UrlPath<u64>,
    Query(q): Query<FromQuery>,
) -> Response {
    match state.jobs.get(id) {
        Some(j) => jobs::events(j, q.from.unwrap_or(0)).into_response(),
        None => fail(StatusCode::NOT_FOUND, "no such job"),
    }
}

async fn job_cancel(State(state): S, UrlPath(id): UrlPath<u64>) -> Response {
    match state.jobs.get(id) {
        Some(j) => {
            j.cancel();
            ok(j.summary())
        }
        None => fail(StatusCode::NOT_FOUND, "no such job"),
    }
}

/// A job request: which CLI command, with which options.
#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct JobRequest {
    pub kind: String,
    pub processor: bool,
    pub variant: Option<String>,
    pub from: Option<String>,
    pub dir: Option<String>,
    pub no_models: bool,
    pub force: bool,
    pub engine: Option<String>,
    pub auto_cert: bool,
    pub cert: Option<String>,
    pub key: Option<String>,
    pub hostname: Option<String>,
    pub days: Option<u32>,
}

fn existing_dir(p: &str, what: &str) -> Result<String, String> {
    let p = bunko_core::storage::expand_user(Path::new(p.trim()));
    if !p.is_absolute() || !p.is_dir() {
        return Err(format!("{what}: {} is not a folder", p.display()));
    }
    Ok(p.display().to_string())
}

fn existing_file(p: &str, what: &str) -> Result<String, String> {
    let p = bunko_core::storage::expand_user(Path::new(p.trim()));
    if !p.is_absolute() || !p.is_file() {
        return Err(format!("{what}: {} is not a file", p.display()));
    }
    Ok(p.display().to_string())
}

/// The CLI arguments (after the global `-c`) and title of a job. Every value is
/// checked; nothing goes through a shell.
pub fn job_args(r: &JobRequest, processor_config: &Path) -> Result<(Vec<String>, String), String> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
    let proc_flag = |mut a: Vec<String>| {
        if r.processor {
            a.push("--processor".into());
        }
        a
    };
    let pc = processor_config.display().to_string();
    Ok(match r.kind.as_str() {
        "doctor" => (proc_flag(s(&["doctor"])), "Diagnostics".into()),
        "install-ocr" | "install-ocr-list" => {
            let mut a = s(&["install-ocr"]);
            if r.kind == "install-ocr-list" {
                a.push("--list".into());
            }
            if let Some(v) = r.variant.as_deref().filter(|v| !v.is_empty()) {
                if !["auto", "cpu", "cu130", "rocm7.1", "vulkan"].contains(&v) {
                    return Err(format!("variant: {v}?"));
                }
                a.extend(s(&["--variant", v]));
            }
            if let Some(f) = r.from.as_deref().filter(|f| !f.trim().is_empty()) {
                a.push("--from".into());
                a.push(existing_dir(f, "install from")?);
            }
            if let Some(d) = r.dir.as_deref().filter(|d| !d.trim().is_empty()) {
                let d = bunko_core::storage::expand_user(Path::new(d.trim()));
                if !d.is_absolute() {
                    return Err("install into: give a full path".into());
                }
                a.push("--dir".into());
                a.push(d.display().to_string());
            }
            if r.no_models {
                a.push("--no-models".into());
            }
            if r.force {
                a.push("--force".into());
            }
            (proc_flag(a), "Install the OCR backend".into())
        }
        "models-list" => (proc_flag(s(&["models", "list"])), "Models".into()),
        "models-verify" => (
            proc_flag(s(&["models", "verify"])),
            "Verify the models".into(),
        ),
        "models-download" => {
            let mut a = s(&["models", "download"]);
            if let Some(e) = r.engine.as_deref().filter(|e| !e.is_empty()) {
                // Any engine of the registry: `models download` itself says when this
                // build was made without one.
                if bunko_core::engines::engine(e).is_none() {
                    return Err(format!("engine: {e}?"));
                }
                a.extend(s(&["--engine", e]));
            }
            (proc_flag(a), "Download the models".into())
        }
        "ssl-status" => (s(&["ssl", "status"]), "HTTPS status".into()),
        "ssl-disable" => (s(&["ssl", "disable"]), "Turn HTTPS off".into()),
        "ssl-enable" => {
            let mut a = s(&["ssl", "enable"]);
            if r.auto_cert {
                a.push("--auto-cert".into());
            } else {
                a.push("--cert".into());
                a.push(existing_file(
                    r.cert.as_deref().unwrap_or(""),
                    "certificate",
                )?);
                a.push("--key".into());
                a.push(existing_file(
                    r.key.as_deref().unwrap_or(""),
                    "private key",
                )?);
            }
            (a, "Turn HTTPS on".into())
        }
        "ssl-generate" => {
            let host = r.hostname.as_deref().unwrap_or("localhost").trim();
            if host.is_empty()
                || !host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c))
            {
                return Err(format!("hostname: {host}?"));
            }
            let days = r.days.unwrap_or(365).clamp(1, 36500);
            (
                s(&[
                    "ssl",
                    "generate",
                    "--hostname",
                    host,
                    "--days",
                    &days.to_string(),
                ]),
                "Make a self-signed certificate".into(),
            )
        }
        "update-check" => (s(&["update", "check"]), "Check for updates".into()),
        "update-apply" => (s(&["update", "apply", "-y"]), "Install the update".into()),
        "config-show" => (s(&["config", "show"]), "Configuration".into()),
        "config-path" => (s(&["config", "path"]), "Where the files are".into()),
        "processor-status" => (
            s(&["processor", "status", "--config", &pc]),
            "Processor status".into(),
        ),
        "processor-service" => (
            s(&["processor", "service", "--config", &pc]),
            "Processor service file".into(),
        ),
        "dyndns-status" => (s(&["dyndns", "status"]), "Dynamic DNS".into()),
        "dyndns-update" => (s(&["dyndns", "update"]), "Update the DNS record now".into()),
        "dyndns-enable" => (s(&["dyndns", "enable"]), "Turn Dynamic DNS on".into()),
        "dyndns-disable" => (s(&["dyndns", "disable"]), "Turn Dynamic DNS off".into()),
        "tunnel-status" => (s(&["tunnel", "status"]), "Cloudflare tunnel".into()),
        "healthcheck" => (s(&["healthcheck"]), "Health check".into()),
        other => return Err(format!("unknown job kind: {other}")),
    })
}

/// Heavy jobs that must not run twice at once.
const EXCLUSIVE: [&str; 3] = ["install-ocr", "models-download", "update-apply"];

async fn job_start(State(state): S, Json(r): Json<JobRequest>) -> Response {
    let (args, title) = match job_args(&r, &state.processor_config) {
        Ok(x) => x,
        Err(e) => return bad(e),
    };
    if EXCLUSIVE.contains(&r.kind.as_str())
        && let Some(j) = EXCLUSIVE.iter().find_map(|k| state.jobs.running(k))
    {
        return fail(
            StatusCode::CONFLICT,
            format!("{} is still running (job {})", j.title, j.id),
        );
    }
    let mut full = vec!["-c".to_string(), state.config_path.display().to_string()];
    full.extend(args);
    let envs = vec![(
        "MOKURO_PROCESSOR_CONFIG".to_string(),
        state.processor_config.display().to_string(),
    )];
    let job = state.jobs.start(&r.kind, &title, &state.exe, full, envs);
    ok(job.summary())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HandoffBody {
    /// Where the browser goes next (for the log).
    url: String,
}

/// The wizard is done and the browser moved on to a started instance: the `gui`
/// command exits shortly (other roles ignore it).
async fn handoff(State(state): S, Json(b): Json<HandoffBody>) -> Response {
    if state.role != Role::Gui {
        return ok(json!({"exiting": false}));
    }
    tracing::info!("handing off to {}", b.url);
    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let _ = st.handoff.send(true);
    });
    ok(json!({"exiting": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_arguments_are_checked() {
        let pc = Path::new("/c/processor.yaml");
        let r = JobRequest {
            kind: "install-ocr".into(),
            variant: Some("cpu".into()),
            no_models: true,
            processor: true,
            ..JobRequest::default()
        };
        let (a, _) = job_args(&r, pc).unwrap();
        assert_eq!(
            a,
            vec![
                "install-ocr",
                "--variant",
                "cpu",
                "--no-models",
                "--processor"
            ]
        );
        let r = JobRequest {
            kind: "install-ocr".into(),
            variant: Some("cpu; rm -rf /".into()),
            ..JobRequest::default()
        };
        assert!(job_args(&r, pc).is_err());
        let r = JobRequest {
            kind: "install-ocr".into(),
            from: Some("/definitely/not/here".into()),
            ..JobRequest::default()
        };
        assert!(job_args(&r, pc).is_err());
        let r = JobRequest {
            kind: "ssl-generate".into(),
            hostname: Some("$(id)".into()),
            ..JobRequest::default()
        };
        assert!(job_args(&r, pc).is_err());
        let r = JobRequest {
            kind: "rm".into(),
            ..JobRequest::default()
        };
        assert!(job_args(&r, pc).is_err());
        let (a, _) = job_args(
            &JobRequest {
                kind: "processor-status".into(),
                ..JobRequest::default()
            },
            pc,
        )
        .unwrap();
        assert_eq!(
            a,
            vec!["processor", "status", "--config", "/c/processor.yaml"]
        );
    }

    #[test]
    fn a_first_config_takes_the_folder_and_a_free_port() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        assert!(write_first_config(&path, "lib").is_err());
        let lib = dir.path().join("lib");
        write_first_config(&path, &lib.display().to_string()).unwrap();
        let c = bunko_core::config::load_config(Some(&path)).unwrap();
        assert_eq!(c.storage.base_path, lib);
        assert!(lib.is_dir());
        assert!(FIRST_PORTS.contains(&c.server.port));
        assert!(c.admin.in_app);
        // An existing file is left alone.
        write_first_config(&path, "/elsewhere").unwrap();
        let again = bunko_core::config::load_config(Some(&path)).unwrap();
        assert_eq!(again.storage.base_path, lib);
    }

    /// The first screen's choice: simple and host make a library and go on in the
    /// wizard's next step with it; processor is refused before anything is written.
    #[test]
    fn the_purpose_reaches_the_wizard() {
        assert_eq!(Purpose::parse("simple"), Ok(Purpose::Simple));
        assert_eq!(Purpose::parse("host"), Ok(Purpose::Host));
        assert_eq!(Purpose::parse(""), Ok(Purpose::Host));
        assert!(Purpose::parse("processor").is_err());
        assert!(Purpose::parse("x").is_err());
        assert_eq!(
            wizard_page(Purpose::Simple),
            "/app/library/setup?purpose=simple"
        );
        let dir = tempfile::tempdir().unwrap();
        let gui = AppState::new(
            Role::Gui,
            "t".into(),
            bunko_control::http::LoginCodes::default(),
            dir.path().join("config.yaml"),
            Some(dir.path().join("processor.yaml")),
        );
        assert_eq!(
            wizard_link(&gui, Purpose::Host),
            "/app/api/instances/server/dashboard?page=setup&purpose=host"
        );
        // Through the sign-in link's `next`, one query value.
        assert_eq!(
            query_value("/app/library/setup?purpose=simple"),
            "/app/library/setup%3Fpurpose%3Dsimple"
        );
    }

    /// "Get started" with the processor: no config.yaml, no server.
    #[tokio::test]
    async fn a_processor_choice_makes_no_library() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let state = Arc::new(AppState::new(
            Role::Gui,
            "secret-token".into(),
            bunko_control::http::LoginCodes::default(),
            config.clone(),
            Some(dir.path().join("processor.yaml")),
        ));
        let req = Request::builder()
            .method("POST")
            .uri("/app/api/server/new")
            .header("host", "127.0.0.1:4567")
            .header("authorization", "Bearer secret-token")
            .header("content-type", "application/json")
            .header("origin", "http://127.0.0.1:4567")
            .body(Body::from(r#"{"purpose":"processor"}"#))
            .unwrap();
        let resp = super::super::router(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(!config.exists(), "no library config for a processor");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// The header offers only pages with something behind them.
    #[test]
    fn the_header_shows_only_what_exists() {
        let keys = |role, lib, proc_| -> Vec<&str> {
            nav_entries(role, lib, proc_)
                .into_iter()
                .map(|(k, _, _)| k)
                .collect()
        };
        // Nothing set up: the first screen and the pairing page stand alone.
        assert!(keys(Role::Gui, false, false).is_empty());
        assert_eq!(keys(Role::Gui, true, false), ["home"]);
        assert_eq!(keys(Role::Gui, false, true), ["home", "settings"]);
        assert_eq!(keys(Role::Gui, true, true), ["home", "settings"]);
        assert_eq!(keys(Role::Server, true, false), ["home", "dashboard"]);
        assert_eq!(
            keys(Role::Processor, false, true),
            ["home", "settings", "dashboard"]
        );
    }

    /// The port probe never touches an address other than loopback (binding one is
    /// what asks Windows Firewall), and it sees a port held on loopback, by a listener
    /// or by a bind alone.
    #[test]
    fn the_port_probe_stays_on_loopback() {
        assert!(PROBE_ADDRS.iter().all(std::net::IpAddr::is_loopback));
        assert_eq!(free_port(8080..8100, |_| false), Some(8080));
        assert_eq!(free_port(8080..8100, |p| p < 8083), Some(8083));
        assert_eq!(free_port(8080..8100, |_| true), None);
        // A listener on loopback: taken (only the held case is asserted: a free port
        // could be taken by another program meanwhile).
        let held = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        assert!(port_taken_here(port));
        assert_eq!(free_port(port..port + 1, port_taken_here), None);
    }

    #[test]
    fn logs_stay_in_their_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let logs = tmp.path().join("logs");
        std::fs::create_dir(&logs).unwrap();
        std::fs::write(logs.join("server.log"), "hi\n").unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "no\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), logs.join("link.log")).unwrap();
        let dirs = vec![("server", logs.clone())];
        assert!(resolve_log(&dirs, "server:server.log").is_ok());
        for bad in [
            "server:../secret.txt",
            "server:..",
            "processor:server.log",
            "server:link.log",
            "server.log",
            "server:/etc/passwd",
        ] {
            assert!(resolve_log(&dirs, bad).is_err(), "{bad}");
        }
    }
}
