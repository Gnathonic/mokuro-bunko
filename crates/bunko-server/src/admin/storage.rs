//! The admin Storage panel's API (0.8 §11; M6): `/_admin/api/storage...`, admins
//! only. What the panel shows is `library.storage` of `/api/status` (also answered
//! here alone); its actions are Connect (one button, the flow chosen from where the
//! request comes from; a pasted redirect address for the paste flow), the account
//! choice, "Create it?", Disconnect (Wait / Export /
//! Discard), "This computer", Take over, "Keep this copy" / "Keep that copy" of a
//! blocked case merge, whether readers connect, and Browse… for a library folder
//! (`/api/fs`, an admin on this machine only). No answer ever
//! carries a token, password or session blob.

use super::{AdminState, ApiRequest, blocking, error, ok};
use crate::storage::StorageControl;
use crate::storage::connect::{ConnectRequest, RequestOrigin};
use crate::storage::disconnect::DisconnectMode;
use axum::response::Response;
use bunko_db::validate_password;
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn control(s: &AdminState) -> Arc<StorageControl> {
    s.storage_control.clone()
}

/// The request comes from this machine: a loopback peer, and a loopback client address
/// when proxy headers name another one.
fn loopback(req: &ApiRequest) -> bool {
    req.ctx.peer.is_loopback()
        && (req.ctx.client_ip == req.ctx.peer.to_string()
            || crate::http::client_ip::is_loopback(&req.ctx.client_ip))
}

fn origin(req: &ApiRequest) -> RequestOrigin {
    RequestOrigin::of(loopback(req), req.user_agent.as_deref()).on_this_machine(req.this_machine)
}

/// `GET /api/fs?path=…`: Browse… for the library folder, the subfolders of a folder on
/// this machine. An admin in a browser on this machine only: 403 for one elsewhere (or
/// forwarded by a proxy, or on a page naming another host), as the folder path is then
/// typed (it would show them what is on the server's disk).
pub(super) async fn fs(req: &ApiRequest) -> Response {
    if !req.this_machine {
        return error(403, crate::fs_browse::REMOTE_REFUSAL);
    }
    let q = super::parse_qs(&req.query);
    let dir = match crate::fs_browse::requested_over_http(super::query_one(&q, "path").as_deref()) {
        Ok(p) => p,
        Err(e) => return error(400, e),
    };
    match blocking(move || crate::fs_browse::list_dir(&dir, &[])).await {
        Ok(Ok(v)) => ok(v),
        Ok(Err(e)) => error(400, e),
        Err(r) => r,
    }
}

/// `GET /api/storage`: the `library.storage` block.
pub(super) async fn get(s: &AdminState) -> Response {
    let c = control(s);
    match blocking(move || c.status_json()).await {
        Ok(v) => ok(v),
        Err(r) => r,
    }
}

/// `POST /api/storage/connect` `{provider, reader?, folder?, flow?, webdav?, mega?,
/// use_this_account?}`: start a sign-in; the server restarts onto the library once it
/// connected.
pub(super) async fn connect(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let creq: ConnectRequest = match serde_json::from_value(Value::Object(body.clone())) {
        Ok(r) => r,
        Err(e) => return error(400, format!("Invalid connect request: {e}")),
    };
    tracing::info!(
        "admin: {} connects the library to {}",
        req.actor().unwrap_or_default(),
        creq.provider
    );
    match control(s).connect(creq, origin(req), true) {
        Ok(st) => ok(st.as_json()),
        Err(e) => error(400, e),
    }
}

/// `GET /api/storage/connect`: the sign-in's state (the live code, the Check).
pub(super) fn connect_status(s: &AdminState) -> Response {
    ok(control(s).connector().status().as_json())
}

pub(super) fn connect_cancel(s: &AdminState) -> Response {
    let c = control(s);
    c.connector().cancel();
    ok(c.connector().status().as_json())
}

/// `POST /api/storage/connect/account` `{use_this_account: bool}`.
pub(super) async fn connect_account(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let yes = body
        .get("use_this_account")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match control(s).decide_account(yes, true).await {
        Ok(st) => ok(st.as_json()),
        Err(e) => error(400, e),
    }
}

/// `POST /api/storage/connect/paste` `{url}`: the address the browser ended on after a
/// `paste` sign-in (never logged). 400 when it is not this sign-in's redirect.
pub(super) async fn connect_paste(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(url) = body.get("url").and_then(Value::as_str) else {
        return error(400, "url (the address the browser ended on) is required");
    };
    match control(s).connector().paste(url.to_string()).await {
        Ok(st) => ok(st.as_json()),
        Err(e) => error(400, e),
    }
}

/// `POST /api/storage/connect/create`: "Create it?" on the Check step.
pub(super) async fn connect_create(s: &AdminState) -> Response {
    match control(s).connector().create_folder().await {
        Ok(check) => ok(json!({"check": check})),
        Err(e) => error(400, e),
    }
}

/// `POST /api/storage/disconnect` `{mode: wait|export|discard, wait_s?, folder?}`.
/// 409 with `owed` when results are still owed and the mode is `wait`.
pub(super) async fn disconnect(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => Value::Object(b.clone()),
        Err(r) => return r,
    };
    let mode = match DisconnectMode::from_json(&body) {
        Ok(m) => m,
        Err(e) => return error(400, e),
    };
    tracing::info!(
        "admin: {} disconnects the library ({mode:?})",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    let c2 = c.clone();
    match blocking(move || c2.disconnect(&mode)).await {
        Ok(Ok(report)) => {
            let restarting = c.restart_soon();
            ok(json!({"report": report, "restarting": restarting}))
        }
        Ok(Err(e @ crate::storage::disconnect::DisconnectError::Owed(_))) => {
            super::json_response(409, &e.as_json())
        }
        Ok(Err(e)) => super::json_response(500, &e.as_json()),
        Err(r) => r,
    }
}

