//! "This server" (`/_admin/api/machine/*`, new in 0.7): the machine the server runs on.
//! Its OCR backend (the preference, install with progress, reinstall, removal), its
//! engines and models, the doctor and the server log, through the binary's
//! [`crate::machine::Machine`]. Admin only, behind the panel's CSRF check like every
//! other write. Installs come from the signed release (or the folder shipped next to
//! the program); a page never names a folder or a file to install from.

use super::{AdminState, ApiRequest, blocking, error, ok, parse_qs, query_one, save_config};
use crate::machine::Machine;
use axum::response::Response;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Between two starts of the same long-running action.
const COOLDOWN: Duration = Duration::from_secs(3);

/// The backends a page may choose (`skip` is "OCR on this machine" off).
pub const CHOOSABLE_BACKENDS: [&str; 5] = ["auto", "cpu", "cuda", "rocm", "vulkan"];

fn machine(s: &AdminState) -> Result<Arc<dyn Machine>, Response> {
    s.deps
        .machine
        .clone()
        .ok_or_else(|| error(404, "This server's machine settings are not available here"))
}

/// One start of `action` per [`COOLDOWN`].
fn cooldown(s: &AdminState, action: &'static str) -> Result<(), Response> {
    let mut last = s.machine_actions.lock();
    let now = Instant::now();
    if let Some(t) = last.get(action)
        && now.duration_since(*t) < COOLDOWN
    {
        return Err(error(429, "Too soon: wait a few seconds and try again"));
    }
    last.insert(action, now);
    Ok(())
}

fn result(r: Result<Value, String>) -> Response {
    match r {
        Ok(v) => ok(v),
        Err(e) => error(409, e),
    }
}

fn can_pair(req: &ApiRequest) -> bool {
    req.this_machine || req.ctx.identity.in_app
}

pub(super) async fn processor(s: &AdminState, req: &ApiRequest, finish: bool) -> Response {
    if !can_pair(req) {
        return error(403, "Open setup on this computer to pair a processor");
    }
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let mut data = match req.json() {
        Ok(d) => d.clone(),
        Err(r) => return r,
    };
    data.retain(|k, _| {
        matches!(
            k.as_str(),
            "url" | "username" | "password" | "tls_verify" | "overwrite"
        )
    });
    let form = Value::Object(data);
    static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let guard = if finish {
        match PAIRING.try_lock() {
            Ok(g) => Some(g),
            Err(_) => return error(409, "Processor setup is already in progress"),
        }
    } else {
        None
    };
    match blocking(move || {
        let _guard = guard;
        if finish {
            m.add_processor(&form)
        } else {
            m.processor_test(&form)
        }
    })
    .await
    {
        Ok(r) => result(r),
        Err(r) => r,
    }
}

pub(super) async fn overview(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let (local, backend) = {
        let c = s.core().config.read();
        (c.ocr.local_processing, c.ocr.backend.clone())
    };
    match blocking(move || m.overview()).await {
        Ok(mut v) => {
            if let Value::Object(o) = &mut v {
                o.insert("can_pair_processor".into(), json!(can_pair(req)));
                o.insert(
                    "config".into(),
                    json!({"local_processing": local, "backend": backend}),
                );
            }
            ok(v)
        }
        Err(r) => r,
    }
}

