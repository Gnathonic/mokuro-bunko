//! First-run web setup wizard (0.5.2 `setup/api.py`, spec config-cli-ops §9).
//!
//! "Setup needed" means no account with role `admin` exists (any status). Once an admin
//! is seen the answer is cached for the life of the process.
//!
//! # Who may run setup
//!
//! 0.5.2 allowed only loopback requests: the TCP peer must be loopback, and the client
//! address resolved through trusted proxies must be loopback too (so a local reverse
//! proxy forwarding a public client is refused). That rule stays, and it made the
//! wizard unreachable for a server in Docker or on a NAS, opened from another computer.
//! A loopback peer alone does not show the browser is on this machine, though: the
//! request must also name this machine (a loopback `Host`) and carry no forwarding
//! headers ([`super::local::browser_on_this_machine`]); any other request needs the code.
//!
//! New in 0.7: a **one-time setup code**. While no admin exists the server makes a new
//! code at every start ([`SetupFlag::issue_code`]) and prints it in its log
//! ([`crate::app::announce_setup`]); it lives in memory only. `GET /setup` from another
//! computer answers a page asking for it; `POST /setup/code` checks it (constant time;
//! [`ATTEMPTS_PER_IP`] tries per client address, one more every [`REFILL`]; after
//! [`ROTATE_AFTER`] wrong codes from everyone within a minute the code is replaced and
//! the new one logged, so nobody can lock the owner out) and answers a random
//! setup-session cookie ([`SESSION_COOKIE`]; no `Path`, as the browser's default,
//! `<mount>/setup`, also holds under a sub-path mount; `HttpOnly; SameSite=Strict`,
//! one hour), which the unchanged wizard page and its
//! `/setup/api/*` calls carry. A script may send the code as `X-Setup-Code` instead
//! (same limits). The code and every session die as soon as an admin exists (the wizard,
//! `admin add-user`). The code is never written to a response.

use super::AccountsDeps;
use super::util::{
    Client, JsonBody, blocking, body_stalled, db_failed, json_error, json_response, read_body,
    serve_page_json_errors,
};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use bunko_core::{Role, StorageLayout};
use bunko_db::pyfmt::strip;
use bunko_db::{Database, DbError, UserStatus, validate_password, validate_username};
use http::request::Parts;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

mod ocr;
mod processor;
mod storage;

/// The header a script may send the setup code in.
pub const SETUP_CODE_HEADER: &str = "x-setup-code";
/// The cookie a right code earns (a random session id, never the code).
pub const SESSION_COOKIE: &str = "mokuro_setup_session";
/// 0.7 betas kept a token here; removed at startup.
pub const LEGACY_TOKEN_FILE: &str = ".setup-token";
/// What the setup is for (`simple` or `host`), as the desktop app's first screen or the
/// wizard's own first step chose it, kept in the storage folder while setup is owed:
/// every way into the unfinished wizard resumes past that question. Removed when setup
/// completes.
pub const PURPOSE_FILE: &str = ".setup-purpose";

/// The purpose kept in `base` ([`PURPOSE_FILE`]), if it is one.
// unmounted: a file in the storage dir, beside the library.
#[allow(clippy::disallowed_methods)]
pub fn stored_purpose(base: &std::path::Path) -> Option<&'static str> {
    match std::fs::read_to_string(base.join(PURPOSE_FILE))
        .ok()?
        .trim()
    {
        "simple" => Some("simple"),
        "host" => Some("host"),
        _ => None,
    }
}

/// The library the wizard was pointed at before it got that far (`{"where": kind}`,
/// and for a folder `"path"`: what was typed), kept in the storage folder while setup
/// is owed so a wizard quit before connecting it offers it again. Never a password,
/// address or token. Removed when setup completes.
pub const DRAFT_FILE: &str = ".setup-draft";

/// The library kinds the wizard offers.
const DRAFT_KINDS: [&str; 6] = ["local", "folder", "gdrive", "onedrive", "mega", "webdav"];

/// What a draft may hold, from what the page sent: its kind, and a folder's path
/// (trimmed, at most 4096 characters). None: not a draft.
pub fn draft_of(v: &Value) -> Option<Value> {
    let kind = v.get("where")?.as_str()?;
    if !DRAFT_KINDS.contains(&kind) {
        return None;
    }
    let path = v
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| {
            kind == "folder" && !p.is_empty() && p.chars().count() <= 4096 && !p.contains('\0')
        });
    Some(match path {
        Some(p) => json!({"where": kind, "path": p}),
        None => json!({"where": kind}),
    })
}

/// The draft kept in `base` ([`DRAFT_FILE`]), if any.
// unmounted: a file in the storage dir, beside the library.
#[allow(clippy::disallowed_methods)]
pub fn stored_draft(base: &std::path::Path) -> Option<Value> {
    let v: Value = serde_json::from_slice(&std::fs::read(base.join(DRAFT_FILE)).ok()?).ok()?;
    draft_of(&v)
}