/// `POST /api/storage/local`: keep the library on this disk.
pub(super) async fn local(s: &AdminState) -> Response {
    let c = control(s);
    let c2 = c.clone();
    match blocking(move || c2.use_local()).await {
        Ok(Ok(())) => {
            let restarting = c.restart_pending() && c.restart_soon();
            ok(json!({"backend": "local", "restarting": restarting}))
        }
        Ok(Err(e)) => error(409, e),
        Err(r) => r,
    }
}

/// `POST /api/storage/lease/take-over`.
pub(super) async fn take_over(s: &AdminState, req: &ApiRequest) -> Response {
    tracing::warn!(
        "admin: {} takes the library lease over",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    match blocking(move || c.take_over()).await {
        Ok(Ok(())) => ok(json!({"success": true})),
        Ok(Err(e)) => error(409, e),
        Err(r) => r,
    }
}

/// `POST /api/storage/conflicts/{id}/resolve` `{choice: "this"|"that"}`: "Keep this
/// copy" / "Keep that copy" of a `case-merge-blocked` conflict (§5.9). The other copy
/// goes to the provider trash; the merge then finishes by itself.
pub(super) async fn resolve_conflict(s: &AdminState, req: &ApiRequest, id: &str) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return error(400, "a conflict id is a number");
    };
    let body = match req.json() {
        Ok(b) => b.clone(),
        Err(r) => return r,
    };
    let Some(choice) = body
        .get("choice")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return error(400, "choice (\"this\" or \"that\") is required");
    };
    tracing::info!(
        "admin: {} resolves storage conflict {id} (keep {choice})",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    match blocking(move || c.resolve_conflict(id, &choice)).await {
        Ok(Ok(group)) => ok(json!({"success": true, "merge": group})),
        Ok(Err(e)) => error(409, e),
        Err(r) => r,
    }
}

/// `PUT /api/storage/readers` `{serve_readers: bool, progress_user?: string|null,
/// admin_password?: string}`: whether readers connect to this Bunko, and (bridge) whose
/// progress files are the cloud root's. Read per request: no restart.
///
/// An admin with no password (the passwordless admin of a server that listens on this
/// computer only, `accounts::local`) cannot turn readers on: it sends `admin_password`,
/// which becomes its password (the password rules apply) before readers are served, in
/// this one request. Without one the answer is 409 `{password_required: true}` and
/// nothing changes. Setting the password signs the account's sessions out, as every
/// password change does (`password_set: true`): the page signs in again with it.
pub(super) async fn readers(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b.clone(),
        Err(r) => return r,
    };
    let Some(serve) = body.get("serve_readers").and_then(Value::as_bool) else {
        return error(400, "serve_readers (true or false) is required");
    };
    let admin_password = match body.get("admin_password") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p.is_empty() => None,
        Some(Value::String(p)) => Some(p.clone()),
        Some(_) => return error(400, "admin_password: a string"),
    };
    let progress_user = match body.get("progress_user") {
        None | Some(Value::Null) => None,
        Some(Value::String(u)) if u.trim().is_empty() => None,
        Some(Value::String(u)) => Some(u.trim().to_string()),
        Some(_) => return error(400, "progress_user: a username or null"),
    };
    if let Some(u) = &progress_user {
        let (db, name) = (s.db(), u.clone());
        match blocking(move || db.get_user(&name)).await {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => return error(400, format!("progress_user: no user {u:?}")),
            Ok(Err(e)) => return super::internal("user lookup", e),
            Err(r) => return r,
        }
    }
    let mut password_set = false;
    if serve && let Some(actor) = req.actor() {
        let (db, name) = (s.db(), actor.clone());
        let passwordless = match blocking(move || db.passwordless_user(&name)).await {
            Ok(Ok(found)) => found.is_some(),
            Ok(Err(e)) => return super::internal("password check", e),
            Err(r) => return r,
        };
        if passwordless {
            let Some(password) = admin_password else {
                return super::json_response(
                    409,
                    &json!({
                        "error": format!(
                            "{actor} has no password: set one before readers connect"
                        ),
                        "password_required": true,
                    }),
                );
            };
            if let Some(msg) = validate_password(&password) {
                return error(400, msg);
            }
            let (db, name) = (s.db(), actor.clone());
            match blocking(move || db.update_user_password(&name, &password)).await {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => return error(409, format!("no account {actor:?}")),
                Ok(Err(bunko_db::DbError::Invalid(msg))) => return error(400, msg),
                Ok(Err(e)) => return super::internal("setting the password", e),
                Err(r) => return r,
            }
            tracing::info!("admin: {actor} set a password to let readers connect");
            password_set = true;
        }
    }
    let _lock = s.config_lock.lock();
    {
        let mut c = s.core().config.write();
        c.server.serve_readers = serve;
        c.storage.library.progress_user = progress_user.clone();
    }
    if let Err(e) = s.core().save_config() {
        return super::internal("saving the config", e);
    }
    ok(json!({
        "serve_readers": serve,
        "progress_user": progress_user,
        "password_set": password_set,
    }))
}