/// `PUT /api/machine/ocr {local_processing?, backend?}`: OCR on this machine, and the
/// backend it prefers (auto, cpu, cuda, rocm). Saved, then applied: the install starts
/// when something is missing, and a backend switch restarts this server's OCR (never
/// the server: its OCR runs in a worker process that reads the backend at its start).
pub(super) async fn ocr(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let data = match req.json() {
        Ok(d) => d.clone(),
        Err(r) => return r,
    };
    let local = match data.get("local_processing") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return error(400, "local_processing must be true or false"),
    };
    let backend = match data.get("backend") {
        None | Some(Value::Null) => None,
        Some(Value::String(b)) if CHOOSABLE_BACKENDS.contains(&b.as_str()) => Some(b.clone()),
        Some(_) => return error(400, "backend must be auto, cpu, cuda or rocm"),
    };
    if local.is_none() && backend.is_none() {
        return error(400, "Nothing to change");
    }
    if let Err(r) = cooldown(s, "ocr") {
        return r;
    }
    let s2 = s.clone();
    let actor = req.actor().unwrap_or_default();
    blocking(move || {
        if backend.is_some()
            && let Some(why) = m.backend_locked()
        {
            return error(409, why);
        }
        if local.is_some() && std::env::var_os("MOKURO_OCR_LOCAL_PROCESSING").is_some() {
            return error(409, "OCR on this machine is set by MOKURO_OCR_LOCAL_PROCESSING");
        }
        let (snapshot, local_changed, backend_changed) = {
            let _guard = s2.config_lock.lock();
            let (lc, bc) = {
                let mut cfg = s2.core().config.write();
                let lc = local.is_some_and(|v| v != cfg.ocr.local_processing);
                let bc = backend.as_ref().is_some_and(|b| *b != cfg.ocr.backend);
                if let Some(v) = local {
                    cfg.ocr.local_processing = v;
                }
                if let Some(b) = &backend {
                    cfg.ocr.backend = b.clone();
                }
                (lc, bc)
            };
            if let Err(r) = save_config(&s2) {
                return r;
            }
            (s2.core().config.read().clone(), lc, bc)
        };
        tracing::info!(
            "admin '{actor}': OCR on this machine {}, backend {}",
            snapshot.ocr.local_processing,
            snapshot.ocr.backend
        );
        let mut outcome = json!({"installing": false, "restarting": false, "message": ""});
        if local_changed {
            outcome = s2.ocr().apply(&snapshot).unwrap_or(outcome);
        }
        if backend_changed && snapshot.ocr.local_processing {
            outcome = m.ocr_changed(&snapshot, true, false);
        }
        ok(json!({
            "success": true,
            "config": {"local_processing": snapshot.ocr.local_processing, "backend": snapshot.ocr.backend},
            "result": outcome,
        }))
    })
    .await
    .unwrap_or_else(|r| r)
}

/// `POST /api/machine/install {reinstall?}`: install (or retry) now.
pub(super) async fn install(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let reinstall = match req.json() {
        Ok(d) => d.get("reinstall").and_then(Value::as_bool).unwrap_or(false),
        Err(r) => return r,
    };
    if let Err(r) = cooldown(s, "install") {
        return r;
    }
    if let Some(a) = req.actor() {
        tracing::info!(
            "admin '{a}': {} the OCR backend",
            if reinstall { "reinstall" } else { "install" }
        );
    }
    blocking(move || result(m.install(reinstall)))
        .await
        .unwrap_or_else(|r| r)
}

/// `GET /api/machine/install`: where this machine's OCR install stands, part by part
/// (what the setup's Done page follows once setup is over).
pub(super) async fn install_status(s: &AdminState) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    blocking(move || ok(m.install_status()))
        .await
        .unwrap_or_else(|r| r)
}

/// `GET` / `PUT {on}` `/api/machine/autostart`: the desktop tray's "Start at login",
/// from the desktop app's own pages only (the setup's Done page): a page on the
/// network port, a terminal server's or a browser elsewhere is answered 404, as the
/// login item is the desktop user's. `{available, on}`.
pub(super) async fn autostart(s: &AdminState, req: &ApiRequest) -> Response {
    if !req.ctx.identity.in_app {
        return error(404, "Start at login is set in the desktop app");
    }
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let set = if req.method == http::Method::PUT {
        match req.json() {
            Ok(d) => match d.get("on").and_then(Value::as_bool) {
                Some(b) => Some(b),
                None => return error(400, "on: true or false"),
            },
            Err(r) => return r,
        }
    } else {
        None
    };
    if let Some(on) = set {
        tracing::info!(
            "the desktop app: start at login {}",
            if on { "on" } else { "off" }
        );
    }
    blocking(move || match m.autostart(set) {
        // `on`: this program starts at sign-in; `other`: another copy of Bunko does.
        Ok(Some(a)) => {
            ok(json!({"available": true, "on": a.on && a.ours, "other": a.on && !a.ours}))
        }
        Ok(None) => ok(json!({"available": false, "on": false, "other": false})),
        Err(e) => error(409, e),
    })
    .await
    .unwrap_or_else(|r| r)
}