/// Keep (`Some`) or forget (`None`) the draft.
// unmounted: a file in the storage dir, beside the library.
#[allow(clippy::disallowed_methods)]
pub fn store_draft(base: &std::path::Path, draft: Option<&Value>) -> std::io::Result<()> {
    let path = base.join(DRAFT_FILE);
    match draft {
        Some(d) => {
            std::fs::create_dir_all(base)?;
            std::fs::write(path, d.to_string())
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Keep (`Some`) or forget (`None`) what the setup is for.
// unmounted: a file in the storage dir, beside the library.
#[allow(clippy::disallowed_methods)]
pub fn store_purpose(base: &std::path::Path, purpose: Option<&str>) -> std::io::Result<()> {
    let path = base.join(PURPOSE_FILE);
    match purpose {
        Some(p) => {
            std::fs::create_dir_all(base)?;
            std::fs::write(path, p)
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Code attempts a client address may make at once; one more every [`REFILL`]
/// (5 a minute). Self-healing: an address that waits gets its tries back.
pub const ATTEMPTS_PER_IP: u32 = 5;
pub const REFILL: Duration = Duration::from_secs(12);
/// Wrong codes from everyone together within [`ROTATE_WINDOW`] that make the server
/// replace the code (a new one in the log): a guessing run spread over many addresses
/// starts over, and nobody is locked out.
pub const ROTATE_AFTER: usize = 30;
pub const ROTATE_WINDOW: Duration = Duration::from_secs(60);
/// How long a setup session lasts.
pub const SESSION_TTL: Duration = Duration::from_secs(3600);
/// Sessions kept at once (the oldest goes first).
const MAX_SESSIONS: usize = 16;
/// Client addresses the limiter remembers; past it, those whose tries are all back
/// are forgotten, then the least recently seen (memory stays bounded whatever the
/// number of addresses).
const MAX_TRACKED: usize = 1024;

/// Crockford's base32: no I, L, O or U (50 bits in 10 characters).
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 10;

pub const REMOTE_NEEDS_CODE: &str = "Setup from another computer needs the one-time setup code: open /setup in a browser and enter the code printed in the server log at startup (see the server log for the setup code)";
const NO_CODE_YET: &str =
    "No setup code is active: restart the server and see its log for the setup code";

/// What the process environment fixes for the setup.
#[derive(Clone, Default)]
pub struct SetupEnv {
    /// What sets `server.host` at every start (`MOKURO_HOST`, `MOKURO_SERVER_HOST` or
    /// `--host`): the simple setup cannot move the listener to this computer then.
    pub listen_pinned_by: Option<String>,
    /// `MOKURO_ADMIN_PASSWORD`: the admin password itself, given when the container was
    /// made (a blank value counts as unset).
    pub admin_password: Option<String>,
    /// `MOKURO_ADMIN_PASSWORD_FILE`: a file holding the admin password (a Docker
    /// secret), given when the container was made.
    pub admin_password_file: Option<std::path::PathBuf>,
}

/// Never prints the password.
impl std::fmt::Debug for SetupEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupEnv")
            .field("listen_pinned_by", &self.listen_pinned_by)
            .field(
                "admin_password",
                &self.admin_password.as_ref().map(|_| "<redacted>"),
            )
            .field("admin_password_file", &self.admin_password_file)
            .finish()
    }
}

/// The variable holding the first admin's password.
pub const ADMIN_PASSWORD_ENV: &str = "MOKURO_ADMIN_PASSWORD";
/// The variable naming a file that holds it.
pub const ADMIN_PASSWORD_FILE_ENV: &str = "MOKURO_ADMIN_PASSWORD_FILE";

/// [`ADMIN_PASSWORD_ENV`]'s value, once [`take_admin_password_env`] took it.
static TAKEN_ADMIN_PASSWORD: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Take [`ADMIN_PASSWORD_ENV`] out of the process environment, keeping its value for
/// [`SetupEnv::from_process`]: nothing this process starts (the OCR worker, a tunnel,
/// a processor, the restart's new process) inherits it. A restart before the setup is
/// finished therefore forgets it: the setup page then asks for the password (the
/// `_FILE` form survives restarts).
///
/// # Safety
/// Only while the process has one thread (from `main`), as changing the environment
/// needs.
pub unsafe fn take_admin_password_env() {
    let value = std::env::var(ADMIN_PASSWORD_ENV).ok();
    if value.is_some() {
        // SAFETY: the caller's: one thread, nothing reads the environment meanwhile.
        unsafe { std::env::remove_var(ADMIN_PASSWORD_ENV) };
    }
    let _ = TAKEN_ADMIN_PASSWORD.set(value);
}

/// The most of a password file read (a password is short; a large file is a mistake).
const ADMIN_PASSWORD_FILE_MAX: u64 = 4096;

impl SetupEnv {
    /// This process's: the listen address's pin ([`super::local::listen_pinned_by`]),
    /// [`ADMIN_PASSWORD_ENV`] and [`ADMIN_PASSWORD_FILE_ENV`].
    pub fn from_process() -> SetupEnv {
        SetupEnv {
            listen_pinned_by: super::local::listen_pinned_by(),
            admin_password: match TAKEN_ADMIN_PASSWORD.get() {
                Some(taken) => taken.clone(),
                // Not taken (a server embedded without the binary's `main`).
                None => std::env::var(ADMIN_PASSWORD_ENV).ok(),
            }
            .filter(|v| !v.trim().is_empty()),
            admin_password_file: std::env::var_os(ADMIN_PASSWORD_FILE_ENV)
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from),
        }
    }

    /// The variable the admin password comes from, as `MOKURO_SECRETS_KEY` and its
    /// `_FILE` twin resolve: the value itself (preferred), else the file. None: neither
    /// is set, or both are blank.
    fn admin_preset(&self) -> Option<&'static str> {
        if self
            .admin_password
            .as_ref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            Some(ADMIN_PASSWORD_ENV)
        } else if self
            .admin_password_file
            .as_ref()
            .is_some_and(|p| !p.as_os_str().is_empty())
        {
            Some(ADMIN_PASSWORD_FILE_ENV)
        } else {
            None
        }
    }

    /// The admin password given at the container's creation ([`Self::admin_preset`]),
    /// checked like any password. A file is read whole (at most 4 KiB): a UTF-8 BOM and
    /// the line end (`\n` or `\r\n`) go, every other character stays, spaces included;
    /// a second line is refused. None: none was given. An error names the variable and
    /// the reason, never the value.
    fn admin_password(&self) -> Option<Result<String, String>> {
        let checked = |password: String, from: String| match validate_password(&password) {
            Some(msg) => Err(format!("{from}: {msg}")),
            None => Ok(password),
        };
        match self.admin_preset()? {
            ADMIN_PASSWORD_ENV => {
                let password = self.admin_password.clone().unwrap_or_default();
                Some(checked(password, ADMIN_PASSWORD_ENV.to_string()))
            }
            _ => {
                let path = self.admin_password_file.as_ref()?;
                let from = format!("{ADMIN_PASSWORD_FILE_ENV} {}", path.display());
                Some(
                    read_password_file(path)
                        .map_err(|e| format!("{from}: {e}"))
                        .and_then(|p| checked(p, from)),
                )
            }
        }
    }
}

/// The password in `path` ([`SetupEnv::admin_password`]'s rules); the error is the
/// reason only.
// unmounted: a secret file the container names (like MOKURO_SECRETS_KEY_FILE).
#[allow(clippy::disallowed_methods)]
fn read_password_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(ADMIN_PASSWORD_FILE_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > ADMIN_PASSWORD_FILE_MAX {
        return Err("the password file is larger than 4 KiB".into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "the password file is not UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    if text.trim().is_empty() {
        return Err("the password file is empty".into());
    }
    if text.contains(['\n', '\r']) {
        return Err("the password file holds more than one line".into());
    }
    Ok(text.to_string())
}

/// What the wizard's first step chose: OCR for a Mokuro Reader library (the simple
/// setup), or a library hosted for readers (the full wizard; also what a request
/// naming no purpose gets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Simple,
    Host,
}

/// Why the simple setup asks for an admin password on this request (Ok: it needs none:
/// it may make the passwordless admin and move the listener to this computer).
fn simple_access(d: &AccountsDeps, client: &Client, headers: &HeaderMap) -> Result<(), String> {
    if let Some(from) = d.setup_env.admin_preset() {
        return Err(format!(
            "The admin password was given when this Bunko was made ({from})."
        ));
    }
    if !here(client, headers) {
        return Err(
            "This page is open on another computer, so the admin page needs a password.".into(),
        );
    }
    let c = d.core.config.read();
    if let Some(by) = &d.setup_env.listen_pinned_by
        && !super::local::loopback_host(&c.server.host)
    {
        let host = match c.server.host.trim() {
            "" => "every address",
            h => h,
        };
        return Err(format!(
            "{by} makes Bunko listen on {host} at every start: other computers can reach it, so the admin page needs a password."
        ));
    }
    if env_pin("MOKURO_REGISTRATION_MODE").is_some() && c.registration.mode != "disabled" {
        return Err(format!(
            "MOKURO_REGISTRATION_MODE lets people register here ({}), so the admin page needs a password.",
            c.registration.mode
        ));
    }
    if env_pin("MOKURO_SERVE_READERS").is_some() && c.server.serve_readers {
        return Err(
            "MOKURO_SERVE_READERS serves readers here, so the admin page needs a password.".into(),
        );
    }
    Ok(())
}

/// First-run state, shared by every clone of the deps.
#[derive(Clone, Default)]
pub struct SetupFlag(Arc<Inner>);

#[derive(Default)]
struct Inner {
    complete: AtomicBool,
    /// The current code, normalized (10 characters of [`ALPHABET`]).
    code: Mutex<Option<String>>,
    /// Session id → when it expires.
    sessions: Mutex<HashMap<String, Instant>>,
    limiter: Mutex<Limiter>,
}

/// One client address's tries: a token bucket.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    /// When `tokens` was last brought up to date.
    at: Instant,
}

impl Bucket {
    fn refill(&mut self, now: Instant) {
        let gained = now.saturating_duration_since(self.at).as_secs_f64() / REFILL.as_secs_f64();
        self.tokens = (self.tokens + gained).min(f64::from(ATTEMPTS_PER_IP));
        self.at = now;
    }

    fn full(&self, now: Instant) -> bool {
        let mut b = *self;
        b.refill(now);
        b.tokens >= f64::from(ATTEMPTS_PER_IP)
    }
}

#[derive(Default)]
struct Limiter {
    per_ip: HashMap<String, Bucket>,
    /// The wrong codes of the last [`ROTATE_WINDOW`], from everyone.
    wrong: VecDeque<Instant>,
}

impl Limiter {
    /// Take one try for `key`; Err(seconds until the next one) when it has none.
    fn attempt(&mut self, key: &str, now: Instant) -> Result<(), u64> {
        if !self.per_ip.contains_key(key) && self.per_ip.len() >= MAX_TRACKED {
            self.per_ip.retain(|_, b| !b.full(now));
            if self.per_ip.len() >= MAX_TRACKED
                && let Some(oldest) = self
                    .per_ip
                    .iter()
                    .min_by_key(|(_, b)| b.at)
                    .map(|(k, _)| k.clone())
            {
                self.per_ip.remove(&oldest);
            }
        }
        let b = self.per_ip.entry(key.to_string()).or_insert(Bucket {
            tokens: f64::from(ATTEMPTS_PER_IP),
            at: now,
        });
        b.refill(now);
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            let wait = (1.0 - b.tokens) * REFILL.as_secs_f64();
            Err(wait.ceil().max(1.0) as u64)
        }
    }

    /// A wrong code: true when there were [`ROTATE_AFTER`] within [`ROTATE_WINDOW`]
    /// (the count starts over).
    fn wrong(&mut self, now: Instant) -> bool {
        while self
            .wrong
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= ROTATE_WINDOW)
        {
            self.wrong.pop_front();
        }
        self.wrong.push_back(now);
        if self.wrong.len() >= ROTATE_AFTER {
            self.wrong.clear();
            return true;
        }
        false
    }
}

