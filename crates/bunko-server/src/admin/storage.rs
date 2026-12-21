//! The admin Storage panel's API (0.8 §11; M6): `/_admin/api/storage...`, admins
//! only. What the panel shows is `library.storage` of `/api/status` (also answered
//! here alone); its actions are Connect (one button, the flow chosen from where the
//! request comes from; a pasted redirect address for the paste flow), the account
//! choice, "Create it?", Disconnect (Wait / Export /
//! Discard), "This computer", Take over, "Keep this copy" / "Keep that copy" of a
//! blocked case merge, whether readers connect, the library folder field
//! (`/api/storage/folder`) and its folder browser (`/api/fs`, an admin on this machine
//! only). No answer ever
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

/// `GET /api/storage/folder[?path=…]`: the library folder field of "Use another
/// library…", as the setup wizard's ([`StorageControl::folder_field`]): what Bunko finds
/// at `path` for this admin (the Check's rules for where the admin is), or, without
/// one, whether this admin may browse, the folders it may name and the one library it
/// is offered.
pub(super) async fn folder(s: &AdminState, req: &ApiRequest) -> Response {
    let q = super::parse_qs(&req.query);
    let path = super::query_one(&q, "path");
    let c = control(s);
    let origin = origin(req);
    // One look at a time per client: a later one replaces one still waiting.
    let _turn = if path.is_some() {
        match c.looks.turn(&req.ctx.client_ip).await {
            Some(t) => Some(t),
            None => return ok(json!({"superseded": true})),
        }
    } else {
        None
    };
    let ocr_only = super::query_one(&q, "purpose").as_deref() == Some("simple");
    match blocking(move || c.folder_field(path.as_deref(), origin, ocr_only)).await {
        Ok(v) => ok(v),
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
/// connected. The wizard uses `/connect/preview` to check the source first.
pub(super) async fn connect(s: &AdminState, req: &ApiRequest, preview: bool) -> Response {
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let mut creq: ConnectRequest = match serde_json::from_value(Value::Object(body.clone())) {
        Ok(r) => r,
        Err(e) => return error(400, format!("Invalid connect request: {e}")),
    };
    tracing::info!(
        "admin: {} connects the library to {}",
        req.actor().unwrap_or_default(),
        creq.provider
    );
    creq.preview = preview;
    match control(s).connect(creq, origin(req), !preview) {
        Ok(st) => ok(st.as_json()),
        Err(e) => error(400, e),
    }
}

/// Save the library reviewed by the administrator, then restart once.
pub(super) async fn apply_preview(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(session) = body.get("session").and_then(Value::as_u64) else {
        return error(400, "A checked library is required.");
    };
    let c = control(s);
    // A tab closing during the drain must not interrupt a confirmed switch.
    match tokio::spawn(async move { c.apply_preview(session).await }).await {
        Ok(Ok(st)) => ok(st.as_json()),
        Ok(Err(e)) => error(409, e),
        Err(e) => error(500, e.to_string()),
    }
}

/// `GET /api/storage/connect`: the sign-in's state (the live code, the Check).
pub(super) fn connect_status(s: &AdminState) -> Response {
    ok(control(s).connector().status().as_json())
}

pub(super) fn connect_cancel(s: &AdminState, req: &ApiRequest) -> Response {
    let session = match req.json() {
        Ok(b) => b.get("session").and_then(Value::as_u64),
        Err(r) => return r,
    };
    let c = control(s);
    c.connector().cancel_session(session);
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

/// Finish the active connection without discarding its upload queue.
pub(super) async fn change_provider(s: &AdminState, req: &ApiRequest) -> Response {
    let expected = match req.json() {
        Ok(b) => b.get("store_id").and_then(Value::as_str).map(str::to_owned),
        Err(r) => return r,
    };
    let c = control(s);
    // Keep going if the browser is closed while waiting for the provider.
    match tokio::spawn(async move {
        let worker = c.clone();
        let result = blocking(move || worker.change_provider(expected.as_deref())).await;
        match result {
            Ok(Ok(pending)) => {
                let restarting = c.restart_pending() && c.restart_soon();
                ok(json!({"pending": pending, "restarting": restarting}))
            }
            Ok(Err(e)) => error(409, e),
            Err(r) => r,
        }
    })
    .await
    {
        Ok(r) => r,
        Err(e) => error(500, e.to_string()),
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

/// `POST /api/storage/lease/leave` `{instance_id}`: "Leave it to {name}". The
/// question about that Bunko is not asked again while it holds the library.
pub(super) async fn leave_lease(s: &AdminState, req: &ApiRequest) -> Response {
    let body = match req.json() {
        Ok(b) => b.clone(),
        Err(r) => return r,
    };
    // The id comes from another writer's marker (cleaned at parse): anything else is
    // not stored, nor logged.
    let Some(id) = body["instance_id"]
        .as_str()
        .filter(|i| !i.is_empty() && i.chars().count() <= 128 && !i.chars().any(char::is_control))
        .map(str::to_string)
    else {
        return error(400, "instance_id: the other Bunko's id");
    };
    tracing::info!(
        "admin: {} leaves the library to the other Bunko ({id})",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    match blocking(move || c.leave_lease_to(&id)).await {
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

/// `POST /api/storage/conflicts/{id}/dismiss` (`all`: every one): the report has been read
/// and goes, with the refused write it is about. One that waits for a choice between two
/// copies stays.
pub(super) async fn dismiss_conflict(s: &AdminState, req: &ApiRequest, id: &str) -> Response {
    let which = match id {
        "all" => None,
        id => match id.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => return error(400, "a conflict id is a number"),
        },
    };
    tracing::info!(
        "admin: {} dismisses storage conflict {id}",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    match blocking(move || c.dismiss_conflicts(which)).await {
        Ok(Ok(n)) => ok(json!({"success": true, "dismissed": n})),
        Ok(Err(e)) => error(409, e),
        Err(r) => r,
    }
}

/// `POST /api/storage/conflicts/{id}/retry`: a write the provider refused is sent again.
pub(super) async fn retry_conflict(s: &AdminState, req: &ApiRequest, id: &str) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return error(400, "a conflict id is a number");
    };
    tracing::info!(
        "admin: {} sends the write of storage conflict {id} again",
        req.actor().unwrap_or_default()
    );
    let c = control(s);
    match blocking(move || c.retry_conflict(id)).await {
        Ok(Ok(())) => ok(json!({"success": true})),
        Ok(Err(e)) => error(409, e),
        Err(r) => r,
    }
}

/// `PUT /api/storage/readers` `{serve_readers: bool, progress_user?: string|null,
/// admin_password?: string, admin_username?: string}`: whether readers connect to this
/// Bunko, and (bridge) whose progress files are the cloud root's. Read per request: no
/// restart. On conversion the admin's account takes the personal files. An
/// existing hosted library can still change its legacy cloud-root link.
///
/// Readers sign in with accounts, so turning them on needs an admin with a password:
/// - an admin with no password (the passwordless admin of a server that listens on
///   this computer only, `accounts::local`) sends `admin_password`, which becomes its
///   password (the password rules apply) before readers are served, in this one
///   request; it signs the account's sessions out, as every password change does
///   (`password_set: true`): the page signs in again with it;
/// - the desktop app's owner (`admin.in_app`), when no admin with a password exists,
///   sends `admin_password` too: the account `admin_username` (default `admin`) is made
///   with it (`admin_created`), and the network port opens (`web_admin`: where the
///   admin page is from now on, signed in with that account).
///
/// Without one the answer is 409 `{password_required: true}` and nothing changes; so it
/// is when the network port cannot be opened (another program holds it). Turning
/// readers on also ends the sign-ins of other admins without a password
/// (`super::opening`).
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
    let admin_username = match body.get("admin_username") {
        None | Some(Value::Null) => "admin".to_string(),
        Some(Value::String(u)) if u.trim().is_empty() => "admin".to_string(),
        Some(Value::String(u)) => u.trim().to_string(),
        Some(_) => return error(400, "admin_username: a string"),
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
    let password_required =
        |msg: String| super::json_response(409, &json!({"error": msg, "password_required": true}));
    // Who gets `admin_password` (None: nobody needs one).
    let mut password_for: Option<(String, bool)> = None; // (account, make it)
    if serve && req.ctx.identity.in_app {
        let db = s.db();
        let found = blocking(move || -> bunko_db::Result<(bool, Vec<String>)> {
            Ok((
                crate::accounts::local::admin_with_password(&db)?,
                crate::accounts::local::passwordless_admins(&db)?,
            ))
        })
        .await;
        let (has_admin, passwordless) = match found {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return super::internal("admin lookup", e),
            Err(r) => return r,
        };
        if !has_admin {
            password_for = Some(match passwordless.into_iter().next() {
                Some(name) => (name, false),
                None => (admin_username.clone(), true),
            });
        }
    } else if serve && let Some(actor) = req.actor() {
        let (db, name) = (s.db(), actor.clone());
        let passwordless = match blocking(move || db.passwordless_user(&name)).await {
            Ok(Ok(found)) => found.is_some(),
            Ok(Err(e)) => return super::internal("password check", e),
            Err(r) => return r,
        };
        if passwordless {
            password_for = Some((actor, false));
        }
    }
    let password = match (&password_for, admin_password) {
        (None, _) => None,
        (Some((name, make)), None) => {
            return password_required(if *make {
                "Readers sign in with accounts: the admin account needs a password first".into()
            } else {
                format!("{name} has no password: set one before readers connect")
            });
        }
        (Some((name, make)), Some(p)) => {
            if let Some(msg) = validate_password(&p) {
                return error(400, msg);
            }
            if *make && let Some(msg) = bunko_db::validate_username(name) {
                return error(400, format!("admin_username: {msg}"));
            }
            Some(p)
        }
    };
    // Readers of an install whose pages are the desktop app's: the network port opens
    // (bound first, so that a port another program holds changes nothing).
    let listener = if serve && s.core().app_interface() {
        match s.core().bind_network().await {
            Ok(l) => l,
            Err(e) => {
                let (host, port) = {
                    let c = s.core().config.read();
                    (c.server.host.clone(), c.server.port)
                };
                return error(
                    409,
                    format!(
                        "Bunko could not open its network port {host}:{port} for readers ({e}): free the port, or set another server.port in its config.yaml and restart Bunko"
                    ),
                );
            }
        }
    } else {
        None
    };
    // The admin router has already checked the role. A desktop owner has
    // no username until this request creates or activates the admin account.
    let converting = serve && !s.core().config.read().server.serve_readers;
    let mut personal = if converting {
        if progress_user.is_some() {
            return error(400, "Conversion uses the administrator’s own account.");
        }
        let account = if req.ctx.identity.in_app {
            password_for.as_ref().map(|(name, _)| name.clone())
        } else {
            req.actor()
        };
        let state = s.clone();
        match blocking(move || super::reading_data::prepare(&state, account)).await {
            Ok(Ok(plan)) => plan,
            Ok(Err(e)) => return error(409, e.to_string()),
            Err(r) => return r,
        }
    } else {
        None
    };
    let mut password_set = false;
    let mut admin_created = None;
    if let (Some((name, make)), Some(password)) = (password_for, password) {
        let (db, n) = (s.db(), name.clone());
        let done = blocking(move || {
            if make {
                db.create_user(
                    &n,
                    &password,
                    bunko_core::Role::Admin,
                    bunko_db::UserStatus::Active,
                    "",
                )
                .map(|_| true)
            } else {
                db.update_user_password(&n, &password)
            }
        })
        .await;
        match done {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return error(409, format!("no account {name:?}")),
            Ok(Err(e @ (bunko_db::DbError::Invalid(_) | bunko_db::DbError::Conflict(_)))) => {
                return error(409, e.to_string());
            }
            Ok(Err(e)) => return super::internal("setting the password", e),
            Err(r) => return r,
        }
        if make {
            tracing::info!(
                "admin: {} made the admin account {name} to let readers connect",
                req.actor().unwrap_or_default()
            );
            admin_created = Some(name);
        } else {
            tracing::info!("admin: {name} set a password to let readers connect");
            password_set = true;
        }
    }
    let state = s.clone();
    let owner = progress_user.clone();
    let saved = blocking(move || -> Result<(), Response> {
        let _lock = state.config_lock.lock();
        let core = state.core();
        if converting != (serve && !core.config.read().server.serve_readers) {
            return Err(error(
                409,
                "The library mode changed. Review your setup again.",
            ));
        }
        // Verify the incoming files first. Wait until the configuration is
        // saved before replacing a conflicting folder or removing originals.
        if let Some(plan) = &mut personal {
            plan.publish(&state)
                .map_err(|e| error(409, e.to_string()))?;
        }
        let mut next = core.config.read().clone();
        next.server.serve_readers = serve;
        next.storage.library.progress_user = owner.clone();
        if let Some(path) = core.config_path.as_deref() {
            bunko_core::config::save_config(&next, Some(path))
                .map_err(|e| super::internal("saving the config", e))?;
        }
        if let Some(personal) = personal
            && let Err(e) = personal.finish(&state)
        {
            core.save_config()
                .map_err(|err| super::internal("restoring the previous config", err))?;
            return Err(error(409, e.to_string()));
        }
        let mut c = core.config.write();
        c.server.serve_readers = serve;
        c.storage.library.progress_user = owner;
        Ok(())
    })
    .await;
    if let Err(r) = saved.and_then(|v| v) {
        return r;
    }
    // Readers let others in: admins still without a password are signed out now.
    if serve
        && !req.ctx.identity.in_app
        && let Err(r) = super::opening(s, req, "Letting readers connect").await
    {
        return r;
    }
    let web_admin = if serve && s.core().app_interface() {
        s.core().open_network(listener);
        let c = s.core().config.read();
        tracing::info!(
            "readers connect now: the network port {}:{} is open, and the admin page is the network port's",
            c.server.host,
            c.server.port
        );
        Some(format!("{}{}", web_address(&c), c.admin.path))
    } else {
        None
    };
    ok(json!({
        "serve_readers": serve,
        "progress_user": progress_user,
        "password_set": password_set,
        "admin_created": admin_created,
        "web_admin": web_admin,
    }))
}

/// This server's address on this computer (`server.host` 0.0.0.0 / :: as localhost, an
/// IPv6 address in brackets).
pub fn web_address(c: &bunko_core::Config) -> String {
    let scheme = if c.ssl.enabled { "https" } else { "http" };
    let host = match c.server.host.trim() {
        "0.0.0.0" | "::" | "[::]" | "" => "localhost".to_string(),
        h if h.contains(':') && !h.starts_with('[') => format!("[{h}]"),
        h => h.to_string(),
    };
    format!("{scheme}://{host}:{}", c.server.port)
}

// A local web admin can change the listener after enabling readers. Keep
// custom interfaces, command-line overrides and desktop handoff intact.
pub(super) fn network_options(s: &AdminState, req: &ApiRequest) -> Value {
    let cfg = s.core().config.read();
    let host = cfg.server.host.as_str();
    let locked = crate::accounts::local::listen_pinned_by();
    let editable = req.this_machine
        && !req.ctx.identity.in_app
        && cfg.server.serve_readers
        && locked.is_none()
        && matches!(host, "127.0.0.1" | "0.0.0.0");
    json!({"editable": editable, "locked_by": locked, "local": crate::accounts::local::loopback_host(host)})
}

pub(super) async fn network(s: &AdminState, req: &ApiRequest) -> Response {
    if !req.this_machine || req.ctx.identity.in_app {
        return error(
            403,
            "Open Settings in a browser on the server computer to change network access.",
        );
    }
    let body = match req.json() {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(allow) = body.get("allow_network").and_then(Value::as_bool) else {
        return error(400, "Choose whether other devices can connect.");
    };
    if network_options(s, req)["editable"] != true {
        return error(
            409,
            "You can change the address here only for a hosted library using the default network settings.",
        );
    }
    if allow && let Err(r) = super::opening(s, req, "Network access").await {
        return r;
    }
    let target = if allow { "0.0.0.0" } else { "127.0.0.1" };
    {
        let _lock = s.config_lock.lock();
        let mut cfg = s.core().config.write();
        if !cfg.server.serve_readers || !matches!(cfg.server.host.as_str(), "127.0.0.1" | "0.0.0.0")
        {
            return error(409, "Hosting settings changed. Refresh the page.");
        }
        if cfg.server.host == target {
            return ok(json!({"changed":false,"restarting":false}));
        }
        let mut next = cfg.clone();
        next.server.host = target.into();
        if let Some(path) = s.core().config_path.as_deref()
            && let Err(e) = bunko_core::config::save_config(&next, Some(path))
        {
            return super::internal("saving the network setting", e);
        }
        *cfg = next;
    }
    let restarting = control(s).restart_soon();
    ok(json!({"changed":true,"restarting":restarting}))
}
