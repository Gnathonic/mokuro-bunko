//! Self-service registration (0.5.2 `registration/api.py`, spec db-auth-admin §16).
//!
//! register.js routes a 400's `error` to a form field by case-insensitive substring
//! (`invite`, `username`, `password`), so every message keeps 0.5.2's wording. The mode
//! and default role are read from the live config on every request.
//!
//! Without an invite anyone can make an account, and an account's row stays: the server
//! makes only so many ([`crate::http::limiter::SignupLimiter`]), and with approval no
//! more while [`PENDING_MAX`] wait for it.

use super::AccountsDeps;
use super::setup::limit_key;
use super::util::{
    Client, JsonBody, blocking, body_stalled, db_failed, json_error, json_response,
    options_response, parse_object, read_body, serve_page_json_errors,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use bunko_db::pyfmt::strip;
use bunko_db::{
    DbError, INVALID_INVITE_MESSAGE, UserStatus, normalize_role, validate_password,
    validate_username,
};
use http::{HeaderMap, HeaderValue, header};
use serde_json::{Value, json};

/// Accounts that may wait for approval at once.
const PENDING_MAX: u64 = 100;

pub fn routes() -> Router<AccountsDeps> {
    Router::new()
        .route(
            "/api/register",
            get(info)
                .post(register)
                .options(preflight)
                .fallback(method_not_allowed),
        )
        .route(
            "/api/register/config",
            get(info).options(preflight).fallback(method_not_allowed),
        )
        .route("/register", get(index).options(preflight))
        .route("/register/", get(index).options(preflight))
        .route("/register/{*file}", get(file))
}

async fn method_not_allowed() -> Response {
    json_error(405, "Method not allowed")
}

async fn preflight() -> Response {
    options_response("GET, POST, OPTIONS")
}

async fn index() -> Response {
    serve_page_json_errors("registration", "register.html", "File not found", None)
}

async fn file(Path(file): Path<String>) -> Response {
    serve_page_json_errors("registration", &file, "File not found", None)
}

/// `GET /api/register` and `/api/register/config` (§16.1).
async fn info(State(d): State<AccountsDeps>) -> Response {
    let mode = d.core.config.read().registration.mode.clone();
    let mut body = json!({ "mode": mode, "enabled": mode != "disabled" });
    if mode == "invite" {
        body["requires_invite"] = Value::Bool(true);
    }
    json_response(200, body)
}

/// Python `str(data.get("invite_code", ""))`: a JSON null is the string `None`.
fn invite_code_text(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.into(),
        Some(other) => other.to_string(),
    }
}

fn created(message: &str, username: &str, status: &str) -> Response {
    json_response(
        201,
        json!({ "success": true, "message": message, "username": username, "status": status }),
    )
}