/// The limiter's key for a client: its address as resolved (the socket peer, or what a
/// trusted proxy says), never a raw header a stranger chose; an IPv6 address by its /64
/// (one host's share of addresses).
pub(super) fn limit_key(client: &Client) -> String {
    let ip = client.ip.parse::<std::net::IpAddr>().unwrap_or(client.peer);
    match ip {
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        v4 => v4.to_string(),
    }
}

/// What a request presenting credentials gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Allowed,
    Denied,
    /// Too many attempts: retry after this many seconds.
    Limited(u64),
}

impl SetupFlag {
    /// No admin account exists (blocking: reads the users table until one is seen).
    /// Seeing one ends the code and the sessions.
    pub fn needs_setup(&self, db: &Database) -> bunko_db::Result<bool> {
        if self.0.complete.load(Ordering::Acquire) {
            return Ok(false);
        }
        let has_admin = db.list_users(None)?.iter().any(|u| u.role == Role::Admin);
        if has_admin {
            self.mark_complete();
        }
        Ok(!has_admin)
    }

    /// Make a new setup code (replacing any earlier one) and return it for display
    /// (`XXXXX-XXXXX`). Called once at startup while no admin exists.
    pub fn issue_code(&self) -> String {
        use rand::Rng as _;
        let mut bytes = [0u8; CODE_LEN];
        rand::rng().fill_bytes(&mut bytes);
        let code: String = bytes
            .iter()
            .map(|b| ALPHABET[(*b & 31) as usize] as char)
            .collect();
        *self.0.code.lock() = Some(code.clone());
        format_code(&code)
    }

    /// A code is active (setup is still open to other computers).
    pub fn has_code(&self) -> bool {
        self.0.code.lock().is_some()
    }

    pub(crate) fn mark_complete(&self) {
        self.0.complete.store(true, Ordering::Release);
        *self.0.code.lock() = None;
        self.0.sessions.lock().clear();
    }

    /// Check a presented code against the current one, counting the attempt.
    fn check_code(&self, key: &str, presented: &str) -> Gate {
        self.check_code_at(key, presented, Instant::now())
    }

    fn check_code_at(&self, key: &str, presented: &str, now: Instant) -> Gate {
        if let Err(wait) = self.0.limiter.lock().attempt(key, now) {
            return Gate::Limited(wait);
        }
        let given = normalize_code(presented);
        let ok = match self.0.code.lock().as_deref() {
            Some(code) => constant_time_eq(code.as_bytes(), given.as_bytes()),
            None => false,
        };
        if ok {
            return Gate::Allowed;
        }
        warn!("setup: a wrong setup code was entered from {key}");
        if self.0.limiter.lock().wrong(now) && self.has_code() {
            let code = self.issue_code();
            warn!(
                "setup: {ROTATE_AFTER} wrong setup codes within {} s: the setup code changed. New setup code: {code}",
                ROTATE_WINDOW.as_secs()
            );
        }
        Gate::Denied
    }

    /// Start a session (after a right code): its id, for the cookie.
    fn new_session(&self) -> String {
        use base64::Engine as _;
        use rand::Rng as _;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let now = Instant::now();
        let mut s = self.0.sessions.lock();
        s.retain(|_, until| *until > now);
        while s.len() >= MAX_SESSIONS {
            let oldest = s
                .iter()
                .min_by_key(|(_, until)| **until)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => s.remove(&k),
                None => break,
            };
        }
        s.insert(id.clone(), now + SESSION_TTL);
        id
    }

    fn session_valid(&self, id: &str) -> bool {
        let now = Instant::now();
        let s = self.0.sessions.lock();
        s.iter()
            .any(|(k, until)| *until > now && constant_time_eq(k.as_bytes(), id.as_bytes()))
    }
}

/// `ABCDE12345` → `ABCDE-12345`.
fn format_code(code: &str) -> String {
    let (a, b) = code.split_at(code.len() / 2);
    format!("{a}-{b}")
}

/// What a person typed → the code's characters: upper case, no spaces or dashes, and
/// the letters Crockford's alphabet leaves out read as the digits they look like.
pub fn normalize_code(input: &str) -> String {
    input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect()
}

/// Delete the 0.7 betas' `<storage>/.setup-token` (it no longer opens anything).
// unmounted: a file in the storage dir, beside the library.
#[allow(clippy::disallowed_methods)]
pub fn remove_legacy_token(layout: &StorageLayout) {
    let path = layout.base.join(LEGACY_TOKEN_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => info!("removed {} (setup now uses a setup code)", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("could not remove {}: {e}", path.display()),
    }
}

/// Compare without an early exit, so timing does not leak the code (a length
/// difference is folded in too, not returned early).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == SESSION_COOKIE).then(|| v.trim().to_string())
        })
}

use super::local::is_local;

/// The request may run setup without the code: it comes from this machine and names
/// it. A loopback peer alone does not show the browser is on this machine: the request
/// must also name this machine (a loopback `Host`) and carry no forwarding headers
/// ([`super::local::browser_on_this_machine`]). Any other request needs the code.
fn here(client: &Client, headers: &HeaderMap) -> bool {
    super::local::browser_on_this_machine(client, headers)
}

/// May this request run setup: from this machine ([`here`]), a live setup session, or
/// the code in `X-Setup-Code` (which counts as an attempt).
fn gate_of(deps: &AccountsDeps, client: &Client, parts: &Parts) -> Gate {
    if here(client, &parts.headers) {
        return Gate::Allowed;
    }
    if session_cookie(&parts.headers).is_some_and(|s| deps.setup.session_valid(&s)) {
        return Gate::Allowed;
    }
    match parts
        .headers
        .get(SETUP_CODE_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.trim().is_empty())
    {
        Some(code) => deps.setup.check_code(&limit_key(client), code),
        None => Gate::Denied,
    }
}

/// Blocking `needs_setup`; a DB failure is answered by [`db_failed`] (507 when the disk is
/// full, else 500).
pub(super) async fn needs_setup(deps: &AccountsDeps) -> Result<bool, Response> {
    let (flag, db) = (deps.setup.clone(), deps.db.clone());
    match blocking(move || flag.needs_setup(&db)).await? {
        Ok(v) => Ok(v),
        Err(e) => Err(db_failed("setup check", &e)),
    }
}

fn refusal(gate: Gate) -> Response {
    match gate {
        Gate::Limited(wait) => {
            let mut r = json_error(
                429,
                &format!("Too many setup code attempts. Retry in {wait}s"),
            );
            if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
            r
        }
        _ => json_error(403, REMOTE_NEEDS_CODE),
    }
}

/// The JSON gate the setup API and files apply while setup is needed.
async fn gate(deps: &AccountsDeps, client: &Client, parts: &Parts) -> Option<Response> {
    match needs_setup(deps).await {
        Err(resp) => Some(resp),
        Ok(true) => match gate_of(deps, client, parts) {
            Gate::Allowed => None,
            g => Some(refusal(g)),
        },
        Ok(false) => None,
    }
}

pub fn routes() -> Router<AccountsDeps> {
    Router::new()
        .merge(storage::routes())
        .merge(processor::routes())
        .merge(ocr::routes())
        .route("/setup/api/status", get(status))
        .route("/setup/api/options", get(options))
        .route("/setup/api/purpose", post(purpose_set))
        .route("/setup/api/draft", post(draft_set))
        .route("/setup/api/complete", post(complete))
        .route("/setup/code", post(code))
        .route("/setup", get(index))
        .route("/setup/", get(index))
        .route("/setup/{*file}", get(file))
}

async fn status(State(d): State<AccountsDeps>, client: Client, parts: Parts) -> Response {
    if let Some(resp) = gate(&d, &client, &parts).await {
        return resp;
    }
    match needs_setup(&d).await {
        Ok(needed) => json_response(200, json!({ "needs_setup": needed })),
        Err(resp) => resp,
    }
}