/// `POST /api/machine/remove`: this machine runs no OCR any more, then its installed
/// packs go. OCR on this machine is turned off first, saved and applied as its toggle
/// does (`ocr.local_processing: false`: what it was reading goes back to the queue, its
/// engine shuts down, and nothing installs a pack again while it is off), and the
/// removal waits for it to have stopped. Answers the machine's `{removed, failed,
/// freed, message}` plus `local_turned_off`, `returned` (volumes back in the queue)
/// and `config`.
pub(super) async fn remove(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = cooldown(s, "remove") {
        return r;
    }
    let s2 = s.clone();
    let actor = req.actor().unwrap_or_default();
    blocking(move || {
        // Refused before anything changes (an install would put a pack back).
        if let Some(why) = m.remove_refused() {
            return error(409, why);
        }
        let on = s2.core().config.read().ocr.local_processing;
        if on && std::env::var_os("MOKURO_OCR_LOCAL_PROCESSING").is_some() {
            return error(
                409,
                "OCR on this machine is set by MOKURO_OCR_LOCAL_PROCESSING: set it to false to remove the OCR backend",
            );
        }
        let mut returned = 0;
        if on {
            let snapshot = {
                let _guard = s2.config_lock.lock();
                s2.core().config.write().ocr.local_processing = false;
                if let Err(r) = save_config(&s2) {
                    return r;
                }
                s2.core().config.read().clone()
            };
            tracing::info!(
                "admin '{actor}': OCR on this machine off, to remove its OCR backend"
            );
            if let Some(v) = s2.ocr().apply(&snapshot) {
                returned = v.get("returned").and_then(Value::as_u64).unwrap_or(0);
            }
        }
        // Its processor has stopped (engine freed, scratch swept) before its files go.
        s2.ocr().wait_local_stopped();
        tracing::info!("admin '{actor}': remove the OCR backend");
        let config = {
            let c = s2.core().config.read();
            json!({"local_processing": c.ocr.local_processing, "backend": c.ocr.backend})
        };
        match m.remove() {
            Ok(mut v) => {
                if let Value::Object(o) = &mut v {
                    o.insert("local_turned_off".into(), json!(on));
                    o.insert("returned".into(), json!(returned));
                    o.insert("config".into(), config);
                }
                ok(v)
            }
            Err(e) if on => error(
                409,
                format!("OCR on this machine is off now, but its OCR backend was not removed: {e}"),
            ),
            Err(e) => error(409, e),
        }
    })
    .await
    .unwrap_or_else(|r| r)
}

/// `POST /api/machine/jobs {kind, engine?}`: doctor, models-download, models-verify.
pub(super) async fn start_job(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let data = match req.json() {
        Ok(d) => d.clone(),
        Err(r) => return r,
    };
    let Some(kind) = data.get("kind").and_then(Value::as_str).map(str::to_string) else {
        return error(400, "kind is required");
    };
    let engine = data
        .get("engine")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .map(str::to_string);
    if let Err(r) = cooldown(s, "job") {
        return r;
    }
    blocking(move || result(m.start_job(&kind, engine.as_deref())))
        .await
        .unwrap_or_else(|r| r)
}

/// `GET /api/machine/jobs/{id}?from=N`.
pub(super) async fn job(s: &AdminState, req: &ApiRequest, id: &str) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let Ok(id) = id.parse::<u64>() else {
        return error(404, "No such job");
    };
    let from = query_one(&parse_qs(&req.query), "from")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    match blocking(move || m.job(id, from)).await {
        Ok(Some(v)) => ok(v),
        Ok(None) => error(404, "No such job"),
        Err(r) => r,
    }
}

/// `GET /api/machine/logs?lines=N` (at most 2000).
pub(super) async fn logs(s: &AdminState, req: &ApiRequest) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let lines = query_one(&parse_qs(&req.query), "lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    blocking(move || ok(m.logs(lines)))
        .await
        .unwrap_or_else(|r| r)
}

pub(super) async fn utilization(s: &AdminState) -> Response {
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    blocking(move || ok(m.utilization()))
        .await
        .unwrap_or_else(|r| r)
}

pub(super) async fn open_library(s: &AdminState, req: &ApiRequest) -> Response {
    if !req.ctx.identity.in_app {
        return error(404, "Open the folder from the desktop app");
    }
    let m = match machine(s) {
        Ok(m) => m,
        Err(r) => return r,
    };
    blocking(move || match m.open_library() {
        Ok(()) => ok(json!({})),
        Err(e) => error(409, e),
    })
    .await
    .unwrap_or_else(|r| r)
}