/// 429: no more accounts for now; the next one in `retry` seconds.
fn too_many(retry: u64) -> Response {
    let wait = match retry.div_ceil(60) {
        1 => "a minute".to_string(),
        n => format!("{n} minutes"),
    };
    let mut resp = json_error(
        429,
        &format!("Too many new accounts right now. Try again in {wait}."),
    );
    if let Ok(v) = HeaderValue::from_str(&retry.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

/// 429: [`PENDING_MAX`] accounts wait already. It stays so until the owner acts, so the
/// log says it, once until there is room again.
fn queue_full(core: &crate::core::Core) -> Response {
    if core.signup_limiter.queue_filled(true) {
        tracing::warn!(
            "Nobody can sign up: {PENDING_MAX} or more accounts wait for approval. \
             Approve or delete waiting accounts in the admin panel (Accounts), or set \
             registration.mode to invite meanwhile"
        );
    }
    json_error(
        429,
        "Too many accounts are waiting for approval. Try again later.",
    )
}

/// `POST /api/register` (§16.2).
async fn register(
    State(d): State<AccountsDeps>,
    client: Client,
    headers: HeaderMap,
    body: Body,
) -> Response {
    // Asked before the mode is read: setup saves the owner's mode, then makes the admin.
    let setup_owed = match super::setup::needs_setup(&d).await {
        Ok(owed) => owed,
        Err(resp) => return resp,
    };
    let (mode, default_role) = {
        let c = d.core.config.read();
        (
            c.registration.mode.clone(),
            c.registration.default_role.clone(),
        )
    };
    if mode == "disabled" {
        return json_error(403, "Registration is disabled");
    }
    if setup_owed {
        return json_error(403, "Finish setting up this server first");
    }
    let data = match read_body(&headers, body).await {
        JsonBody::TooLarge => return json_error(413, "Request body too large"),
        JsonBody::Stalled => return body_stalled(),
        JsonBody::Empty => return json_error(400, "Invalid JSON body"),
        // A non-object body (a 500 in 0.5.2) is refused like bad JSON.
        JsonBody::Bytes(b) => match parse_object(&b) {
            Some(m) => m,
            None => return json_error(400, "Invalid JSON body"),
        },
    };
    // A non-string username/password (a 500 in 0.5.2) validates as missing.
    let username = strip(data.get("username").and_then(Value::as_str).unwrap_or("")).to_string();
    if let Some(msg) = validate_username(&username) {
        return json_error(400, msg);
    }
    let password = data
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(msg) = validate_password(&password) {
        return json_error(400, msg);
    }
    let invite_code = match mode.as_str() {
        "self" | "approval" => None,
        "invite" => {
            let code = invite_code_text(data.get("invite_code"));
            if code.is_empty() {
                return json_error(400, "Invite code is required");
            }
            Some(code)
        }
        _ => return json_error(500, "Invalid registration mode"),
    };
    let default_role = match normalize_role(&default_role) {
        Ok(r) => r,
        Err(e) => return json_error(400, &e.to_string()),
    };

    let db = d.db.clone();
    let core = d.core.clone();
    let address = limit_key(&client);
    let approval = mode == "approval";
    let outcome = blocking(move || -> bunko_db::Result<Result<(), Response>> {
        // 0.5.2's order of refusals: a bad invite, then a taken name. Both are checked
        // again inside the transaction that creates the account.
        if let Some(code) = &invite_code
            && db.validate_invite(code)?.is_none()
        {
            return Ok(Err(json_error(400, INVALID_INVITE_MESSAGE)));
        }
        if db.username_taken(&username)? {
            return Ok(Err(json_error(409, "Username already exists")));
        }
        // An invite is a bound of its own: one code, one account.
        if invite_code.is_none() {
            // Asked here so that a full queue costs no password hash; what holds is the
            // count in the transaction that creates the account.
            if approval {
                if db.count_users(Some(UserStatus::Pending))? >= PENDING_MAX {
                    return Ok(Err(queue_full(&core)));
                }
                core.signup_limiter.queue_filled(false);
            }
            if let Err(retry) = core.signup_limiter.take(&address) {
                return Ok(Err(too_many(retry)));
            }
        }
        // With an invite: the account and the invite's consumption are one transaction,
        // so of N parallel registrations with one code exactly one gets an account.
        let created = match &invite_code {
            Some(code) => db
                .create_user_with_invite(&username, &password, code, UserStatus::Active, "")
                .map(|(id, _)| Some(id)),
            None if approval => {
                db.create_waiting_user(&username, &password, default_role, PENDING_MAX)
            }
            None => db
                .create_user(&username, &password, default_role, UserStatus::Active, "")
                .map(Some),
        };
        if invite_code.is_none() && !matches!(created, Ok(Some(_))) {
            core.signup_limiter.give_back(&address);
        }
        match created {
            Ok(Some(_)) => Ok(Ok(())),
            Ok(None) => Ok(Err(queue_full(&core))),
            Err(DbError::Invalid(msg) | DbError::Conflict(msg)) => Ok(Err(json_error(400, &msg))),
            Err(e) => Err(e),
        }
    })
    .await;
    let username = data
        .get("username")
        .and_then(Value::as_str)
        .map(strip)
        .unwrap_or("");
    match outcome {
        Ok(Ok(Ok(()))) if approval => {
            created("Registration submitted for approval", username, "pending")
        }
        Ok(Ok(Ok(()))) => created("Registration successful", username, "active"),
        Ok(Ok(Err(resp))) => resp,
        Ok(Err(e)) => db_failed("registration", &e),
        Err(resp) => resp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_code_spelling() {
        assert_eq!(invite_code_text(None), "");
        assert_eq!(invite_code_text(Some(&json!(null))), "None");
        assert_eq!(invite_code_text(Some(&json!("abc"))), "abc");
        assert_eq!(invite_code_text(Some(&json!(12))), "12");
    }
}