/// `GET /setup/api/options`: what the wizard's later steps offer here: the OCR step
/// (the machine's hardware, `null` without one), and the answers the environment
/// already gives (`MOKURO_*` variables win over the file at every start).
///
/// Only while setup is needed, and only to a caller the setup gate lets in (localhost,
/// a setup session, or the code): it describes the machine. Once an admin exists it
/// answers 410; the same facts are in the admin panel, behind admin auth.
async fn options(State(d): State<AccountsDeps>, client: Client, parts: Parts) -> Response {
    match needs_setup(&d).await {
        Err(resp) => return resp,
        Ok(false) => return json_error(410, "Setup already completed"),
        Ok(true) => {}
    }
    match gate_of(&d, &client, &parts) {
        Gate::Allowed => {}
        g => return refusal(g),
    }
    // The desktop app's own window (`admin.in_app`): its owner needs no account.
    let simple = if client.in_app {
        Ok(())
    } else {
        simple_access(&d, &client, &parts.headers)
    };
    // What this setup is for, read off the async workers (a file in the storage folder).
    let base = d.core.config.read().storage.base_path.clone();
    let (stored, draft) = blocking(move || (stored_purpose(&base), stored_draft(&base)))
        .await
        .unwrap_or((None, None));
    let machine = d.machine.clone();
    let ocr = match machine {
        Some(m) => blocking(move || m.setup_options())
            .await
            .unwrap_or(Value::Null),
        None => Value::Null,
    };
    let (registration, ssl, serve_readers, library) = {
        let c = d.core.config.read();
        (
            c.registration.mode.clone(),
            c.ssl.enabled,
            c.server.serve_readers,
            json!({
                "backend": c.storage.library.backend.as_str(),
                "folder": c.storage.library.folder,
                // Local folder: the library folder on file.
                "path": c.storage.library.path,
                "local_folder": c.storage.layout().with_cloud_library(false).library(),
            }),
        )
    };
    json_response(
        200,
        json!({
            "ocr": ocr,
            // Certificate files can be named from this machine only.
            "local": is_local(&client),
            // A browser on this computer (`local`, naming this machine, unproxied, no
            // other origin): what Browse…, the folder's wording and a sign-in that
            // comes back to this machine go by, as the folder and sign-in routes do.
            "this_computer": super::local::browser_on_this_machine(&client, &parts.headers),
            // The server listens on this computer only: with no readers, the admin
            // password is optional.
            "local_only": super::local::local_only(&d.core),
            // The simple setup (OCR for a Mokuro Reader library): a build with OCR on
            // this machine offers it; from this computer it needs no password (the
            // listener moves to this computer), otherwise why it asks for one.
            "simple": {
                "offered": d.machine.is_some(),
                "passwordless": simple.is_ok(),
                "password_reason": simple.err(),
            },
            // The admin password was given at the container's creation: the wizard
            // asks for none (nor in the desktop app's simple setup, which makes no
            // account).
            "admin_preset": d.setup_env.admin_preset().is_some() && !client.in_app,
            // Shown in the desktop app's own window (`admin.in_app`): the simple setup
            // makes no admin account (its pages stay the app's), and hosting readers
            // opens the network port with an admin account that has a password.
            "in_app": client.in_app,
            "pinned": {
                "registration": env_pin("MOKURO_REGISTRATION_MODE").map(|_| registration),
                "ssl": env_pin("MOKURO_SSL_ENABLED").map(|_| ssl),
                "serve_readers": env_pin("MOKURO_SERVE_READERS").map(|_| serve_readers),
                "backend": env_pin("MOKURO_LIBRARY_BACKEND"),
                "path": env_pin("MOKURO_LIBRARY_PATH"),
            },
            // The storage step (0.8): where the library lives now.
            "library": library,
            // What this setup is for, as chosen before (the desktop app's first screen,
            // or the wizard's first step): the wizard resumes past that question.
            "purpose": stored,
            // The library chosen before the wizard was quit (kind, a folder's path).
            "draft": draft,
        }),
    )
}

/// `POST /setup/api/purpose {purpose: "simple" | "host" | null}`: keep what this setup
/// is for (the wizard's own first step), or forget it ("Change what this Bunko is
/// for"). Only while setup is needed, behind the setup gate, JSON only.
async fn purpose_set(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    body: Body,
) -> Response {
    match needs_setup(&d).await {
        Err(resp) => return resp,
        Ok(false) => return json_error(410, "Setup already completed"),
        Ok(true) => {}
    }
    match gate_of(&d, &client, &parts) {
        Gate::Allowed => {}
        g => return refusal(g),
    }
    let body = match storage::json_body(&parts, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let purpose = match body.get("purpose") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if p == "simple" || p == "host" => Some(p.clone()),
        Some(_) => return json_error(400, "purpose: simple, host or null"),
    };
    let base = d.core.config.read().storage.base_path.clone();
    let p2 = purpose.clone();
    match blocking(move || store_purpose(&base, p2.as_deref())).await {
        Ok(Ok(())) => json_response(200, json!({"purpose": purpose})),
        Ok(Err(e)) => json_error(500, &format!("could not keep the purpose: {e}")),
        Err(r) => r,
    }
}

/// `POST /setup/api/draft {where, path?}`: keep the library the wizard is pointed at
/// ([`DRAFT_FILE`]). Only while setup is needed, behind the setup gate, JSON only.
async fn draft_set(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    body: Body,
) -> Response {
    match needs_setup(&d).await {
        Err(resp) => return resp,
        Ok(false) => return json_error(410, "Setup already completed"),
        Ok(true) => {}
    }
    match gate_of(&d, &client, &parts) {
        Gate::Allowed => {}
        g => return refusal(g),
    }
    let body = match storage::json_body(&parts, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(draft) = draft_of(&Value::Object(body)) else {
        return json_error(400, "where: one of the library kinds");
    };
    let base = d.core.config.read().storage.base_path.clone();
    let kept = draft.clone();
    match blocking(move || store_draft(&base, Some(&kept))).await {
        Ok(Ok(())) => json_response(200, json!({"draft": draft})),
        Ok(Err(e)) => json_error(500, &format!("could not keep the choice: {e}")),
        Err(r) => r,
    }
}

/// The value of a `MOKURO_*` variable that sets a key at every start (None: unset).
fn env_pin(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

async fn index(State(d): State<AccountsDeps>, client: Client, parts: Parts) -> Response {
    match needs_setup(&d).await {
        Err(resp) => return resp,
        Ok(true) => match gate_of(&d, &client, &parts) {
            Gate::Allowed => {}
            Gate::Denied => return code_page(StatusCode::OK, None, d.setup.has_code()),
            Gate::Limited(wait) => {
                return code_page(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(format!("Too many attempts. Try again in {wait} seconds.")),
                    true,
                );
            }
        },
        Ok(false) => {}
    }
    serve_page_json_errors("setup", "index.html", "Not found", Some("no-cache"))
}

async fn file(
    State(d): State<AccountsDeps>,
    client: Client,
    Path(file): Path<String>,
    parts: Parts,
) -> Response {
    // 0.5.2 passed `/setup/api/...` GETs on to WebDAV; nothing there serves them.
    if file.starts_with("api/") {
        return json_error(404, "Not found");
    }
    // The code page's own stylesheet.
    if file != "setup.css"
        && let Some(resp) = gate(&d, &client, &parts).await
    {
        return resp;
    }
    serve_page_json_errors("setup", &file, "Not found", Some("no-cache"))
}

/// `POST /setup/code` (a form: `code=XXXXX-XXXXX`): a right code earns a setup session
/// and goes on to the wizard.
async fn code(
    State(d): State<AccountsDeps>,
    client: Client,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let to_setup = || {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::SEE_OTHER;
        // Relative to `/setup/code`: stays under a sub-path mount.
        let to = crate::http::base_href::relative_to_root("/setup/code", "setup");
        if let Ok(v) = HeaderValue::from_str(&to) {
            r.headers_mut().insert(header::LOCATION, v);
        }
        r
    };
    match needs_setup(&d).await {
        Err(resp) => return resp,
        Ok(false) => return to_setup(),
        Ok(true) => {}
    }
    if here(&client, &headers) {
        return to_setup();
    }
    let bytes = match axum::body::to_bytes(body, 4096).await {
        Ok(b) => b,
        Err(e) if bunko_core::BodyStalled::caused(&e) => {
            return code_page(
                StatusCode::REQUEST_TIMEOUT,
                Some("The setup code did not arrive. Enter it again.".into()),
                d.setup.has_code(),
            );
        }
        Err(_) => return code_page(StatusCode::PAYLOAD_TOO_LARGE, None, d.setup.has_code()),
    };
    let presented = form_value(&bytes, "code").unwrap_or_default();
    if presented.trim().is_empty() {
        return code_page(
            StatusCode::BAD_REQUEST,
            Some("Enter the setup code.".into()),
            d.setup.has_code(),
        );
    }
    match d.setup.check_code(&limit_key(&client), &presented) {
        Gate::Allowed => {
            info!("setup: the setup code was entered from {}", client.ip);
            let id = d.setup.new_session();
            let secure = if d.core.config.read().ssl.enabled {
                "; Secure"
            } else {
                ""
            };
            let cookie = format!(
                "{SESSION_COOKIE}={id}; Max-Age={}; HttpOnly; SameSite=Strict{secure}",
                SESSION_TTL.as_secs()
            );
            let mut r = to_setup();
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                r.headers_mut().insert(header::SET_COOKIE, v);
            }
            r
        }
        Gate::Denied => code_page(
            StatusCode::FORBIDDEN,
            Some("That is not the setup code. Check the server log and try again.".into()),
            d.setup.has_code(),
        ),
        Gate::Limited(wait) => {
            let mut r = code_page(
                StatusCode::TOO_MANY_REQUESTS,
                Some(format!("Too many attempts. Try again in {wait} seconds.")),
                true,
            );
            if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
            r
        }
    }
}

/// `name`'s value in an `application/x-www-form-urlencoded` body.
fn form_value(body: &[u8], name: &str) -> Option<String> {
    let text = std::str::from_utf8(body).ok()?;
    text.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == name).then(|| {
            percent_encoding::percent_decode_str(&v.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned()
        })
    })
}

/// The page asking another computer for the setup code. `message` is ours (never what
/// the client sent).
fn code_page(status: StatusCode, message: Option<String>, has_code: bool) -> Response {
    let note = match (message, has_code) {
        (Some(m), _) => format!(r#"<div class="form-error" role="alert">{m}</div>"#),
        (None, false) => format!(r#"<div class="form-error" role="alert">{NO_CODE_YET}.</div>"#),
        (None, true) => String::new(),
    };
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Setup code - Mokuro Bunko</title>
    <link rel="stylesheet" href="_static/shared.css">
    <link rel="stylesheet" href="setup/setup.css">
</head>
<body>
    <div class="setup-container">
        <div class="setup-card card">
            <h1 class="setup-title">Set up Mokuro Bunko</h1>
            <p class="setup-description">To create the admin account from another computer, enter the one-time setup code.
            It is in the server log, printed at startup in a line beginning <code>First run:</code>
            (for Docker: <code>docker logs &lt;container&gt;</code>; on Unraid: the container's log).</p>
            <form method="post" action="setup/code" autocomplete="off">
                <div class="form-group">
                    <label for="setup-code" class="form-label">Setup code</label>
                    <input type="text" id="setup-code" name="code" class="form-input" required autofocus
                           maxlength="32" spellcheck="false" autocapitalize="characters" placeholder="XXXXX-XXXXX">
                    <p class="form-hint">On the server itself, open this page at localhost: no code is needed there.</p>
                </div>
                {note}
                <div class="setup-actions">
                    <button type="submit" class="btn btn--primary btn--lg">Continue</button>
                </div>
            </form>
        </div>
    </div>
</body>
</html>
"#
    );
    let mut r = Response::new(Body::from(html));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// `POST /setup/api/complete` `{admin: {username, password}, registration: {mode}}`.
async fn complete(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    body: Body,
) -> Response {
    // One completion at a time: two concurrent requests must not both see "no admin
    // yet" and create two admins.
    static COMPLETING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = COMPLETING.lock().await;
    match needs_setup(&d).await {
        Ok(true) => {}
        Ok(false) => {
            // 0.5.2: a non-local caller is refused before "already completed".
            if !is_local(&client) {
                return json_error(403, REMOTE_NEEDS_CODE);
            }
            return json_error(400, "Setup already completed");
        }
        Err(resp) => return resp,
    }
    match gate_of(&d, &client, &parts) {
        Gate::Allowed => {}
        g => return refusal(g),
    }
    if let Some((status, msg)) = crate::http::csrf::require_json(&parts.headers) {
        return json_error(status, msg);
    }
    let data = match read_body(&parts.headers, body).await {
        JsonBody::Empty => return json_error(400, "Empty body"),
        JsonBody::TooLarge => return json_error(413, "Request body too large"),
        JsonBody::Stalled => return body_stalled(),
        // Non-object JSON (a 500 in 0.5.2) is refused like bad JSON.
        JsonBody::Bytes(b) => match super::util::parse_object(&b) {
            Some(m) => m,
            None => return json_error(400, "Invalid JSON"),
        },
    };
    let empty = serde_json::Map::new();
    let admin = match data.get("admin") {
        None => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => return json_error(400, "Invalid JSON"),
    };
    let purpose = match data.get("purpose") {
        None | Some(Value::Null) => Purpose::Host,
        Some(Value::String(p)) if p == "host" => Purpose::Host,
        Some(Value::String(p)) if p == "simple" => Purpose::Simple,
        Some(_) => return json_error(400, "purpose: simple or host"),
    };
    // The other answers are checked before anything is written: a mistake in them
    // must not leave an admin behind with the rest of the setup undone.
    let mut plan = match SetupPlan::parse(&data, d.machine.is_some(), is_local(&client)) {
        Ok(p) => p,
        Err(msg) => return json_error(400, &msg),
    };
    if purpose == Purpose::Simple
        && let Err(msg) = plan.simple(&data, d.machine.is_some())
    {
        return json_error(400, &msg);
    }
    // The hosting wizard (it names its purpose) answers its questions: whether readers
    // connect and who may join when they do. A request that skipped them is refused:
    // the page is not the guard. A request naming no purpose (a script) keeps the old
    // defaults.
    if data.get("purpose").and_then(Value::as_str) == Some("host")
        && let Err(msg) = host_answers(&data, &plan)
    {
        return json_error(400, &msg);
    }
    // The simple setup in the desktop app's own window (`admin.in_app`, InApp): no admin
    // account at all (the app's owner is its admin), nothing moves, and the network
    // port stays closed. Hosting from there makes an admin with a password.
    let app_simple = client.in_app && purpose == Purpose::Simple;
    if app_simple
        && env_pin("MOKURO_SERVE_READERS").is_some()
        && d.core.config.read().server.serve_readers
    {
        return json_error(
            400,
            "MOKURO_SERVE_READERS serves readers here, so this Bunko needs an admin account: host a library instead",
        );
    }
    // An admin password given when the container was made: the account `admin` gets it.
    let preset = match d.setup_env.admin_password() {
        _ if app_simple => None,
        None => None,
        Some(Ok(p)) => Some(p),
        Some(Err(msg)) => return json_error(400, &msg),
    };
    let (username, password) = match preset {
        Some(p) => ("admin".to_string(), p),
        None => (
            strip(admin.get("username").and_then(Value::as_str).unwrap_or("")).to_string(),
            admin
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    };
    if !app_simple && let Some(msg) = validate_username(&username) {
        return json_error(400, msg);
    }
    // Readers as the next start will have them (MOKURO_SERVE_READERS beats the answer).
    let readers = {
        let c = d.core.config.read();
        match plan.readers {
            Some((r, _)) if env_pin("MOKURO_SERVE_READERS").is_none() => r,
            _ => c.server.serve_readers,
        }
    };
    // What the next start has if this setup cannot save: the file as it is, with the
    // environment's variables (None: it cannot be read). The running configuration may
    // hold the answers of an attempt whose browser went away.
    let on_file = match d.core.config_path.clone() {
        Some(path) => blocking(move || bunko_core::config::load_config(Some(&path)))
            .await
            .ok()
            .and_then(Result::ok),
        None => Some(d.core.config.read().clone()),
    };
    let kept = |same: &dyn Fn(&bunko_core::Config) -> bool| on_file.as_ref().is_some_and(same);
    // The simple setup from this computer: the server listens on this computer only
    // from its restart (None: it already does, or it stays as it is).
    let local_host = |c: &bunko_core::Config| super::local::loopback_host(&c.server.host);
    let listen = (purpose == Purpose::Simple
        && !client.in_app
        && simple_access(&d, &client, &parts.headers).is_ok()
        && !(local_host(&d.core.config.read())
            && (d.setup_env.listen_pinned_by.is_some() || kept(&local_host))))
    .then(|| super::local::loopback_for(&parts.headers));
    // The simple setup: nobody registers.
    let mode = match purpose {
        Purpose::Simple => Some("disabled"),
        Purpose::Host => data
            .get("registration")
            .and_then(|r| r.get("mode"))
            .and_then(Value::as_str),
    }
    .filter(|m| VALID_MODES.contains(m));
    // Closed to others once this setup is applied (`super::local::closed_to_others`):
    // the passwordless admin's sign-in rule, so that none is made who could never sign
    // in. MOKURO_REGISTRATION_MODE beats the answer at the next start.
    let closed_after = {
        let c = d.core.config.read();
        let mode_after = match mode {
            Some(m) if env_pin("MOKURO_REGISTRATION_MODE").is_none() => m,
            _ => c.registration.mode.as_str(),
        };
        let tunnel = d.core.tunnel_up.read().clone();
        !readers
            && mode_after == "disabled"
            && plan.dyndns.is_none()
            && !c.dyndns.enabled
            && !tunnel.is_some_and(|up| up())
    };
    // A server only this computer reaches (now, or from the restart this setup asks
    // for) and closed to others, may have an admin with no password, made by a request
    // from this computer that names it ([`here`]): it signs in the same way only, and
    // only once the listener is on this computer (`super::local`).
    // Never through the desktop app's window: it makes no account without a password.
    let passwordless = password.is_empty()
        && !client.in_app
        && closed_after
        && here(&client, &parts.headers)
        && (listen.is_some() || super::local::local_only(&d.core));
    if !passwordless
        && !app_simple
        && let Some(msg) = validate_password(&password)
    {
        return json_error(400, msg);
    }
    let admin_name = username.clone();
    // The answers are applied and saved before the admin is made: a listen address
    // that could not be saved would leave an admin without a password whose sign-in
    // waits for a restart onto it that never comes. Undone if the admin cannot be made.
    let before = d.core.config.read().clone();
    // Hosting readers from the desktop app's window: the network port opens with the
    // admin (bound first, so that a port another program holds changes nothing).
    let open_port = client.in_app && readers && d.core.app_interface();
    let listener = if open_port {
        match d.core.bind_network().await {
            Ok(l) => l,
            Err(e) => {
                let port = before.server.port;
                return json_error(
                    409,
                    &format!(
                        "Bunko could not open its network port {port} for readers ({e}): free the port, or set another server.port in its config.yaml and restart Bunko"
                    ),
                );
            }
        }
    } else {
        None
    };
    let mut applied = {
        let mut c = d.core.config.write();
        if let Some(mode) = mode {
            c.registration.mode = mode.to_string();
        }
        if let Some(host) = listen {
            c.server.host = host.to_string();
        }
        if app_simple {
            c.admin.in_app = true;
        }
        if let Some((serve, link)) = plan.readers {
            if env_pin("MOKURO_SERVE_READERS").is_none() {
                c.server.serve_readers = serve;
            }
            if serve && link && c.is_cloud_library() {
                c.storage.library.progress_user = Some(admin_name.clone());
            }
        }
        plan.apply(&mut c)
    };
    let save = |core: crate::core::Core| async move {
        match blocking(move || core.save_config()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("the save did not finish".to_string()),
        }
    };
    let undo = |before: bunko_core::Config| {
        let core = d.core.clone();
        async move {
            *core.config.write() = before;
            let _ = blocking(move || core.save_config()).await;
        }
    };
    if let Err(e) = save(d.core.clone()).await {
        // Answers the next start would not have. An answer the environment gives is kept
        // whatever the file says.
        let mode_lost = mode.is_some_and(|m| !kept(&|c| c.registration.mode == m))
            && env_pin("MOKURO_REGISTRATION_MODE").is_none();
        let readers_lost = !kept(&|c| c.server.serve_readers == readers);
        let others_lost = listen.is_some() || app_simple || applied.ssl || applied.dyndns;
        if mode_lost || readers_lost || others_lost {
            *d.core.config.write() = before;
            warn!("setup: could not save the config: {e}");
            // A variable does for the file where it gives the only answer not kept.
            let instead = match (mode_lost, readers_lost) {
                _ if others_lost => "",
                (true, false) => ", or set MOKURO_REGISTRATION_MODE,",
                (false, true) => ", or set MOKURO_SERVE_READERS,",
                _ => ", or set MOKURO_REGISTRATION_MODE and MOKURO_SERVE_READERS,",
            };
            return json_error(
                500,
                &format!(
                    "Setup could not save the configuration ({e}): nothing was set up. Make the config file and its folder writable{instead} and finish setup again."
                ),
            );
        }
        // Otherwise the setup goes on without the file (0.5.2 answered 500 here, leaving
        // the wizard stuck on "Setup already completed" for a retry).
        let running = d.core.config.read().clone();
        if !kept(&|c| {
            c.ocr.local_processing == running.ocr.local_processing
                && c.ocr.backend == running.ocr.backend
                && c.cors.allowed_origins == running.cors.allowed_origins
        }) {
            applied.notes.push(
                "Bunko could not save its config file: your OCR and website answers last until its next start. Make the config file and its folder writable, then set them again in the admin panel.".into(),
            );
        }
        warn!("setup: could not save the config: {e}");
    }
    let db = d.db.clone();
    let made = blocking(move || {
        if app_simple {
            Ok(0)
        } else if passwordless {
            db.create_user_without_password(&username, Role::Admin, UserStatus::Active, "")
        } else {
            db.create_user(&username, &password, Role::Admin, UserStatus::Active, "")
        }
    })
    .await;
    match made {
        Ok(Ok(_)) => {}
        Ok(Err(e @ (DbError::Invalid(_) | DbError::Conflict(_)))) => {
            undo(before).await;
            return json_error(409, &e.to_string());
        }
        Ok(Err(e)) => {
            undo(before).await;
            return db_failed("setup admin", &e);
        }
        Err(resp) => {
            undo(before).await;
            return resp;
        }
    }
    // The admin exists (or the desktop app's owner is the admin): the code and the
    // sessions end now, and what the setup was for is no longer needed.
    d.setup.mark_complete();
    let base = d.core.config.read().storage.base_path.clone();
    let _ = blocking(move || {
        let _ = store_draft(&base, None);
        store_purpose(&base, None)
    })
    .await;
    if let Some(m) = d.machine.clone() {
        let _ = blocking(move || m.setup_done()).await;
    }
    // Readers from the desktop app's window: the network port opens, and the admin
    // page is the network port's from now on.
    let web_admin = open_port.then(|| {
        d.core.open_network(listener);
        let c = d.core.config.read();
        info!("setup: readers connect; the admin page is the network port's");
        format!("{}{}", crate::admin::web_address(&c), c.admin.path)
    });
    // Lite build (no OCR here): an account for the first processor to pair with.
    let mut processor = Value::Null;
    if plan.processor {
        let db = d.db.clone();
        match blocking(move || create_processor_account(&db)).await {
            Ok(Ok((name, password))) => {
                info!("setup: created the processor account '{name}' for the first processor");
                processor = json!({"username": name, "password": password});
            }
            Ok(Err(e)) => warn!("setup: could not create a processor account: {e}"),
            Err(_) => {}
        }
    }
    let snapshot = d.core.config.read().clone();
    if applied.dyndns
        && let Some(service) = &d.dyndns
    {
        service.configure(snapshot.dyndns.clone());
        service.start();
    }
    // OCR on this machine: the install of its backend starts (when automatic installs
    // are on) and its progress shows in the admin panel.
    let mut ocr = Value::Null;
    if let (Some(m), true) = (d.machine.clone(), plan.ocr.is_some()) {
        let backend_changed = applied.backend_changed;
        ocr = blocking(move || m.ocr_changed(&snapshot, backend_changed, true))
            .await
            .unwrap_or(Value::Null);
    }
    // HTTPS, and a library connected in the wizard (a cloud store opens at start),
    // start with the next start: restart now (after this answer goes out).
    let storage_restart = d.storage.as_ref().is_some_and(|s| s.restart_pending());
    let restarting = (applied.ssl || storage_restart || listen.is_some()) && d.restart.is_some();
    let mut notes = applied.notes;
    if let Some(host) = listen {
        if restarting {
            info!("setup: the server listens on this computer only ({host}) from its restart");
        } else {
            notes.push(
                "Restart Bunko: it listens on this computer only from its next start.".into(),
            );
        }
    }
    if restarting && let Some(restart) = d.restart.clone() {
        info!(
            "setup: {}; restarting the server",
            if applied.ssl {
                "HTTPS turned on"
            } else if storage_restart {
                "the library was connected"
            } else {
                "the listen address changed"
            }
        );
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            restart();
        });
    }
    json_response(
        201,
        json!({
            "success": true,
            "message": "Setup completed successfully",
            "notes": notes,
            "purpose": match purpose {
                Purpose::Simple => "simple",
                Purpose::Host => "host",
            },
            "admin": (!app_simple).then_some(admin_name),
            "passwordless": passwordless,
            // The desktop app's window: its pages stay the app's (`web_admin` null), or
            // moved to the network port with readers (where the admin signs in).
            "in_app": client.in_app,
            "web_admin": web_admin,
            // The address the server listens on from its restart (null: unchanged).
            "listen": listen,
            "ocr": ocr,
            "restarting": restarting,
            "storage_restart": storage_restart && restarting,
            "https": applied.ssl,
            "processor": processor,
        }),
    )
}

const VALID_MODES: [&str; 4] = ["disabled", "self", "invite", "approval"];

/// The hosting wizard's own answers (see [`complete`]): `library.serve_readers` and,
/// when readers connect, a registration mode, unless the environment pins them (the
/// admin account is checked as for any request).
fn host_answers(data: &serde_json::Map<String, Value>, plan: &SetupPlan) -> Result<(), String> {
    let readers = match plan.readers {
        Some((r, _)) => r,
        None if env_pin("MOKURO_SERVE_READERS").is_some() => true,
        None => {
            return Err(
                "library.serve_readers: say whether readers connect to this Bunko (the Readers step)"
                    .into(),
            );
        }
    };
    if readers && env_pin("MOKURO_REGISTRATION_MODE").is_none() {
        let mode = data
            .get("registration")
            .and_then(|r| r.get("mode"))
            .and_then(Value::as_str);
        if !mode.is_some_and(|m| VALID_MODES.contains(&m)) {
            return Err("registration.mode: say who may join (the Who may join step)".into());
        }
    }
    Ok(())
}

/// The setup's answers beyond the admin account and the registration mode, checked
/// before anything is written.
#[derive(Debug, Default)]
struct SetupPlan {
    dyndns: Option<bunko_core::config::DynDnsConfig>,
    /// `Some(ssl)`: HTTPS on, with this certificate.
    ssl: Option<bunko_core::config::SslConfig>,
    cors: Vec<String>,
    /// OCR on this machine, and the backend it prefers (None: leave it).
    ocr: Option<(bool, Option<String>)>,
    access: String,
    /// "Do readers connect to this Bunko?" and "link my reading progress to the
    /// cloud" (None: leave both).
    readers: Option<(bool, bool)>,
    /// Lite build: make an account for the first processor ("Connect a processor").
    processor: bool,
}

/// What [`SetupPlan::apply`] changed.
#[derive(Debug, Default)]
struct Applied {
    dyndns: bool,
    ssl: bool,
    backend_changed: bool,
    notes: Vec<String>,
}

impl SetupPlan {
    /// `local`: the request comes from this machine. Only then may it name files on
    /// the server (HTTPS certificate files); from elsewhere the self-signed choice
    /// (made inside the server's own storage) is the one offered.
    fn parse(
        data: &serde_json::Map<String, Value>,
        has_machine: bool,
        local: bool,
    ) -> Result<SetupPlan, String> {
        use bunko_core::config::{DYNDNS_PROVIDERS, DynDnsConfig, SslConfig};
        let mut plan = SetupPlan::default();
        let empty = serde_json::Map::new();
        let remote = match data.get("remote") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(m)) => m,
            Some(_) => return Err("remote: an object".into()),
        };
        let text = |m: &serde_json::Map<String, Value>, k: &str| {
            m.get(k)
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        plan.access = text(remote, "access");
        if !["", "lan", "cloudflare", "dyndns", "reverse-proxy"].contains(&plan.access.as_str()) {
            return Err(format!("remote access: {}?", plan.access));
        }
        if plan.access == "dyndns" {
            let d = match remote.get("dyndns") {
                Some(Value::Object(m)) => m,
                _ => &empty,
            };
            let provider = match text(d, "provider") {
                p if p.is_empty() => "duckdns".to_string(),
                p => p,
            };
            if !DYNDNS_PROVIDERS.contains(&provider.as_str()) {
                return Err(format!("Dynamic DNS provider: {provider}?"));
            }
            let (domain, token, url) = (text(d, "domain"), text(d, "token"), text(d, "update_url"));
            if domain.is_empty() || token.is_empty() {
                return Err("Dynamic DNS needs the domain and the token".into());
            }
            if provider == "generic" && url.is_empty() {
                return Err("Dynamic DNS: the generic provider needs an update URL".into());
            }
            plan.dyndns = Some(DynDnsConfig {
                enabled: true,
                update_url: if provider == "generic" {
                    url
                } else {
                    String::new()
                },
                provider,
                token,
                domain,
                ..DynDnsConfig::default()
            });
        }
        let ssl = match remote.get("ssl") {
            Some(Value::Object(m)) => m,
            _ => &empty,
        };
        plan.ssl = match text(ssl, "mode").as_str() {
            "" | "off" => None,
            _ if env_pin("MOKURO_SSL_ENABLED").is_some() => {
                return Err("HTTPS is set by MOKURO_SSL_ENABLED here".into());
            }
            "self-signed" => Some(SslConfig {
                enabled: true,
                auto_cert: true,
                ..SslConfig::default()
            }),
            "files" if !local => {
                return Err(
                    "HTTPS: certificate files can be named only on the server itself (localhost); \
                     choose the self-signed certificate, or set the files later with `mokuro-bunko ssl enable`"
                        .into(),
                );
            }
            "files" => {
                let (cert, key) = (text(ssl, "cert_file"), text(ssl, "key_file"));
                for (label, p) in [("certificate", &cert), ("private key", &key)] {
                    // unmounted: TLS certificate and key files (config).
                    #[allow(clippy::disallowed_methods)]
                    let present = !p.is_empty() && std::path::Path::new(p).is_file();
                    if !present {
                        return Err(format!(
                            "HTTPS: the {label} file {p} does not exist on the server"
                        ));
                    }
                }
                Some(SslConfig {
                    enabled: true,
                    auto_cert: false,
                    cert_file: cert,
                    key_file: key,
                })
            }
            other => return Err(format!("HTTPS: {other}?")),
        };
        if let Some(Value::Array(list)) = remote.get("cors_origins") {
            for o in list.iter().filter_map(Value::as_str).map(str::trim) {
                if o.is_empty() {
                    continue;
                }
                if !(o.starts_with("http://") || o.starts_with("https://")) || o.ends_with('/') {
                    return Err(format!("{o}: an origin is http(s)://host[:port], no path"));
                }
                plan.cors.push(o.to_string());
            }
        }
        if has_machine && let Some(Value::Object(o)) = data.get("ocr") {
            let on = o.get("on").and_then(Value::as_bool).unwrap_or(false);
            let backend = match o.get("backend").and_then(Value::as_str) {
                None | Some("") => None,
                Some(b) if crate::admin::CHOOSABLE_BACKENDS.contains(&b) => Some(b.to_string()),
                Some(b) => return Err(format!("OCR backend: {b}?")),
            };
            plan.ocr = Some((on, backend));
        }
        match data.get("library") {
            None | Some(Value::Null) => {}
            Some(Value::Object(l)) => {
                let serve = match l.get("serve_readers") {
                    Some(Value::Bool(b)) => *b,
                    _ => return Err("library.serve_readers: true or false".into()),
                };
                let link = l
                    .get("link_progress")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                plan.readers = Some((serve, link));
            }
            Some(_) => return Err("library: an object".into()),
        }
        plan.processor = data
            .get("processor")
            .and_then(|p| p.get("create"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(plan)
    }

    /// The simple setup's limits: OCR on this machine, no readers, no remote access, no
    /// processor account (readers default to off).
    fn simple(
        &mut self,
        data: &serde_json::Map<String, Value>,
        has_machine: bool,
    ) -> Result<(), String> {
        if !has_machine {
            return Err("The simple setup needs OCR on this machine, which this build does not have: host a library instead".into());
        }
        if data.get("remote").is_some_and(|r| !r.is_null()) {
            return Err("remote: the simple setup sets up no remote access".into());
        }
        match self.readers {
            Some((true, _)) => {
                return Err("library.serve_readers: the simple setup serves no readers".into());
            }
            Some(_) => {}
            None => self.readers = Some((false, false)),
        }
        self.processor = false;
        Ok(())
    }

    fn apply(&self, c: &mut bunko_core::Config) -> Applied {
        let mut a = Applied::default();
        if let Some(d) = &self.dyndns {
            c.dyndns = d.clone();
            a.dyndns = true;
        }
        if let Some(ssl) = &self.ssl {
            c.ssl = ssl.clone();
            a.ssl = true;
        }
        for o in &self.cors {
            if !c.cors.allowed_origins.iter().any(|x| x == o) {
                c.cors.allowed_origins.push(o.clone());
            }
        }
        if let Some((on, backend)) = &self.ocr {
            if env_pin("MOKURO_OCR_LOCAL_PROCESSING").is_none() {
                c.ocr.local_processing = *on;
            }
            if let Some(b) = backend
                && env_pin("MOKURO_OCR_BACKEND").is_none()
                && *b != c.ocr.backend
            {
                c.ocr.backend = b.clone();
                a.backend_changed = true;
            }
        }
        match self.access.as_str() {
            "cloudflare" => a
                .notes
                .push("Start the Cloudflare tunnel in Connectivity.".into()),
            "reverse-proxy" => a.notes.push(format!(
                "Point your reverse proxy at port {}.",
                c.server.port
            )),
            _ => {}
        }
        a
    }
}

/// A processor account for the lite build's "Connect a processor" step: `processor`
/// (or `processor-2`, ...) with a random password, shown once in the wizard.
fn create_processor_account(db: &Database) -> Result<(String, String), DbError> {
    use base64::Engine as _;
    use rand::Rng as _;
    let mut bytes = [0u8; 18];
    rand::rng().fill_bytes(&mut bytes);
    let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    // Usernames are unique ignoring ASCII case (`insert_user`), so a `Processor` account
    // takes `processor` too: compare folded.
    let taken: std::collections::HashSet<String> = db
        .list_users(None)?
        .into_iter()
        .map(|u| u.username.to_ascii_lowercase())
        .collect();
    let name = std::iter::once("processor".to_string())
        .chain((2..100).map(|n| format!("processor-{n}")))
        .find(|n| !taken.contains(n))
        .unwrap_or_else(|| "processor-x".into());
    db.create_user(&name, &password, Role::Processor, UserStatus::Active, "")?;
    Ok((name, password))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is taken whatever its case (usernames are unique ignoring ASCII case), so
    /// a `Processor` account moves the picker on to `processor-2` instead of failing.
    #[test]
    fn the_processor_name_picker_skips_a_case_variant() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("bunko.db")).unwrap();
        db.create_user(
            "Processor",
            "a-long-password-1",
            Role::Registered,
            UserStatus::Active,
            "",
        )
        .unwrap();
        let (name, _) = create_processor_account(&db).unwrap();
        assert_eq!(name, "processor-2");
        db.create_user(
            "PROCESSOR-3",
            "a-long-password-1",
            Role::Registered,
            UserStatus::Active,
            "",
        )
        .unwrap();
        let (name, _) = create_processor_account(&db).unwrap();
        assert_eq!(name, "processor-4");
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            "x=1; mokuro_setup_session=abc ; y=2".parse().unwrap(),
        );
        assert_eq!(session_cookie(&h), Some("abc".into()));
        assert_eq!(
            form_value(b"a=1&code=ab+c%2D1", "code"),
            Some("ab c-1".into())
        );
        assert_eq!(form_value(b"codes=1", "code"), None);
    }

    #[test]
    fn codes_are_ten_unambiguous_characters() {
        let flag = SetupFlag::default();
        let shown = flag.issue_code();
        assert_eq!(shown.len(), 11);
        assert_eq!(&shown[5..6], "-");
        let raw = normalize_code(&shown);
        assert_eq!(raw.len(), CODE_LEN);
        assert!(raw.bytes().all(|b| ALPHABET.contains(&b)));
        assert!(!raw.contains(['I', 'L', 'O', 'U']));
        // 32 symbols x 10 = 50 bits; a new code each time.
        assert_ne!(normalize_code(&flag.issue_code()), raw);
        assert_eq!(normalize_code(" abc-de oIl "), "ABCDE011");
    }

    #[test]
    fn code_compare_and_limits() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        let flag = SetupFlag::default();
        let code = flag.issue_code();
        assert_eq!(flag.check_code("1.2.3.4", "nope"), Gate::Denied);
        assert_eq!(
            flag.check_code("1.2.3.4", &code.to_lowercase()),
            Gate::Allowed
        );
        for _ in 0..3 {
            assert_eq!(flag.check_code("1.2.3.4", "nope"), Gate::Denied);
        }
        // The sixth attempt is refused, even with the right code.
        assert!(matches!(
            flag.check_code("1.2.3.4", &code),
            Gate::Limited(_)
        ));
        // Others still get their tries.
        assert_eq!(flag.check_code("5.6.7.8", &code), Gate::Allowed);
    }

    /// An attacker's burst costs the attacker's tries only for a while: the right code
    /// works again once its tries came back.
    #[test]
    fn a_burst_does_not_stop_a_later_right_code() {
        let flag = SetupFlag::default();
        let code = flag.issue_code();
        let t0 = Instant::now();
        for i in 0..20 {
            let g = flag.check_code_at("6.6.6.6", "WRONGWRONG", t0 + Duration::from_millis(i));
            assert!(matches!(g, Gate::Denied | Gate::Limited(_)), "{g:?}");
        }
        assert!(matches!(
            flag.check_code_at("6.6.6.6", &code, t0 + Duration::from_secs(1)),
            Gate::Limited(_)
        ));
        // The same address, after a refill period: allowed again.
        assert_eq!(
            flag.check_code_at("6.6.6.6", &code, t0 + REFILL + Duration::from_secs(1)),
            Gate::Allowed
        );
    }

    /// Wrong codes spread over many addresses never lock setup: they replace the code
    /// (the old one stops working, the new one works).
    #[test]
    fn many_wrong_codes_rotate_the_code_instead_of_locking() {
        let flag = SetupFlag::default();
        let old = flag.issue_code();
        let t0 = Instant::now();
        for i in 0..ROTATE_AFTER {
            let ip = format!("10.1.{}.{}", i / 200, i % 200);
            assert_eq!(flag.check_code_at(&ip, "WRONGWRONG", t0), Gate::Denied);
        }
        let new = format_code(flag.0.code.lock().as_deref().unwrap());
        assert_ne!(normalize_code(&new), normalize_code(&old), "rotated");
        assert_eq!(flag.check_code_at("192.0.2.9", &old, t0), Gate::Denied);
        assert_eq!(flag.check_code_at("192.0.2.10", &new, t0), Gate::Allowed);
    }

    /// The limiter forgets addresses: bounded however many there are.
    #[test]
    fn the_limiter_stays_bounded() {
        let mut l = Limiter::default();
        let now = Instant::now();
        for i in 0..10_000u32 {
            let ip = std::net::Ipv4Addr::from(0x0a00_0000 + i).to_string();
            let _ = l.attempt(&ip, now);
            assert!(l.per_ip.len() <= MAX_TRACKED);
        }
        assert!(l.per_ip.len() <= MAX_TRACKED);
        // A new address still gets its tries.
        assert!(l.attempt("192.0.2.1", now).is_ok());
    }

    #[test]
    fn limiter_keys() {
        let c = |ip: &str| Client {
            peer: "203.0.113.5".parse().unwrap(),
            ip: ip.into(),
            peer_known: true,
            https: false,
            in_app: false,
        };
        assert_eq!(limit_key(&c("203.0.113.5")), "203.0.113.5");
        // Not an address (a trusted proxy's odd header): the peer.
        assert_eq!(limit_key(&c("not-an-ip")), "203.0.113.5");
        // IPv6 by its /64.
        assert_eq!(
            limit_key(&c("2001:db8:1:2:aaaa::1")),
            limit_key(&c("2001:db8:1:2:bbbb::9"))
        );
    }

    #[test]
    fn completion_ends_the_code_and_the_sessions() {
        let flag = SetupFlag::default();
        let code = flag.issue_code();
        let s = flag.new_session();
        assert!(flag.session_valid(&s));
        assert!(!flag.session_valid("other"));
        flag.mark_complete();
        assert!(!flag.has_code());
        assert!(!flag.session_valid(&s));
        assert_eq!(flag.check_code("9.9.9.9", &code), Gate::Denied);
    }
}
