//! The WebDAV driver (spec §5.3, §5.7, §6; research `prov-webdav`): hand-rolled on
//! reqwest + quick-xml, Basic auth.
//!
//! **Ids.** A pid is the decoded path relative to the folder URL (`<url>/<folder>/`),
//! `""` being the folder itself; a move changes it (`caps.path_ids`). Every href a
//! server returns is percent-decoded and must lie under the folder URL, anything else is
//! ignored. The root named like the folder's last segment is the folder itself (pid
//! `""`); any other root name is a child of it.
//!
//! **Names.** The segments of a pid are names as Bunko shows them ([`mark`]); an address
//! holds the server's own bytes again. What a mark turns back to is checked once more
//! ([`path_name`]) before it goes into an address: never a `/`, never `.` or `..`, not
//! beside a `\` either. An entry with such a name is not listed.
//!
//! **Versions.** `version` = `cver` = `getetag` (or `<lastmod ms>-<size>` without one);
//! `pin` = the ETag when it is strong and the probe showed `If-Match` is honoured.
//!
//! **Weak tags.** Apache marks the tag of a file written within the last second as weak,
//! `W/"x"`, and gives `"x"` later: until then the file can change again and keep its tag.
//! The mark stays in the version, as listed. A weak tag is good for one thing, to know a
//! file Bunko wrote by it (`state.rs`, "Weak tags"), and is not trusted where the bytes
//! have to be the ones meant:
//! - conditional writes: `If-Match` compares strongly, so no weak tag ever meets it. A
//!   server whose probe file has one is sent no `If-Match` at all;
//! - ranges and pins: such a version has no pin, so a read is checked with a stat after
//!   it, and the tag without the mark is another version there;
//! - what was read before: a listing that shows the tag without the mark brings a change,
//!   and the file is read again;
//! - the proof that a file is Bunko's own before it is deleted for good.
//!
//! **Change feed.** WebDAV has none that every server serves, so the cursor is a
//! generation of a snapshot (pid → version, is_dir) persisted in
//! `<state_dir>/webdav-snapshot.json`. [`Backend::changes`] re-lists the tracked roots
//! (Depth: infinity, or Depth 1 into the folders whose ETag changed when the probe showed
//! that nested and in-place writes propagate to ancestor ETags, else every folder) and
//! diffs against the snapshot. The snapshot of the cursor passed in is kept until the
//! caller moves on to the returned cursor, so a repeated call (delivery is at least
//! once) diffs from the same base again.
//!
//! What the index holds and no listing has shown yet (a file Bunko just wrote) joins the
//! snapshot before the comparison (`held.rs`), so that its removal is reported too. What
//! Bunko removed itself ([`Backend::removed`]) counts as changed there: put back with the
//! ETag it had, it is named again. With Depth 1 the folders above both are listed even when
//! their ETags are the old ones.
//!
//! **Listings cut short.** A server that gives up on a listing part-way has already
//! sent its 207. Go's `x/net/webdav` (rclone's `serve webdav`, and most Go servers)
//! does so when an entry vanishes between its readdir and its stat, which Bunko's own
//! staged uploads make happen: it leaves out everything it had not reached, closes the
//! multistatus and writes the text of the 500 after it. Two rules keep such an answer
//! from reading as a folder that lost its contents:
//! - a body that is not one whole multistatus fails the call (`xml::ParseError`), for
//!   every listing and every stat;
//! - an entry a listing no longer shows is a removal only once the server confirms it.
//!   [`Backend::changes`] asks for the top of each subtree that went missing (PROPFIND
//!   Depth 0; what went with a missing folder is not asked about, and neither is a
//!   name the listing shows in another spelling, which a server that folds case would
//!   still answer for). One that is still there means the listing was cut short: it is
//!   taken again, and after [`LIST_ATTEMPTS`] the call fails as transient with nothing
//!   reported and the cursor where it was. An answer about another entry ([`answers_for`])
//!   is not one that says it is still there. An entry no listing has ever shown (`held.rs`)
//!   says nothing about the listing if it is there: a server can hide a name. It stays in
//!   the index, and the driver lets go of it.
//!
//! A full listing ([`Backend::list_all`]) has nothing to compare against here: the
//! feed confirms what its sweep would remove the same way (`feed.rs`, FULL_SYNC).
//!
//! **Writes.** A name stands for a whole file, so the bytes go to a temporary name
//! ([`temp_name`]) first and a MOVE (`Overwrite: T` for a replace, `F` for a create) puts them
//! in place ([`WebDavBackend::put_in_place`]). Right before it, a replace with `if_cver` looks
//! whether that is still the version there. One PUT under the file's own name, with
//! `If-None-Match: *` or `If-Match` where the probe saw them honoured, is left for a server
//! whose MOVE is of no use, for the lease marker (the condition decides who has the lease),
//! for the Status fast path ([`Backend::overwrite`], queue file v2 §6.6) and for a name its
//! MOVE does not keep ([`WebDavBackend::reaches`]; without conditions Bunko looks at what is
//! there first).
//!
//! Every write ends with a PROPFIND Depth 0 of the target (a PUT response may lack an
//! ETag), except on the Status fast path: a PUT with `If-Match` whose answer's `ETag` the
//! probe saw read as the listing's `getetag` ([`PutEtag`]) is its own version, so that
//! write is one request.
//!
//! A MOVE or DELETE answered 207 is done only when nothing is left where the node was.
//!
//! **Before the first request.** A driver made by [`WebDavBackend::new`] has not asked the
//! server anything. The first request of any call runs the capability probe before it goes
//! out; while the probe fails, so does every call, with the probe's error, and nothing else
//! is sent. Until then the caps are the least there is, which every server fits.
//!
//! **Folders and their final `/`.** Some servers want it in a folder's address (Apache
//! redirects to it, nginx answers 409 or 400), and what the others do with the short
//! address is theirs. So a DELETE, MOVE or COPY goes out with the short one, and once more
//! with the `/` (in the `Destination` too) when the server refused the first and shows a
//! folder there. A DELETE or MOVE that was asked for as a file's ([`Backend::trash`],
//! [`Backend::delete_permanent`], [`Backend::update`]) is never sent again like that: it
//! fails, and the folder stays. A DELETE answered 409 is a refusal, not a missing node.
//!
//! **Refusals.** A 401 is about the sign-in; a 403 is about the item asked for, and a
//! server gives it for one folder the account may not write to. So a 403 stops the store
//! ([`BErr::AuthRevoked`]) only when the library folder itself refuses too, which one
//! PROPFIND Depth 0 of it tells (`refused`); otherwise it is a transient failure of that
//! call alone. A 405 for a PUT is what a folder in the file's place answers (RFC 4918
//! §9.7.2), but some servers also answer it for a full disk or a read-only folder: it is a
//! name conflict only when a folder is found there, else a transient failure (`not_put`).

mod probe;
mod xml;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use reqwest::{Method, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backend::{
    AccountInfo, BErr, Backend, BackendCaps, ChangeItem, ChangePage, Cursor, Held, OpCtx, Pid,
    RNode, RemoteBody, ServerTime, Unlisted, UploadSource, UploadTarget,
};
use crate::held::{Told, never_listed, outdate};
use crate::names::{answers_for, fold_path_pid, is_path_name, mark, path_name};
use crate::ready::Ready;
use crate::status::MARKER_NAME;

pub use probe::{Probe, PutEtag};
use xml::DavEntry;

/// Path segment characters sent unescaped (RFC 3986 unreserved).
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The refusal for a Bunko server as the backend (D15).
pub const BUNKO_BACKEND_REFUSED: &str = "That server is a Bunko library: connect Mokuro Reader to it directly, or make this machine its processor.";

const SNAPSHOT_FILE: &str = "webdav-snapshot.json";

/// The version of a folder the server gives no ETag.
const DIR_NO_ETAG: &str = "dir";

/// How often [`Backend::changes`] takes a listing before it gives up on one that keeps
/// coming back cut short.
const LIST_ATTEMPTS: u32 = 3;
/// The pause before the listing is taken again (times the attempt): whatever vanished
/// under the server's walk, a staged upload of ours say, is usually done by then.
const LIST_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// The error for a file or folder that the server has locked.
const LOCKED: &str = "locked (423)";

/// How often a staged file is moved into place before the upload fails.
const MOVE_ATTEMPTS: u32 = 3;
/// How long the last pause is while a server is still copying a staged file into place. They
/// start at [`LIST_RETRY_PAUSE`] and double, and start again whenever the copy has grown.
const COPY_PAUSE_MAX: Duration = Duration::from_secs(16);
/// A file written longer ago than this is none that the server is still copying into place.
const COPY_AGE: Duration = Duration::from_secs(600);

/// How often leftovers of uploads are looked at, and how old one is that nobody uses any
/// more, another Bunko neither ([`WebDavBackend::sweep_leftovers`]).
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
const LEFTOVER_AGE: Duration = Duration::from_secs(24 * 3600);

/// How the error for a listing the server cut short starts.
const CUT_SHORT: &str = "the server cut a listing short";

/// The error for a listing that is not the folder's contents: transient, the next
/// attempt lists again.
fn cut_short(why: impl std::fmt::Display) -> BErr {
    BErr::Transient(format!("{CUT_SHORT}: {why}"))
}

fn is_cut_short(e: &BErr) -> bool {
    matches!(e, BErr::Transient(m) if m.starts_with(CUT_SHORT))
}

/// The time a request of the capability probe has by default. A server that takes it and
/// never answers counts as one that cannot be reached.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// How to reach the WebDAV library.
#[derive(Clone, Default)]
pub struct WebDavConfig {
    /// The server URL (`https://host/remote.php/dav/files/user/`).
    pub url: String,
    pub username: String,
    pub password: String,
    /// The folder under `url` this backend is confined to (usually `mokuro-reader`;
    /// may be empty or several segments).
    pub folder: String,
    /// Accept `http://` (Basic auth in the clear).
    pub allow_http: bool,
    /// Accept a Bunko server as the backend (tests only, D15).
    pub allow_bunko_backend_for_tests: bool,
    /// Where the change-feed snapshot lives.
    pub state_dir: PathBuf,
    /// Never use `If-Match` / `If-None-Match`, whatever the probe found (tests, and
    /// servers that misreport them).
    pub disable_cas: bool,
    /// How long a request of the capability probe may take ([`PROBE_TIMEOUT`]).
    pub probe_timeout: Option<Duration>,
}

impl std::fmt::Debug for WebDavConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebDavConfig")
            .field("url", &redact_userinfo(&self.url))
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("folder", &self.folder)
            .field("allow_http", &self.allow_http)
            .field(
                "allow_bunko_backend_for_tests",
                &self.allow_bunko_backend_for_tests,
            )
            .field("state_dir", &self.state_dir)
            .field("disable_cas", &self.disable_cas)
            .field("probe_timeout", &self.probe_timeout)
            .finish()
    }
}

/// One generation of the change-feed snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Generation {
    gen_no: u64,
    roots: Vec<Pid>,
    /// pid → (version, is_dir), the roots included.
    entries: BTreeMap<Pid, (String, bool)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapFile {
    /// Changes whenever a new feed starts, so cursors of an older one never match.
    epoch: String,
    base: Generation,
    /// The generation the last `changes` call returned, until the caller uses it.
    next: Option<Generation>,
    /// The staged uploads the listings showed ([`is_temp_name`]). A folder that did not
    /// change is not listed again: they are kept here until they are gone.
    #[serde(default)]
    left: BTreeSet<Pid>,
}

/// What a PUT's answer says about the version it made.
struct PutReply {
    /// The `ETag` header as sent.
    etag: Option<String>,
    /// `Last-Modified`, else the server's `Date`.
    mtime_ms: i64,
}

/// A WebDAV server as a [`Backend`].
pub struct WebDavBackend {
    client: reqwest::Client,
    /// `scheme://authority`.
    origin: String,
    /// Decoded path segments of the folder URL.
    base: Vec<String>,
    username: String,
    password: String,
    state_dir: PathBuf,
    disable_cas: bool,
    allow_bunko: bool,
    probe_timeout: Duration,
    /// The capability probe has run ([`WebDavBackend::ready`]).
    ready: Ready<()>,
    probe: RwLock<Probe>,
    caps: RwLock<BackendCaps>,
    /// The roots last located, created or listed (what the snapshot covers).
    roots: Mutex<Vec<Pid>>,
    snap: tokio::sync::Mutex<Option<SnapFile>>,
    /// What the index holds and what Bunko removed, for the next comparison.
    told: Told,
    /// The kinds of names the server keeps, once a new name needed the answer
    /// ([`probe::names`]). Locked while the probe runs: it runs once.
    names: tokio::sync::Mutex<Option<probe::NameKinds>>,
    /// The staged uploads of any Bunko that listings showed, and those of this one that
    /// stayed, for `SnapFile::left`.
    left: Mutex<BTreeSet<Pid>>,
    /// Those among them that nobody will ask for: of any age, the sweep removes them.
    dropped: Mutex<HashSet<Pid>>,
    /// Does a MOVE get a file to a name with these signs ([`probe::signs`]), in the path of its
    /// folder and in its own name? Asked once a path needs the answer, and locked meanwhile.
    lands: tokio::sync::Mutex<HashMap<[String; 2], bool>>,
    /// Shared by every upload that has a temporary name now.
    staging: tokio::sync::RwLock<()>,
    /// When the leftovers were looked at last.
    swept: Mutex<Option<Instant>>,
}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

tokio::task_local! {
    /// Set while a probe runs: its requests do not wait for [`WebDavBackend::ready`]. `true`:
    /// one that the server has not answered goes again ([`probe::send`]).
    static PROBING: bool;
}

fn unique_token() -> String {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{t:x}{:x}{:x}",
        std::process::id(),
        UNIQUE.fetch_add(1, Ordering::Relaxed)
    )
}

/// An entity-tag for a conditional header: some servers list `getetag` unquoted.
fn quote_tag(t: &str) -> String {
    if t.starts_with('"') || t.starts_with("W/") || t == "*" {
        t.to_string()
    } else {
        format!("\"{t}\"")
    }
}

fn method(m: &str) -> Method {
    Method::from_bytes(m.as_bytes()).expect("a valid method token")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A transport failure, without the request's address (the URL can name a private
/// server, and the string ends up in logs and in the admin UI).
fn net_err(e: reqwest::Error) -> BErr {
    BErr::Transient(format!("network: {}", e.without_url()))
}

fn retry_after(resp: &Response) -> Option<Duration> {
    let v = resp.headers().get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let at = httpdate::parse_http_date(v).ok()?;
    Some(at.duration_since(SystemTime::now()).unwrap_or_default())
}

/// The error a non-2xx answer means (spec §5.11 and the research's G). For a 403 ask
/// [`WebDavBackend::checked`], which looks at the library folder first.
fn status_err(resp: &Response) -> BErr {
    let s = resp.status();
    match s.as_u16() {
        401 => BErr::AuthExpired,
        403 => BErr::AuthRevoked,
        404 | 410 => BErr::NotFound,
        // A missing parent (MKCOL, PUT, MOVE destination). [`WebDavBackend::delete`] has its
        // own answer for it.
        409 => BErr::NotFound,
        412 => BErr::PreconditionFailed,
        413 => BErr::TooLarge,
        423 => BErr::Transient(LOCKED.into()),
        429 => BErr::Throttled(retry_after(resp)),
        503 => match retry_after(resp) {
            Some(d) => BErr::Throttled(Some(d)),
            None => BErr::Transient("service unavailable (503)".into()),
        },
        507 => BErr::StorageFull,
        408 => BErr::Transient("request timeout (408)".into()),
        c if s.is_server_error() => BErr::Transient(format!("server error ({c})")),
        c if s.is_redirection() => BErr::Fatal(format!(
            "the server redirected ({c}) to {}; use the final URL",
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("?")
        )),
        c => BErr::Fatal(format!("unexpected answer {c}")),
    }
}

fn server_time(resp: &Response) -> ServerTime {
    let ms = resp
        .headers()
        .get("date")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| httpdate::parse_http_date(v).ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(now_ms);
    ServerTime(ms)
}

fn http_date_ms(s: &str) -> Option<i64> {
    let t = httpdate::parse_http_date(s.trim()).ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

fn rfc3339_ms(s: &str) -> Option<i64> {
    let t = time::OffsetDateTime::parse(s.trim(), &time::format_description::well_known::Rfc3339)
        .ok()?;
    Some((t.unix_timestamp_nanos() / 1_000_000) as i64)
}

/// May a server answer this for a folder only because its address has no final `/`?
fn wants_slash(s: StatusCode) -> bool {
    s.is_redirection() || matches!(s.as_u16(), 400 | 405 | 409)
}

/// `a/b/c` -> (`a/b`, `c`); `c` -> (``, `c`).
fn split_pid(pid: &str) -> (&str, &str) {
    match pid.rsplit_once('/') {
        Some((p, n)) => (p, n),
        None => ("", pid),
    }
}

fn join_pid(parent: &str, name: &str) -> Pid {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

/// The bytes a disk allows for a name.
const LONGEST_NAME: usize = 255;

/// The server's own name behind a shown one.
fn own_name(name: &str) -> Result<Vec<u8>, BErr> {
    path_name(name).ok_or(BErr::InvalidName)
}

/// Is `pid` inside `root` (or the root itself)?
fn under(pid: &str, root: &str) -> bool {
    root.is_empty()
        || pid == root
        || (pid.len() > root.len() && pid.starts_with(root) && pid.as_bytes()[root.len()] == b'/')
}

/// Bunko's own transient names: probe leftovers and staged uploads. Never listed.
fn is_internal(pid: &str) -> bool {
    pid.split('/').any(|s| {
        s.starts_with(".bunko-probe-")
            || (s.starts_with('.') && s.ends_with(".tmp") && s.contains(".bunko-"))
    })
}

/// A file name safe for the staging name.
fn sanitize_op(op: &str) -> String {
    let s: String = op
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if s.is_empty() { unique_token() } else { s }
}

/// The name an upload to `dest` (a pid) has on the server until it is whole. It does not
/// grow with the file's own name, which may be as long as a name can be there. Each file
/// has another one, whichever Bunko counts the ops, and a new try of an op the same.
fn temp_name(dest: &str, op: &str) -> String {
    let file = hex::encode(&Sha256::digest(dest.as_bytes())[..8]);
    format!(".bunko-{file}-{}.tmp", sanitize_op(op))
}

/// Is `name` letter for letter one that Bunko gives an upload: [`temp_name`]'s, or
/// `.<name>.bunko-<op>.tmp` as earlier versions had it?
fn is_temp_name(name: &str) -> bool {
    let Some(name) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".tmp")) else {
        return false;
    };
    let op = match name
        .strip_prefix("bunko-")
        .and_then(|n| n.split_at_checked(16))
    {
        Some((file, op)) if file.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) => {
            op.strip_prefix('-')
        }
        _ => name
            .rsplit_once(".bunko-")
            .and_then(|(file, op)| (!file.is_empty()).then_some(op)),
    };
    op.is_some_and(|op| !op.is_empty() && sanitize_op(op) == op)
}

/// Skip `skip` bytes, then pass at most `take` (a server that answered a Range request
/// with the whole body).
fn body_stream(resp: Response, skip: u64, take: Option<u64>) -> RemoteBody {
    let s = resp
        .bytes_stream()
        .map(|r| r.map_err(|e| std::io::Error::other(e.without_url())));
    if skip == 0 && take.is_none() {
        return Box::pin(s);
    }
    Box::pin(
        s.scan((skip, take), |(skip, take), item| {
            let out = match item {
                Err(e) => Some(Some(Err(e))),
                Ok(_) if *take == Some(0) => None,
                Ok(mut b) => {
                    if *skip > 0 {
                        let n = (*skip).min(b.len() as u64);
                        b = b.slice(n as usize..);
                        *skip -= n;
                    }
                    if let Some(t) = take.as_mut() {
                        if b.len() as u64 > *t {
                            b.truncate(*t as usize);
                        }
                        *t -= b.len() as u64;
                    }
                    Some((!b.is_empty()).then_some(Ok(b)))
                }
            };
            futures_util::future::ready(out)
        })
        .filter_map(futures_util::future::ready),
    )
}

fn caps_from(p: &Probe, disable_cas: bool) -> BackendCaps {
    let cas = !disable_cas && p.strong_etags;
    let cas_overwrite = cas && p.if_match;
    BackendCaps {
        cas_create: !disable_cas && p.if_none_match,
        cas_overwrite,
        // A plain PUT can be listed mid-write; Bunko's is staged (X-Mokuro-Put), and
        // everywhere else a replace goes through a temporary name and a MOVE, if there is one.
        atomic_replace: p.bunko || p.moves || !cas_overwrite,
        server_copy: true,
        range: p.range,
        pinned_read: cas_overwrite,
        push: false,
        hash_kind: p.hash_kind,
        mtime_granularity_ns: 1_000_000_000,
        simple_upload_max: u64::MAX,
        chunk_multiple: 1,
        path_ids: true,
        duplicate_names: false,
        // An ETag (often the host's mtime and size), or `<lastmod ms>-<size>`.
        content_versions: false,
        trash_is_final: true,
    }
}

/// Is `authority` (`host[:port]` of a URL) a loopback host: `localhost`, an address in
/// 127.0.0.0/8, or `::1`? A WebDAV server there is reached without leaving this
/// machine, so plain `http://` exposes no password on a network and needs no
/// `allow_http`. Anything with userinfo, or any other host, is not.
pub fn is_loopback_authority(authority: &str) -> bool {
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, tail))
                if tail.is_empty()
                    || tail
                        .strip_prefix(':')
                        .is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit())) =>
            {
                h
            }
            _ => return false,
        }
    } else {
        match authority.split_once(':') {
            Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some(_) => return false,
            None => authority,
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        return v4.is_loopback();
    }
    host.parse::<std::net::Ipv6Addr>()
        .is_ok_and(|v6| v6 == std::net::Ipv6Addr::LOCALHOST)
}

impl WebDavBackend {
    /// [`WebDavBackend::new`], and the server's answer to the capability probe: refuses a
    /// Bunko server too.
    pub async fn connect(cfg: WebDavConfig) -> Result<Self, BErr> {
        let backend = Self::new(cfg)?;
        backend.ready().await?;
        Ok(backend)
    }

    /// Check the URL and refuse what the config does not allow (`http://`). Sends nothing:
    /// the server is asked by [`WebDavBackend::ready`], or by the first call.
    pub fn new(cfg: WebDavConfig) -> Result<Self, BErr> {
        let url = cfg.url.trim();
        let (scheme, rest) = url
            .split_once("://")
            .ok_or_else(|| BErr::Fatal(format!("not a URL: {}", redact_userinfo(url))))?;
        if rest.contains(['?', '#']) {
            return Err(BErr::Fatal("the WebDAV URL may not have a query".into()));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        match scheme.to_ascii_lowercase().as_str() {
            "https" => {}
            "http" if cfg.allow_http => {}
            // A server on this machine: its http never leaves the host.
            "http" if is_loopback_authority(authority) => {}
            "http" => {
                return Err(BErr::Fatal(
                    "refusing http:// (the password would travel in the clear); use https:// or allow plain http".into(),
                ));
            }
            other => return Err(BErr::Fatal(format!("unsupported URL scheme {other}"))),
        }
        if authority.contains('@') {
            return Err(BErr::Fatal(
                "the WebDAV URL may not carry a username or password; set them in the WebDAV settings".into(),
            ));
        }
        if authority.is_empty() {
            return Err(BErr::Fatal(format!("no host in {}", redact_userinfo(url))));
        }
        let mut base = Vec::new();
        for seg in path.split('/').chain(cfg.folder.split('/')) {
            if seg.is_empty() {
                continue;
            }
            let seg = percent_decode_str(seg)
                .decode_utf8()
                .map_err(|_| BErr::Fatal("the URL path is not UTF-8".into()))?
                .into_owned();
            if seg == "." || seg == ".." {
                return Err(BErr::Fatal("the URL path may not contain . or ..".into()));
            }
            base.push(seg);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(300))
            .user_agent(concat!("mokuro-bunko/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| BErr::Fatal(format!("http client: {e}")))?;
        Ok(WebDavBackend {
            client,
            origin: format!("{}://{authority}", scheme.to_ascii_lowercase()),
            base,
            username: cfg.username,
            password: cfg.password,
            state_dir: cfg.state_dir,
            disable_cas: cfg.disable_cas,
            allow_bunko: cfg.allow_bunko_backend_for_tests,
            probe_timeout: cfg.probe_timeout.unwrap_or(PROBE_TIMEOUT),
            ready: Ready::default(),
            probe: RwLock::new(Probe::default()),
            caps: RwLock::new(caps_from(&Probe::default(), true)),
            roots: Mutex::new(Vec::new()),
            snap: tokio::sync::Mutex::new(None),
            told: Told::default(),
            names: tokio::sync::Mutex::new(None),
            left: Mutex::default(),
            dropped: Mutex::default(),
            lands: Default::default(),
            staging: tokio::sync::RwLock::default(),
            swept: Mutex::default(),
        })
    }

    /// Run the capability probe, unless the server has answered it before.
    pub fn ready(&self) -> Pin<Box<dyn Future<Output = Result<(), BErr>> + Send + '_>> {
        Box::pin(async move {
            let ask = PROBING.scope(false, async {
                let p = probe::run(self).await?;
                self.set_probe(p);
                Ok(())
            });
            self.ready.get_or_ask(ask).await.map(|_| ())
        })
    }

    /// [`Self::ready`], for a call that has to wait for it.
    async fn probed(&self) -> Result<(), BErr> {
        self.ready().await.map_err(|e| match e {
            // The same password would be sent again with every call: stop them all.
            BErr::AuthExpired => BErr::AuthRevoked,
            e => e,
        })
    }

    /// The library folder is there. Where the probe had nowhere to write, before somebody made
    /// it, it runs again.
    async fn probe_new_folder(&self) -> Result<(), BErr> {
        if !self.probe.read().folder_exists {
            let p = PROBING.scope(false, probe::run(self)).await?;
            self.set_probe(p);
        }
        Ok(())
    }

    /// What the capability probe found.
    pub fn probe(&self) -> Probe {
        self.probe.read().clone()
    }

    fn set_probe(&self, p: Probe) {
        tracing::info!(?p, "webdav capability probe");
        if !p.moves && (p.if_match || p.if_none_match) {
            tracing::warn!(
                "webdav: Bunko does not move files into place on this server; others can see a \
                 file there while it is still being uploaded"
            );
        }
        *self.caps.write() = caps_from(&p, self.disable_cas);
        *self.probe.write() = p;
    }

    /// May a new file or folder be called `name` (the bytes the server would get)?
    ///
    /// On a server that runs on Windows a `:` can open another stream of a file and a
    /// `\` can lead into another folder; others refuse such a name or change it. One that is
    /// longer than most disks allow makes some answer with an error and then break off
    /// every listing of the folder for a while. So such a name, and one with a control
    /// character or a byte that is not UTF-8, is refused until the server has been seen to
    /// keep names like it ([`probe::names`], asked once per connection). One that ends in
    /// `:$DATA` is always refused: on Windows it is another way to write the name before it.
    async fn keeps_name(&self, name: &[u8]) -> Result<(), BErr> {
        const STREAM: &[u8] = b":$DATA";
        let kinds = probe::NameKinds::of(name);
        if kinds.is_empty() {
            return Ok(());
        }
        if name.len() >= STREAM.len()
            && name[name.len() - STREAM.len()..].eq_ignore_ascii_case(STREAM)
        {
            return Err(BErr::InvalidName);
        }
        let mut slot = self.names.lock().await;
        let kept = match *slot {
            Some(kept) => kept,
            None => *slot.insert(probe::names(self).await?),
        };
        if kinds.within(kept) {
            Ok(())
        } else {
            Err(BErr::InvalidName)
        }
    }

    /// The encoded absolute path of `pid` (a trailing slash for a collection), with the
    /// server's own names in it; [`BErr::InvalidName`] for a pid no listing gives.
    fn path_of(&self, pid: &str, dir: bool) -> Result<String, BErr> {
        let mut out = String::new();
        for seg in &self.base {
            out.push('/');
            out.extend(percent_encode(seg.as_bytes(), SEGMENT));
        }
        for seg in pid.split('/').filter(|s| !s.is_empty()) {
            out.push('/');
            out.extend(percent_encode(&own_name(seg)?, SEGMENT));
        }
        if dir || out.is_empty() {
            out.push('/');
        }
        Ok(out)
    }

    fn url(&self, pid: &str, dir: bool) -> Result<String, BErr> {
        Ok(format!("{}{}", self.origin, self.path_of(pid, dir)?))
    }

    /// What a `Destination` header calls `pid`: its URL, or the path alone.
    fn destination(&self, pid: &str, dir: bool, by_path: bool) -> Result<String, BErr> {
        match by_path {
            true => self.path_of(pid, dir),
            false => self.url(pid, dir),
        }
    }

    /// Does the path of the library folder itself have a sign that a MOVE may not keep? Then
    /// no MOVE asks: it could end beside the library.
    fn signed_base(&self) -> bool {
        let signed = |seg: &String| !probe::signs(&mark(seg.as_bytes())).is_empty();
        self.base.iter().any(signed)
    }

    /// Can a MOVE get a file to `pid`, with the signs in it? The server is asked once about the
    /// same signs in the same places ([`probe::lands`]).
    async fn reaches(&self, pid: &str) -> Result<bool, BErr> {
        let (dir, name) = split_pid(pid);
        let signs = [probe::signs(dir), probe::signs(name)];
        if signs == ["", ""] || self.signed_base() {
            return Ok(true);
        }
        let mut lands = self.lands.lock().await;
        if let Some(there) = lands.get(&signs) {
            return Ok(*there);
        }
        self.probed().await?;
        // Boxed, as in `upload`: too large for the stack of a caller.
        let there = match Box::pin(PROBING.scope(true, probe::lands(self, &signs))).await {
            // Bunko may not write where it asks. That says nothing about the signs.
            Err(BErr::AuthRevoked) => return Ok(false),
            r => r?,
        };
        lands.insert(signs, there);
        Ok(there)
    }

    /// The pid an href names, or `None` when it is outside the folder (or not a path).
    pub(crate) fn pid_from_href(&self, href: &str) -> Option<Pid> {
        let path = if let Some((scheme, rest)) = href.split_once("://") {
            // An absolute href must name our own server.
            let slash = rest.find('/')?;
            let origin = format!("{scheme}://{}", &rest[..slash]);
            if !origin.eq_ignore_ascii_case(&self.origin) {
                return None;
            }
            &rest[slash..]
        } else if href.starts_with('/') {
            href
        } else {
            return None;
        };
        let path = path.split(['?', '#']).next().unwrap_or("");
        let mut segs: Vec<Vec<u8>> = Vec::new();
        for raw in path.split('/').filter(|s| !s.is_empty()) {
            // A decoded segment is one name. One that would read as more in an address
            // (`%2F`, `..`) is refused, so no pid leads elsewhere than its entry.
            let seg: Vec<u8> = percent_decode_str(raw).collect();
            if !is_path_name(&seg) {
                return None;
            }
            segs.push(seg);
        }
        if segs.len() < self.base.len() {
            return None;
        }
        let (base, rest) = segs.split_at(self.base.len());
        // Case-insensitive hosts may answer in another spelling of the folder path.
        let same = self.base.iter().zip(base).all(|(a, b)| {
            a.as_bytes() == b
                || std::str::from_utf8(b).is_ok_and(|b| a.to_lowercase() == b.to_lowercase())
        });
        if !same {
            return None;
        }
        let rest: Vec<String> = rest.iter().map(|s| mark(s)).collect();
        Some(rest.join("/"))
    }

    fn node_from(&self, e: &DavEntry) -> Option<RNode> {
        if e.failed {
            return None;
        }
        let pid = self.pid_from_href(&e.href)?;
        let (parent, name) = if pid.is_empty() {
            let root = self.base.last().map(|l| mark(l.as_bytes()));
            (None, root.unwrap_or_default())
        } else {
            let (p, n) = split_pid(&pid);
            (Some(p.to_string()), n.to_string())
        };
        let base_mtime_ms = e
            .last_modified
            .as_deref()
            .and_then(http_date_ms)
            .unwrap_or(0);
        let size = if e.is_dir { 0 } else { e.size.unwrap_or(0) };
        let version = match &e.etag {
            Some(t) => t.clone(),
            // A folder's last-modified is no change token (virtual folders report *now*).
            None if e.is_dir => DIR_NO_ETAG.to_string(),
            None => format!("{base_mtime_ms}-{size}"),
        };
        let strong = e.etag.as_deref().is_some_and(|t| !t.starts_with("W/"));
        let pinned = self.caps.read().pinned_read;
        Some(RNode {
            pid,
            parent,
            name_raw: name.into_bytes(),
            is_dir: e.is_dir,
            size,
            base_mtime_ms,
            created_ms: e.creation_date.as_deref().and_then(rfc3339_ms).unwrap_or(0),
            cver: version.clone(),
            pin: (!e.is_dir && strong && pinned).then(|| version.clone()),
            version,
            hash: if e.is_dir {
                None
            } else {
                e.checksums.as_deref().and_then(xml::best_checksum)
            },
            trashed: false,
        })
    }

    async fn send(
        &self,
        m: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<reqwest::Body>,
    ) -> Result<Response, BErr> {
        let probing = PROBING.try_with(|again| *again).ok();
        if self.ready.get().is_none() && probing.is_none() {
            self.probed().await?;
        }
        let mut req = self
            .client
            .request(method(m), url)
            .basic_auth(&self.username, Some(&self.password));
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        tracing::trace!(m, url, "webdav request");
        if let Some(again) = probing {
            // A DELETE asks nothing.
            if again && m != "DELETE" {
                // Boxed: it is on the stack of every call of the driver otherwise.
                return Box::pin(probe::send(self, m, req)).await;
            }
            // Every call waits for the probe, and it sends only small things.
            req = req.timeout(self.probe_timeout);
        }
        req.send().await.map_err(net_err)
    }

    /// The response to a call for `item` when it is a success, else the error it means.
    async fn checked(&self, resp: Response, item: &str) -> Result<Response, BErr> {
        if resp.status().is_success() {
            return Ok(resp);
        }
        let e = status_err(&resp);
        drop(resp);
        Err(match e {
            BErr::AuthRevoked => self.refused(item).await,
            e => e,
        })
    }

    /// What a 403 for `item` means: a lost sign-in only when the library folder refuses
    /// too. A fault during that look says nothing about the sign-in. The message names
    /// the item: only the log and an admin read it.
    async fn refused(&self, item: &str) -> BErr {
        let url = match self.url("", true) {
            Ok(url) => url,
            Err(e) => return e,
        };
        let look = self
            .send(
                "PROPFIND",
                &url,
                &[
                    ("depth", "0".into()),
                    ("content-type", "application/xml; charset=utf-8".into()),
                ],
                Some(xml::PROPFIND_NODE.into()),
            )
            .await;
        let root = match look {
            Ok(resp) if resp.status().is_success() => "the library folder itself answers",
            Ok(resp) => match status_err(&resp) {
                BErr::AuthExpired | BErr::AuthRevoked => return BErr::AuthRevoked,
                e @ BErr::Throttled(_) => return e,
                _ => "the library folder could not be checked",
            },
            Err(_) => "the library folder could not be checked",
        };
        BErr::Transient(format!(
            "the server refuses access to {item:?} (403); {root}"
        ))
    }

    /// What a 405 for a PUT means: a name conflict only when a folder is there.
    async fn not_put(&self, pid: &str) -> BErr {
        match self.stat(pid).await {
            Ok(Some(n)) if n.is_dir => BErr::NameConflict,
            Err(e @ (BErr::AuthExpired | BErr::AuthRevoked | BErr::Throttled(_))) => e,
            _ => BErr::Transient(
                "the server does not take the file (405): its storage may be full, or the folder read-only"
                    .into(),
            ),
        }
    }

    /// PROPFIND `pid`, streaming each response that names something to `on`. Errors on a
    /// non-2xx answer.
    async fn propfind(
        &self,
        pid: &str,
        dir: bool,
        depth: &str,
        body: &'static str,
        on: &mut (dyn FnMut(DavEntry) + Send),
    ) -> Result<ServerTime, BErr> {
        self.propfind_all(pid, dir, depth, body, &mut |e| {
            if !e.href.is_empty() {
                on(e);
            }
        })
        .await
    }

    /// [`Self::propfind`] with the responses that have no href too.
    async fn propfind_all(
        &self,
        pid: &str,
        dir: bool,
        depth: &str,
        body: &'static str,
        on: &mut (dyn FnMut(DavEntry) + Send),
    ) -> Result<ServerTime, BErr> {
        let resp = self
            .send(
                "PROPFIND",
                &self.url(pid, dir)?,
                &[
                    ("depth", depth.to_string()),
                    ("content-type", "application/xml; charset=utf-8".into()),
                ],
                Some(body.into()),
            )
            .await?;
        let resp = self.checked(resp, pid).await?;
        let t = server_time(&resp);
        let stream = resp
            .bytes_stream()
            .map(|r| r.map_err(|e| std::io::Error::other(e.without_url())));
        let reader = tokio_util::io::StreamReader::new(Box::pin(stream));
        xml::parse_multistatus(reader, on).await.map_err(|e| {
            if e.cut_short {
                cut_short(e.msg)
            } else {
                BErr::Transient(format!("bad multistatus: {}", e.msg))
            }
        })?;
        Ok(t)
    }

    /// PROPFIND Depth 0: the node at `pid`, `None` when absent (or outside the folder).
    async fn stat_node(&self, pid: &str, dir: bool) -> Result<(Option<RNode>, ServerTime), BErr> {
        let mut first: Option<DavEntry> = None;
        let r = self
            .propfind(pid, dir, "0", xml::PROPFIND_NODE, &mut |e| {
                if first.is_none() {
                    first = Some(e);
                }
            })
            .await;
        match r {
            Ok(t) => Ok((first.and_then(|e| self.node_from(&e)), t)),
            // A pid no listing gives names nothing.
            Err(BErr::NotFound | BErr::InvalidName) => Ok((None, ServerTime(now_ms()))),
            Err(e) => Err(e),
        }
    }

    /// The node at `pid`, a file or a folder ([`Self::stat_node`]).
    async fn look(&self, pid: &str) -> Result<(Option<RNode>, ServerTime), BErr> {
        let r = self.stat_node(pid, false).await;
        // Apache answers a folder asked for without its final `/` with a redirect to it.
        // Only a folder found there counts, or an error that says more than the redirect
        // (a pause, a lost connection, a refused sign-in): else the first answer stays.
        if let Err(BErr::Fatal(_)) = &r {
            match self.stat_node(pid, true).await {
                Ok((Some(n), t)) if n.is_dir => return Ok((Some(n), t)),
                Ok(_) | Err(BErr::Fatal(_)) => {}
                Err(e) => return Err(e),
            }
        }
        r
    }

    /// [`is_internal`] for a node of a listing; a staged upload is noted for the sweep.
    fn internal(&self, n: &RNode) -> bool {
        let internal = is_internal(&n.pid);
        if internal && !n.is_dir && is_temp_name(split_pid(&n.pid).1) {
            self.left.lock().insert(n.pid.clone());
        }
        internal
    }

    /// Stream `root`'s subtree (the root itself when `include_root`). With `prune`, a
    /// folder whose version equals `prune`'s is not listed again: its subtree is copied
    /// from there into `copied` instead.
    async fn walk(
        &self,
        root: &str,
        include_root: bool,
        prune: Option<&Generation>,
        sink: &mut (dyn FnMut(RNode) + Send),
        copied: &mut BTreeMap<Pid, (String, bool)>,
    ) -> Result<(), BErr> {
        let infinity = self.probe.read().depth_infinity;
        if infinity && prune.is_none() {
            let mut saw_root = false;
            self.propfind(root, true, "infinity", xml::PROPFIND_NODE, &mut |e| {
                let Some(n) = self.node_from(&e) else { return };
                if !under(&n.pid, root) || self.internal(&n) {
                    return;
                }
                if n.pid == root {
                    saw_root = true;
                    if include_root {
                        sink(n);
                    }
                    return;
                }
                sink(n);
            })
            .await?;
            if !saw_root {
                return Err(BErr::NotFound);
            }
            return Ok(());
        }
        // Only a real ETag vouches for a subtree.
        let unchanged = |n: &RNode| {
            prune.is_some_and(|g| {
                n.is_dir
                    && n.version != DIR_NO_ETAG
                    && g.entries.get(&n.pid) == Some(&(n.version.clone(), true))
            })
        };
        if let Some(g) = prune {
            // The root first: when its ETag is unchanged, so is everything below it.
            let (node, _) = self.stat_node(root, true).await?;
            let node = node.filter(|n| n.is_dir).ok_or(BErr::NotFound)?;
            if unchanged(&node) {
                copy_subtree(g, root, copied);
                return Ok(());
            }
        }
        let mut stack: Vec<Pid> = vec![root.to_string()];
        while let Some(dir) = stack.pop() {
            let mut subdirs = Vec::new();
            let mut self_dir = None;
            let r = self
                .propfind(&dir, true, "1", xml::PROPFIND_NODE, &mut |e| {
                    let Some(n) = self.node_from(&e) else { return };
                    if n.pid == dir {
                        self_dir = Some(n.is_dir);
                        if dir == root && include_root {
                            sink(n);
                        }
                        return;
                    }
                    if n.parent.as_deref() != Some(dir.as_str()) || self.internal(&n) {
                        return;
                    }
                    if n.is_dir {
                        if unchanged(&n) {
                            if let Some(g) = prune {
                                copy_subtree(g, &n.pid, copied);
                            }
                        } else {
                            subdirs.push(n.pid.clone());
                        }
                    }
                    sink(n);
                })
                .await;
            match r {
                Ok(_) if self_dir == Some(false) && dir == root => return Err(BErr::NotFound),
                Ok(_) => {}
                // A folder removed while we walk: the next cycle sees it gone.
                Err(BErr::NotFound) if dir != root => continue,
                Err(e) => return Err(e),
            }
            subdirs.reverse();
            stack.extend(subdirs);
        }
        Ok(())
    }

    /// The pid of the root named `name`: the folder itself when it is named so, else a
    /// child of it.
    fn root_pid(&self, name: &str) -> Pid {
        if self.base.last().is_some_and(|l| l == name) {
            String::new()
        } else {
            mark(name.as_bytes())
        }
    }

    fn track_roots(&self, roots: &[Pid]) {
        *self.roots.lock() = roots.to_vec();
    }

    fn tracked_roots(&self) -> Vec<Pid> {
        let r = self.roots.lock().clone();
        if r.is_empty() { vec![String::new()] } else { r }
    }

    async fn put_file(
        &self,
        pid: &str,
        src: UploadSource<'_>,
        cond: &[(&str, String)],
    ) -> Result<PutReply, BErr> {
        let UploadSource::File { path, size, sha256 } = src;
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| BErr::Fatal(format!("cannot read {}: {e}", path.display())))?;
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let mut headers: Vec<(&str, String)> = vec![
            ("content-length", size.to_string()),
            ("content-type", "application/octet-stream".into()),
            (
                "content-digest",
                format!(
                    "sha-256=:{}:",
                    base64::engine::general_purpose::STANDARD.encode(sha256)
                ),
            ),
        ];
        headers.extend(cond.iter().cloned());
        let resp = self
            .send("PUT", &self.url(pid, false)?, &headers, Some(body))
            .await?;
        if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(self.not_put(pid).await);
        }
        let resp = self.checked(resp, pid).await?;
        let h = resp.headers();
        let text = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
        Ok(PutReply {
            etag: text("etag").map(str::to_string),
            mtime_ms: text("last-modified")
                .and_then(http_date_ms)
                .unwrap_or(server_time(&resp).0),
        })
    }

    /// The node a PUT made, from its answer: `version` is the listing's form of its
    /// `ETag`. No hash and no creation time (a later listing brings them).
    fn put_node(&self, pid: &str, size: u64, version: String, mtime_ms: i64) -> RNode {
        let (parent, name) = split_pid(pid);
        let strong = !version.starts_with("W/");
        let pinned = self.caps.read().pinned_read;
        RNode {
            pid: pid.to_string(),
            parent: Some(parent.to_string()),
            name_raw: name.as_bytes().to_vec(),
            is_dir: false,
            size,
            base_mtime_ms: mtime_ms,
            created_ms: 0,
            cver: version.clone(),
            pin: (strong && pinned).then(|| version.clone()),
            version,
            hash: None,
            trashed: false,
        }
    }

    /// Remove a file (`dir`: a folder) of Bunko's own. Is it gone?
    async fn delete_quietly(&self, pid: &str, dir: bool) -> bool {
        let r = match self.url(pid, dir) {
            Ok(url) => self.send("DELETE", &url, &[], None).await,
            Err(e) => Err(e),
        };
        match r {
            Ok(r) if r.status().is_success() || r.status() == StatusCode::NOT_FOUND => return true,
            Ok(r) => tracing::warn!(
                pid,
                status = r.status().as_u16(),
                "webdav: the server does not remove a temporary file or folder of Bunko's"
            ),
            Err(e) => tracing::debug!(pid, %e, "webdav: could not remove a staging file"),
        }
        false
    }

    /// Remove the staged file `tmp`, now or with the next sweep.
    async fn unstage(&self, tmp: Pid) {
        if !self.delete_quietly(&tmp, false).await {
            self.left.lock().insert(tmp.clone());
            self.dropped.lock().insert(tmp);
        }
    }

    async fn move_or_copy(
        &self,
        m: &str,
        from: &str,
        to: &str,
        overwrite: bool,
        folder: bool,
        if_match: Option<&str>,
    ) -> Result<(), BErr> {
        if !self.reaches(to).await? {
            return Err(BErr::InvalidName);
        }
        let by_path = self.probe.read().path_destination;
        let ask = async |dir: bool| {
            let mut headers = vec![
                ("destination", self.destination(to, dir, by_path)?),
                ("overwrite", if overwrite { "T" } else { "F" }.to_string()),
            ];
            if let Some(t) = if_match {
                headers.push(("if-match", quote_tag(t)));
            }
            self.send(m, &self.url(from, dir)?, &headers, None).await
        };
        let mut resp = ask(false).await?;
        // Only a staged file goes over something: a folder never does.
        if !overwrite && wants_slash(resp.status()) {
            if self.folder_at(from).await? {
                if !folder {
                    // It has the file's place by now, and stays.
                    return Err(BErr::PreconditionFailed);
                }
                resp = ask(true).await?;
            } else if self.folder_at(to).await? {
                // Apache redirects a file away from the folder that has the name.
                return Err(BErr::NameConflict);
            }
        }
        let resp = match self.checked(resp, &format!("{from} -> {to}")).await {
            Err(BErr::PreconditionFailed) if !overwrite => {
                // Overwrite: F (the destination exists) or If-Match (the source changed).
                let taken = if_match.is_none()
                    || (to.to_lowercase() != from.to_lowercase() && self.stat(to).await?.is_some());
                return Err(match taken {
                    true => BErr::NameConflict,
                    false => BErr::PreconditionFailed,
                });
            }
            r => r?,
        };
        if m == "MOVE" {
            self.all_gone(resp.status(), from).await?;
        }
        Ok(())
    }

    /// Move and/or rename `pid`, asked for as a folder or as a file.
    async fn relocate(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
        folder: bool,
        if_cver: Option<&str>,
    ) -> Result<RNode, BErr> {
        if pid.is_empty() {
            return Err(BErr::Unsupported);
        }
        let (cur_parent, cur_name) = split_pid(pid);
        let new_name = name.unwrap_or(cur_name);
        // A move to another folder keeps the name, whatever it is.
        if new_name != cur_name {
            self.accepts_name(new_name, false).await?;
        }
        let dest = join_pid(parent.unwrap_or(cur_parent), new_name);
        if dest == pid {
            return self.stat(pid).await?.ok_or(BErr::NotFound);
        }
        let tag = if_cver.filter(|_| self.caps.read().cas_overwrite);
        self.move_or_copy("MOVE", pid, &dest, false, folder, tag)
            .await?;
        self.written(&dest).await
    }

    /// DELETE `pid`, asked for as a folder or as a file.
    async fn delete(&self, pid: &str, folder: bool, if_cver: Option<&str>) -> Result<(), BErr> {
        if pid.is_empty() {
            return Err(BErr::Unsupported);
        }
        let mut headers = Vec::new();
        if let Some(t) = if_cver.filter(|_| self.caps.read().cas_overwrite) {
            headers.push(("if-match", quote_tag(t)));
        }
        let mut resp = self
            .send("DELETE", &self.url(pid, false)?, &headers, None)
            .await?;
        if wants_slash(resp.status()) && self.folder_at(pid).await? {
            if !folder {
                // It has the file's place by now, and stays.
                return Err(BErr::PreconditionFailed);
            }
            resp = self
                .send("DELETE", &self.url(pid, true)?, &headers, None)
                .await?;
        }
        if resp.status() == StatusCode::CONFLICT {
            return Err(match self.missing(pid).await? {
                true => BErr::NotFound,
                false => BErr::Fatal(format!("the server refused to delete {pid:?} (409)")),
            });
        }
        let status = self.checked(resp, pid).await?.status();
        self.all_gone(status, pid).await?;
        match status {
            // It said that something stayed behind, and shows nothing now: that is no yes.
            StatusCode::MULTI_STATUS => Err(BErr::NotFound),
            _ => Ok(()),
        }
    }

    /// Does the server show a folder at `pid`? An error only when it says more than the
    /// refusal that led here (a pause, a lost connection, a refused sign-in).
    async fn folder_at(&self, pid: &str) -> Result<bool, BErr> {
        match self.stat_node(pid, true).await {
            Ok((n, _)) => Ok(n.is_some_and(|n| n.is_dir && answers_for(&n.pid, pid))),
            Err(BErr::Fatal(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Does the server say that nothing is at `pid`, whether as a file or as a folder?
    async fn missing(&self, pid: &str) -> Result<bool, BErr> {
        for dir in [false, true] {
            let headers = [
                ("depth", "0".into()),
                ("content-type", "application/xml; charset=utf-8".into()),
            ];
            let body = Some(xml::PROPFIND_NODE.into());
            let resp = self
                .send("PROPFIND", &self.url(pid, dir)?, &headers, body)
                .await?;
            if !matches!(resp.status().as_u16(), 404 | 410) {
                return match self.checked(resp, pid).await {
                    Ok(_) | Err(BErr::Fatal(_) | BErr::NotFound) => Ok(false),
                    Err(e) => Err(e),
                };
            }
        }
        Ok(true)
    }

    /// A MOVE or DELETE of `pid` that took only a part of it is answered 207, with what
    /// stayed behind in the body (RFC 4918 §9.6.1, §9.9.4). Whether `pid` is still there is
    /// what counts.
    async fn all_gone(&self, status: StatusCode, pid: &str) -> Result<(), BErr> {
        if status == StatusCode::MULTI_STATUS && self.stat(pid).await?.is_some() {
            return Err(BErr::Fatal(format!(
                "the server took only a part of {pid:?} away (207)"
            )));
        }
        Ok(())
    }

    /// What is at `pid`, if a write may go over it: the version `base` of a file, or nothing.
    async fn still(&self, pid: &str, base: Option<&str>) -> Result<Option<RNode>, BErr> {
        let old = self.stat(pid).await?;
        // A tag that was weak can have lost its mark by now ("Weak tags").
        let tag = |v: &str| v.trim_start_matches("W/").to_string();
        let same = old.as_ref().map(|n| tag(&n.cver)) == base.map(tag);
        match same && !old.as_ref().is_some_and(|n| n.is_dir) {
            true => Ok(old),
            false => Err(BErr::PreconditionFailed),
        }
    }

    /// The bytes to a temporary name ([`temp_name`]) beside it, then MOVE into place: over
    /// the file that is there (`replace`), if it is still the version `if_cver`, or the one
    /// it is now; or to a name nothing has.
    async fn put_via_temp(
        &self,
        pid: &str,
        src: UploadSource<'_>,
        op: &OpCtx,
        replace: bool,
        if_cver: Option<&str>,
    ) -> Result<(), BErr> {
        let (parent, name) = split_pid(pid);
        own_name(name)?; // before a byte is sent
        let base = match if_cver {
            None if replace => self.stat(pid).await?.map(|n| n.cver),
            v => v.map(str::to_string),
        };
        let _staging = self.staging.read().await;
        let mut tmp = join_pid(parent, &temp_name(pid, &op.op_id));
        self.dropped.lock().remove(&tmp);
        let mut put = self.put_file(&tmp, src, &[]).await;
        if put.as_ref().err() == Some(&BErr::Transient(LOCKED.into())) {
            // By a try of before that the server has not given up yet.
            let other = format!("{}-{:x}", op.op_id, now_ms());
            tmp = join_pid(parent, &temp_name(pid, &other));
            put = self.put_file(&tmp, src, &[]).await;
        }
        let UploadSource::File { size, .. } = src;
        let r = match put {
            Ok(_) => {
                self.put_in_place(&tmp, size, pid, replace, base.as_deref())
                    .await
            }
            Err(e) => Err(Unplaced::Not(e)),
        };
        match r {
            Ok(()) => Ok(()),
            Err(Unplaced::Unsure(e)) => {
                self.left.lock().insert(tmp);
                Err(e)
            }
            Err(Unplaced::Not(e)) => {
                self.unstage(tmp).await;
                Err(e)
            }
        }
    }

    /// MOVE the staged file `tmp` of `size` bytes to `pid`, once it is seen to be whole and
    /// what is at `pid` to be what it may replace (`replace`: the version `base`).
    ///
    /// A MOVE that ends in an error may have been done all the same, or still be going on: a
    /// server can copy the file, longer than its proxy waits, or remove the old one first and
    /// fail then. So both names are looked at before it goes again.
    async fn put_in_place(
        &self,
        tmp: &str,
        size: u64,
        pid: &str,
        replace: bool,
        base: Option<&str>,
    ) -> Result<(), Unplaced> {
        use Unplaced::{Not, Unsure};
        if self
            .stat(tmp)
            .await
            .map_err(Not)?
            .is_some_and(|n| n.size != size)
        {
            let e = "the server kept only a part of the file";
            return Err(Not(BErr::Transient(e.into())));
        }
        let old = match replace {
            true => self.still(pid, base).await.map_err(Not)?,
            false => None,
        };
        let mut moves = 1;
        loop {
            let ask = self.move_or_copy("MOVE", tmp, pid, replace, false, None);
            let e = match ask.await {
                Ok(()) => return Ok(()),
                // As a server with conditional requests answers a create.
                Err(BErr::NameConflict | BErr::PreconditionFailed) if moves == 1 => {
                    return Err(Not(BErr::PreconditionFailed));
                }
                Err(e) => e,
            };
            let (mut pause, mut copied) = (LIST_RETRY_PAUSE, None);
            let gone = loop {
                let (Ok(staged), Ok(new)) = (self.stat(tmp).await, self.stat(pid).await) else {
                    return Err(Unsure(e));
                };
                let same = new.as_ref().map(|n| &n.cver) == old.as_ref().map(|n| &n.cver);
                match (staged, new) {
                    (None, Some(n)) if !same && !n.is_dir && n.size == size => return Ok(()),
                    (None, _) => return Err(Not(may_pass(e))),
                    (_, None) => break old.is_some(),
                    _ if same => break false,
                    (_, Some(n)) => {
                        if copied.replace(n.size) != Some(n.size) {
                            pause = LIST_RETRY_PAUSE;
                        }
                        if pause > COPY_PAUSE_MAX {
                            return Err(Unsure(may_pass(e)));
                        }
                        tokio::time::sleep(pause).await;
                        pause *= 2;
                    }
                }
            };
            let passing = matches!(e, BErr::Transient(_) | BErr::NotFound);
            if moves == MOVE_ATTEMPTS || !passing && !gone {
                // With the old file gone, the staged one is the only one there.
                return Err(match gone {
                    true => Unsure(may_pass(e)),
                    false => Not(e),
                });
            }
            tokio::time::sleep(LIST_RETRY_PAUSE * moves).await;
            moves += 1;
        }
    }

    /// Remove the temporary files of uploads nobody finishes any more: those this Bunko gave
    /// up, and what is a day old by the server's clock. Another Bunko may write into the same
    /// library, so the age decides; and none goes while an upload of this one runs.
    async fn sweep_leftovers(&self, left: &mut BTreeSet<Pid>) {
        let due =
            !left.is_empty() && (*self.swept.lock()).is_none_or(|t| t.elapsed() >= SWEEP_EVERY);
        for pid in left.clone() {
            let dropped = self.dropped.lock().contains(&pid);
            if !due && !dropped {
                continue;
            }
            let Ok(_none) = self.staging.try_write() else {
                return;
            };
            let r = match dropped {
                true => self.delete(&pid, false, None).await,
                false => match self.stat_node(&pid, false).await {
                    Ok((Some(n), now)) if n.pid == pid && !n.is_dir => {
                        let age = now.0 - n.base_mtime_ms;
                        if n.base_mtime_ms <= 0 || age < LEFTOVER_AGE.as_millis() as i64 {
                            continue;
                        }
                        self.delete(&pid, false, Some(&n.cver)).await
                    }
                    r => r.map(drop),
                },
            };
            match r {
                Ok(()) | Err(BErr::NotFound) => {
                    left.remove(&pid);
                    self.dropped.lock().remove(&pid);
                }
                Err(e) => tracing::debug!(pid, %e, "webdav: a temporary file stays"),
            }
        }
        if due {
            *self.swept.lock() = Some(Instant::now());
        }
    }

    async fn written(&self, pid: &str) -> Result<RNode, BErr> {
        self.stat(pid)
            .await?
            .ok_or_else(|| BErr::Transient(format!("{pid} is not visible after the write")))
    }

    async fn load_snap(&self, slot: &mut Option<SnapFile>) {
        if slot.is_some() {
            return;
        }
        let path = self.state_dir.join(SNAPSHOT_FILE);
        let loaded = bunko_core::mem::spawn_blocking(move || {
            let data = std::fs::read(&path).ok()?;
            serde_json::from_slice::<SnapFile>(&data).ok()
        })
        .await
        .ok()
        .flatten();
        *slot = loaded;
    }

    async fn save_snap(&self, snap: &SnapFile) -> Result<(), BErr> {
        let dir = self.state_dir.clone();
        let data = serde_json::to_vec(snap).map_err(|e| BErr::Fatal(e.to_string()))?;
        bunko_core::mem::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&dir)?;
            let tmp = dir.join(format!("{SNAPSHOT_FILE}.tmp"));
            std::fs::write(&tmp, &data)?;
            std::fs::rename(&tmp, dir.join(SNAPSHOT_FILE))
        })
        .await
        .map_err(|e| BErr::Fatal(e.to_string()))?
        .map_err(|e| BErr::Fatal(format!("cannot save the WebDAV snapshot: {e}")))
    }

    /// List `roots` (themselves included) into a generation, calling `on_new` for each
    /// node that differs from `prev`.
    async fn snapshot(
        &self,
        roots: &[Pid],
        prev: Option<&Generation>,
        on_new: &mut (dyn FnMut(RNode) + Send),
    ) -> Result<BTreeMap<Pid, (String, bool)>, BErr> {
        let probe = self.probe();
        let prune = prev.filter(|_| !probe.depth_infinity && probe.nested_propagation);
        let mut entries = BTreeMap::new();
        for root in roots {
            let mut copied = BTreeMap::new();
            let r = self
                .walk(
                    root,
                    true,
                    prune,
                    &mut |n| {
                        let v = (n.version.clone(), n.is_dir);
                        if prev.is_none_or(|g| g.entries.get(&n.pid) != Some(&v)) {
                            on_new(n.clone());
                        }
                        entries.insert(n.pid, v);
                    },
                    &mut copied,
                )
                .await;
            match r {
                Ok(()) => entries.extend(copied),
                // A root that is gone: its entries come out as removals.
                Err(BErr::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(entries)
    }

    /// What was told goes into `base`, which the listing is compared with. A folder above it
    /// is not taken as unchanged by its ETag then: the snapshot does not know what went in
    /// it, or what came back to it.
    fn take_told(&self, base: &mut Generation) {
        let Generation { roots, entries, .. } = base;
        let covered =
            |pid: &str| !is_internal(pid) && roots.iter().any(|r| pid != r && under(pid, r));
        let news = self.told.take_into(entries, covered);
        let probe = self.probe();
        if probe.depth_infinity || !probe.nested_propagation {
            return;
        }
        for pid in news {
            let mut at = pid.as_str();
            while !at.is_empty() {
                at = split_pid(at).0;
                outdate(entries, at);
            }
        }
    }

    /// List the roots of `base` and diff against it: the change items and the entries
    /// of the next generation. Fails with [`cut_short`] when the listing leaves out
    /// something that is still there.
    async fn diff(
        &self,
        base: &Generation,
    ) -> Result<(Vec<ChangeItem>, BTreeMap<Pid, (String, bool)>), BErr> {
        let mut items = Vec::new();
        let entries = self
            .snapshot(&base.roots, Some(base), &mut |n| {
                items.push(ChangeItem::Upsert(n))
            })
            .await?;
        let mut removed: Vec<&Pid> = base
            .entries
            .keys()
            .filter(|p| !entries.contains_key(*p))
            .collect();
        let hidden = self.confirm_removed(base, &entries, &removed).await?;
        removed.retain(|p| !hidden.contains(*p));
        // Children before their folders.
        removed.sort_by_key(|p| {
            std::cmp::Reverse(p.matches('/').count() + usize::from(!p.is_empty()))
        });
        items.extend(
            removed
                .into_iter()
                .map(|p| ChangeItem::Removed { pid: p.clone() }),
        );
        Ok((items, entries))
    }

    /// `removed` is what `base` held and the listing (`listed`) no longer shows. Ask
    /// the server about the top of each missing subtree, one request at a time; one
    /// that is still there means the listing was cut short ([`cut_short`]), or, where no
    /// listing has ever shown it, that the server hides it: those are returned.
    ///
    /// Not asked about: what went missing with its folder, what was in a folder whose place
    /// a file has now (nothing is below a file, and not every server says 404 there), and a
    /// name the listing shows in another spelling (a case-only rename on a server that folds
    /// case: the old spelling still answers there, and the listing has explained its absence).
    async fn confirm_removed(
        &self,
        base: &Generation,
        listed: &BTreeMap<Pid, (String, bool)>,
        removed: &[&Pid],
    ) -> Result<HashSet<Pid>, BErr> {
        let mut hidden = HashSet::new();
        if removed.is_empty() {
            return Ok(hidden);
        }
        let shown: HashSet<String> = listed.keys().map(|p| fold_path_pid(p)).collect();
        let below_a_file = |pid: &str| {
            let mut above = pid.match_indices('/').map(|(i, _)| &pid[..i]);
            above.any(|dir| listed.get(dir).is_some_and(|(_, is_dir)| !is_dir))
        };
        let unexplained: BTreeSet<&str> = removed
            .iter()
            .map(|p| p.as_str())
            .filter(|p| !shown.contains(&fold_path_pid(p)) && !below_a_file(p))
            .collect();
        // Folders come before what is in them.
        for pid in unexplained.iter().copied() {
            let parent = split_pid(pid).0;
            if !pid.is_empty() && unexplained.contains(parent) && !hidden.contains(parent) {
                continue;
            }
            let entry = base.entries.get(pid);
            let (node, _) = self.stat_node(pid, entry.is_some_and(|e| e.1)).await?;
            if !node.is_some_and(|n| answers_for(&n.pid, pid)) {
                continue;
            }
            if !entry.is_some_and(|e| never_listed(&e.0)) {
                return Err(cut_short(format!(
                    "it left out {pid:?}, which is still there"
                )));
            }
            hidden.insert(pid.to_string());
        }
        Ok(hidden)
    }
}

fn copy_subtree(g: &Generation, root: &str, into: &mut BTreeMap<Pid, (String, bool)>) {
    if root.is_empty() {
        into.extend(g.entries.iter().map(|(k, v)| (k.clone(), v.clone())));
        return;
    }
    if let Some(v) = g.entries.get(root) {
        into.insert(root.to_string(), v.clone());
    }
    let prefix = format!("{root}/");
    for (k, v) in g.entries.range(prefix.clone()..) {
        if !k.starts_with(&prefix) {
            break;
        }
        into.insert(k.clone(), v.clone());
    }
}

fn cursor_of(epoch: &str, gen_no: u64) -> Cursor {
    Cursor(format!("{epoch}:{gen_no}"))
}

/// `e` as an error that may pass.
fn may_pass(e: BErr) -> BErr {
    match e {
        BErr::Transient(_) => e,
        e => BErr::Transient(format!("the uploaded file did not get its name: {e}")),
    }
}

/// Why a staged file does not have its name.
enum Unplaced {
    /// It was not moved, and is of no use any more.
    Not(BErr),
    /// It may still be moved, or is the only file left.
    Unsure(BErr),
}

impl Backend for WebDavBackend {
    fn caps(&self) -> BackendCaps {
        self.caps.read().clone()
    }

    /// 3 concurrent requests.
    fn limits(&self) -> crate::governor::Limits {
        crate::governor::Limits::webdav()
    }

    async fn account(&self) -> Result<AccountInfo, BErr> {
        // Checks the credentials; a missing folder is fine here.
        self.stat_node("", true).await?;
        let host = self.origin.split_once("://").map_or("", |(_, h)| h);
        Ok(AccountInfo {
            id: format!(
                "{}@{}{}",
                self.username,
                self.origin,
                self.path_of("", true)?
            ),
            label: format!("{} on {host}", self.username),
        })
    }

    async fn locate_roots(&self, name: &str) -> Result<Vec<RNode>, BErr> {
        let pid = self.root_pid(name);
        let (node, _) = self.stat_node(&pid, true).await?;
        let found: Vec<RNode> = node
            .filter(|n| n.is_dir && n.pid == pid)
            .into_iter()
            .collect();
        if !found.is_empty() {
            self.probe_new_folder().await?;
            self.track_roots(&[pid]);
        }
        Ok(found)
    }

    async fn create_root(&self, name: &str) -> Result<RNode, BErr> {
        let pid = self.root_pid(name);
        let resp = self
            .send("MKCOL", &self.url(&pid, true)?, &[], None)
            .await?;
        match resp.status().as_u16() {
            405 => return Err(BErr::NameConflict),
            _ => {
                self.checked(resp, &pid).await?;
            }
        }
        self.probe_new_folder().await?;
        let node = self
            .stat_node(&pid, true)
            .await?
            .0
            .ok_or_else(|| BErr::Transient("the new root is not visible".into()))?;
        self.track_roots(std::slice::from_ref(&pid));
        Ok(node)
    }

    async fn start_cursor(&self) -> Result<Cursor, BErr> {
        let mut slot = self.snap.lock().await;
        let roots = self.tracked_roots();
        let entries = self.snapshot(&roots, None, &mut |_| {}).await?;
        let snap = SnapFile {
            epoch: unique_token(),
            base: Generation {
                gen_no: 1,
                roots,
                entries,
            },
            next: None,
            left: std::mem::take(&mut *self.left.lock()),
        };
        self.save_snap(&snap).await?;
        let c = cursor_of(&snap.epoch, snap.base.gen_no);
        *slot = Some(snap);
        Ok(c)
    }

    async fn list_all(
        &self,
        roots: &[Pid],
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> Result<(), BErr> {
        self.track_roots(roots);
        for root in roots {
            let mut unused = BTreeMap::new();
            self.walk(root, false, None, sink, &mut unused).await?;
        }
        Ok(())
    }

    async fn list_dir(&self, dir: &str, sink: &mut (dyn FnMut(RNode) + Send)) -> Result<(), BErr> {
        let mut self_dir = None;
        self.propfind(dir, true, "1", xml::PROPFIND_NODE, &mut |e| {
            let Some(n) = self.node_from(&e) else { return };
            if n.pid == dir {
                self_dir = Some(n.is_dir);
                return;
            }
            if n.parent.as_deref() == Some(dir) && !is_internal(&n.pid) {
                sink(n);
            }
        })
        .await?;
        if self_dir == Some(false) {
            return Err(BErr::NotFound);
        }
        Ok(())
    }

    /// Every response counts: a failed one, one without an address or with one that is no
    /// place in `dir`. One good response is `dir` itself; without it the answer says
    /// nothing about the folder.
    async fn contents(
        &self,
        dir: &str,
        sink: &mut (dyn FnMut(RNode) + Send),
    ) -> Result<Unlisted, BErr> {
        let mut is_dir = false;
        let mut left = Unlisted::default();
        // Bunko's own leftovers, judged once the answer's own time is known.
        let mut files: Vec<(String, Option<i64>)> = Vec::new();
        let now = self
            .propfind_all(dir, true, "1", xml::PROPFIND_NODE, &mut |e| {
                // A raw `?` or `#` is part of a name the server did not escape: cut there,
                // `series/#extras/` would read as `series/`.
                let node = (!e.href.contains(['?', '#']))
                    .then(|| self.node_from(&e))
                    .flatten();
                match node {
                    Some(n) if n.pid == dir && !is_dir => is_dir = n.is_dir,
                    Some(n) if n.pid != dir && n.parent.as_deref() == Some(dir) => {
                        if !is_internal(&n.pid) {
                            sink(n);
                        } else if n.is_dir {
                            left.other = true;
                        } else {
                            let at = e.last_modified.as_deref().and_then(http_date_ms);
                            files.push((split_pid(&n.pid).1.to_string(), at));
                        }
                    }
                    _ => left.other = true,
                }
            })
            .await?;
        if !is_dir {
            return Err(BErr::Fatal(format!(
                "the server's answer for {dir:?} does not say that it is a folder"
            )));
        }
        for (name, at) in files {
            left.file(&name, at, now.0);
        }
        Ok(left)
    }

    async fn find_named(&self, parent: &str, name: &str) -> Result<(Vec<RNode>, ServerTime), BErr> {
        let own = own_name(name)?;
        let pid = join_pid(parent, name);
        let (node, t) = match self.look(&pid).await {
            // Some servers refuse any request with a name no disk of theirs holds.
            Err(e @ (BErr::Transient(_) | BErr::Fatal(_))) if own.len() > LONGEST_NAME => {
                self.keeps_name(&own).await?;
                return Err(e);
            }
            r => r?,
        };
        match node {
            Some(n) => Ok((
                (n.name_raw == name.as_bytes() && n.parent.as_deref() == Some(parent))
                    .then_some(n)
                    .into_iter()
                    .collect(),
                t,
            )),
            None => {
                let (p, t) = self.stat_node(parent, true).await?;
                match p {
                    Some(p) if p.is_dir => Ok((Vec::new(), t)),
                    _ => Err(BErr::NotFound),
                }
            }
        }
    }

    fn held(&self, nodes: Vec<Held>) {
        self.told.tell(nodes);
    }

    async fn changes(&self, c: &Cursor) -> Result<ChangePage, BErr> {
        let mut slot = self.snap.lock().await;
        self.load_snap(&mut slot).await;
        let Some(snap) = slot.as_mut() else {
            return Ok(ChangePage::CursorLost);
        };
        let Some((epoch, gen_no)) = c.0.rsplit_once(':') else {
            return Ok(ChangePage::CursorLost);
        };
        let Ok(gen_no) = gen_no.parse::<u64>() else {
            return Ok(ChangePage::CursorLost);
        };
        if epoch != snap.epoch {
            return Ok(ChangePage::CursorLost);
        }
        if snap.next.as_ref().is_some_and(|n| n.gen_no == gen_no) {
            snap.base = snap.next.take().expect("checked");
        } else if snap.base.gen_no != gen_no {
            return Ok(ChangePage::CursorLost);
        }
        self.take_told(&mut snap.base);
        let base = snap.base.clone();
        let mut attempt = 1;
        let (items, entries) = loop {
            match self.diff(&base).await {
                Err(e) if is_cut_short(&e) && attempt < LIST_ATTEMPTS => {
                    tracing::debug!(attempt, "webdav: {e}; listing again");
                    tokio::time::sleep(LIST_RETRY_PAUSE * attempt).await;
                    attempt += 1;
                }
                r => break r?,
            }
        };
        let next = Generation {
            gen_no: base.gen_no + 1,
            roots: base.roots.clone(),
            entries,
        };
        let cursor = cursor_of(&snap.epoch, next.gen_no);
        snap.next = Some(next);
        snap.left.append(&mut self.left.lock());
        self.sweep_leftovers(&mut snap.left).await;
        let to_save = snap.clone();
        self.save_snap(&to_save).await?;
        Ok(ChangePage::Page {
            items,
            next: cursor,
            more: false,
        })
    }

    fn removed(&self, pid: &str) {
        self.told.removed(pid);
    }

    async fn wait_change(&self, _c: &Cursor, _max: Duration) -> Result<(), BErr> {
        Err(BErr::Unsupported)
    }

    async fn stat(&self, pid: &str) -> Result<Option<RNode>, BErr> {
        Ok(self.look(pid).await?.0)
    }

    async fn read(
        &self,
        pid: &str,
        pin: Option<&str>,
        range: Option<(u64, Option<u64>)>,
    ) -> Result<RemoteBody, BErr> {
        let mut headers = Vec::new();
        if let Some((first, last)) = range {
            let v = match last {
                Some(l) => format!("bytes={first}-{l}"),
                None => format!("bytes={first}-"),
            };
            headers.push(("range", v));
        }
        if let Some(p) = pin {
            headers.push(("if-match", quote_tag(p)));
        }
        let resp = self
            .send("GET", &self.url(pid, false)?, &headers, None)
            .await?;
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => Ok(body_stream(resp, 0, None)),
            StatusCode::OK => match range {
                // The server ignored the Range: skip to the offset ourselves.
                Some((first, last)) => Ok(body_stream(
                    resp,
                    first,
                    last.map(|l| l.saturating_sub(first) + 1),
                )),
                None => Ok(body_stream(resp, 0, None)),
            },
            StatusCode::RANGE_NOT_SATISFIABLE => Err(BErr::Fatal(format!(
                "range {range:?} not satisfiable for {pid}"
            ))),
            _ => Err(match self.checked(resp, pid).await {
                Err(e) => e,
                Ok(resp) => BErr::Fatal(format!("unexpected answer {}", resp.status().as_u16())),
            }),
        }
    }

    async fn upload(
        &self,
        to: UploadTarget<'_>,
        src: UploadSource<'_>,
        op: &mut OpCtx,
    ) -> Result<RNode, BErr> {
        let caps = self.caps();
        let (pid, cver) = match to {
            UploadTarget::New { parent, name } => {
                self.accepts_name(name, false).await?;
                (join_pid(parent, name), None)
            }
            UploadTarget::Replace { pid, if_cver } => (pid.to_string(), if_cver),
        };
        let new = matches!(to, UploadTarget::New { .. });
        let cond = match new {
            true => caps.cas_create.then(|| ("if-none-match", "*".into())),
            false => cver
                .filter(|_| caps.cas_overwrite)
                .map(|t| ("if-match", quote_tag(t))),
        };
        // The lease is won by a condition on the PUT: a MOVE has none.
        let marker = split_pid(&pid).1 == MARKER_NAME;
        let direct = cond.is_some() && (marker || !self.probe.read().moves);
        let r = if !direct && self.reaches(&pid).await? {
            // Boxed: with all it may have to wait for, too large for a caller's stack.
            Box::pin(self.put_via_temp(&pid, src, op, !new, cver)).await
        } else {
            if cond.is_none() && (new || cver.is_some()) {
                self.still(&pid, cver).await?;
            }
            self.put_file(&pid, src, cond.as_slice()).await.map(drop)
        };
        match r {
            // A folder in the way is a name conflict, a file a lost race.
            Err(BErr::PreconditionFailed) if new => Err(match self.stat(&pid).await? {
                Some(n) if n.is_dir => BErr::NameConflict,
                _ => BErr::PreconditionFailed,
            }),
            Err(e) => Err(e),
            Ok(()) => self.written(&pid).await,
        }
    }

    async fn drop_upload(&self, to: UploadTarget<'_>, op: &OpCtx) {
        let (pid, replace) = match to {
            UploadTarget::New { parent, name } => (join_pid(parent, name), false),
            UploadTarget::Replace { pid, .. } => (pid.to_string(), true),
        };
        let tmp = join_pid(split_pid(&pid).0, &temp_name(&pid, &op.op_id));
        // A server that copies the staged file into place may still be at it: the old one is
        // gone then, or what has the name was written just now and is shorter.
        let copying = match self.stat_node(&pid, false).await {
            Ok((None, _)) => replace,
            Ok((Some(n), now)) => {
                now.0 - n.base_mtime_ms < COPY_AGE.as_millis() as i64
                    && matches!(self.stat(&tmp).await, Ok(Some(t)) if n.size < t.size)
            }
            Err(_) => true,
        };
        if copying {
            self.left.lock().insert(tmp);
        } else {
            self.unstage(tmp).await;
        }
    }

    async fn overwrite(
        &self,
        pid: &str,
        if_cver: Option<&str>,
        src: UploadSource<'_>,
        op: &mut OpCtx,
    ) -> Result<RNode, BErr> {
        // Without a version to send, a replace goes through a temporary name (and a
        // stat after its MOVE): what `upload` does, minus the caller's stat before.
        let Some(tag) = if_cver.filter(|_| self.caps.read().cas_overwrite) else {
            return self
                .upload(UploadTarget::Replace { pid, if_cver }, src, op)
                .await;
        };
        if pid.is_empty() {
            return Err(BErr::NotFound);
        }
        let UploadSource::File { size, .. } = src;
        // `If-Match` on a name that is gone fails too (RFC 9110 §13.1.1): 412.
        let reply = self
            .put_file(pid, src, &[("if-match", quote_tag(tag))])
            .await?;
        let put_etag = self.probe.read().put_etag;
        match put_etag.listing_form(reply.etag.as_deref()) {
            Some(version) => Ok(self.put_node(pid, size, version, reply.mtime_ms)),
            None => self.written(pid).await,
        }
    }

    async fn accepts_name(&self, name: &str, _at_root: bool) -> Result<(), BErr> {
        self.keeps_name(&own_name(name)?).await
    }

    async fn mkdir(&self, parent: &str, name: &str, _op: &OpCtx) -> Result<RNode, BErr> {
        self.accepts_name(name, false).await?;
        let pid = join_pid(parent, name);
        let resp = self
            .send("MKCOL", &self.url(&pid, true)?, &[], None)
            .await?;
        if resp.status() == StatusCode::METHOD_NOT_ALLOWED {
            return Err(BErr::NameConflict);
        }
        self.checked(resp, &pid).await?;
        self.stat_node(&pid, true)
            .await?
            .0
            .ok_or_else(|| BErr::Transient(format!("{pid} is not visible after MKCOL")))
    }

    async fn update(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
        if_cver: Option<&str>,
    ) -> Result<RNode, BErr> {
        self.relocate(pid, parent, name, false, if_cver).await
    }

    async fn update_folder(
        &self,
        pid: &str,
        parent: Option<&str>,
        name: Option<&str>,
    ) -> Result<RNode, BErr> {
        self.relocate(pid, parent, name, true, None).await
    }

    async fn copy(&self, pid: &str, parent: &str, name: &str) -> Result<RNode, BErr> {
        self.accepts_name(name, false).await?;
        let dest = join_pid(parent, name);
        self.move_or_copy("COPY", pid, &dest, false, true, None)
            .await?;
        self.written(&dest).await
    }

    async fn trash(&self, pid: &str, if_cver: Option<&str>) -> Result<(), BErr> {
        self.delete(pid, false, if_cver).await
    }

    async fn trash_folder(&self, pid: &str, _archives: &[Pid]) -> Result<(), BErr> {
        self.delete(pid, true, None).await
    }

    async fn delete_permanent(&self, pid: &str) -> Result<(), BErr> {
        self.delete(pid, false, None).await
    }

    async fn quota(&self) -> Result<Option<bunko_store::Capacity>, BErr> {
        let root = self.tracked_roots().remove(0);
        let mut first: Option<DavEntry> = None;
        self.propfind(&root, true, "0", xml::PROPFIND_QUOTA, &mut |e| {
            if first.is_none() {
                first = Some(e);
            }
        })
        .await?;
        let Some(e) = first else { return Ok(None) };
        // Nextcloud reports -1/-2/-3 for unknown, unlimited or not computed.
        Ok(match (e.quota_available, e.quota_used) {
            (Some(avail), Some(used)) if avail >= 0 && used >= 0 => Some(bunko_store::Capacity {
                total: (avail as u64).saturating_add(used as u64),
                available: avail as u64,
            }),
            _ => None,
        })
    }
}

/// For tests: the path the snapshot is kept at.
pub fn snapshot_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SNAPSHOT_FILE)
}

/// `url` with any `user:password@` removed, for messages and logs.
fn redact_userinfo(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let end = rest.find('/').unwrap_or(rest.len());
            match rest[..end].rfind('@') {
                Some(at) => format!("{scheme}://<redacted>@{}", &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transport_errors_carry_no_address() {
        let e = reqwest::Client::new()
            .get("http://127.0.0.1:1/secret-session?token=abc")
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .unwrap_err();
        assert!(e.url().is_some(), "the test needs an error with an address");
        let text = match net_err(e) {
            BErr::Transient(m) => m,
            other => panic!("not transient: {other:?}"),
        };
        for leak in ["secret-session", "token=abc", "127.0.0.1", "/secret"] {
            assert!(!text.contains(leak), "{text}");
        }
    }

    fn backend(url: &str, folder: &str) -> WebDavBackend {
        let mut base = Vec::new();
        let (_, rest) = url.split_once("://").unwrap();
        let path = &rest[rest.find('/').unwrap_or(rest.len())..];
        for s in path.split('/').chain(folder.split('/')) {
            if !s.is_empty() {
                base.push(percent_decode_str(s).decode_utf8().unwrap().into_owned());
            }
        }
        WebDavBackend {
            client: reqwest::Client::new(),
            origin: "https://h".into(),
            base,
            username: "u".into(),
            password: "p".into(),
            state_dir: PathBuf::new(),
            disable_cas: false,
            allow_bunko: false,
            probe_timeout: PROBE_TIMEOUT,
            ready: Ready::default(),
            probe: RwLock::new(Probe::default()),
            caps: RwLock::new(caps_from(&Probe::default(), true)),
            roots: Mutex::new(Vec::new()),
            snap: tokio::sync::Mutex::new(None),
            told: Told::default(),
            names: tokio::sync::Mutex::new(None),
            left: Mutex::default(),
            dropped: Mutex::default(),
            lands: Default::default(),
            staging: tokio::sync::RwLock::default(),
            swept: Mutex::default(),
        }
    }

    #[tokio::test]
    async fn a_name_a_move_does_not_keep_is_told_by_its_signs() {
        let mut b = backend("https://h", "mokuro-reader");
        let known = [
            (";", "", true),
            ("", ";", false),
            ("#", "%41+", true),
            ("?", "", false),
            ("", "␛009", false),
        ];
        let known = known.map(|(dir, name, there)| ([dir.into(), name.into()], there));
        b.lands = HashMap::from(known).into();
        for (pid, there) in [
            ("a!/b.cbz", true),
            ("a␛/b␛：.cbz", true),
            ("a;b/c.cbz", true),
            ("a;b/c/d.cbz", true),
            ("a/b;c.cbz", false),
            ("a;b", false),
            ("a#1/b+c 100%.cbz", true),
            ("a?/b.cbz", false),
            ("a/b␛009.cbz", false),
            ("a/b␛013.cbz", false),
        ] {
            assert_eq!(b.reaches(pid).await, Ok(there), "{pid}");
        }
    }

    #[test]
    fn a_sign_in_the_path_of_the_library_folder_is_seen() {
        for url in ["https://h", "https://h/dav/u@example.com/%C3%A9%20!&=,:"] {
            assert!(!backend(url, "mokuro-reader").signed_base(), "{url}");
        }
        for sign in ["%23", "%25", "+", "%3F", ";", "%09", "%0D"] {
            let b = backend(&format!("https://h/dav/Manga{sign}"), "mokuro-reader");
            assert!(b.signed_base(), "{sign}");
        }
    }

    #[test]
    fn hrefs_with_smuggled_separators_or_foreign_hosts_are_refused() {
        let b = backend("https://h/dav/", "mokuro-reader");
        // %2F inside one segment, NUL, encoded dots, dots beside a backslash
        for bad in [
            "a%2Fb/v.cbz",
            "a%00",
            "%2e%2e/x",
            "%2e/x",
            "..%5Cx",
            "a%5C..%5Cb",
            "a%5C..%20%5Cb",
            "a%5C%2e",
        ] {
            assert_eq!(
                b.pid_from_href(&format!("/dav/mokuro-reader/{bad}")),
                None,
                "{bad}"
            );
        }
        // an absolute href must name our own server
        assert_eq!(b.pid_from_href("https://evil/dav/mokuro-reader/x"), None);
        assert_eq!(
            b.pid_from_href("HTTPS://H/dav/mokuro-reader/x"),
            Some("x".into())
        );
    }

    /// Every other name is listed, and its address holds the server's own bytes again.
    #[test]
    fn a_listed_name_is_shown_and_its_address_is_the_servers_own() {
        let b = backend("https://h/dav/", "mokuro-reader");
        for (href, pid) in [
            ("Re%3AZero/Re%3AZero%201.cbz", "Re:Zero/Re:Zero 1.cbz"),
            ("C%3Ax", "C␛：x"),
            ("a%5Cb", "a␛＼b"),
            ("a%07b", "a␛007b"),
            ("Icon%0D", "Icon␛013"),
            ("caf%E9/1.cbz", "caf␛233/1.cbz"),
            ("a%C2%85b", "a\u{85}b"),
            ("%E2%90%9B", "␛␛"),
            ("Cafe%CC%81", "Cafe\u{301}"),
        ] {
            let href = format!("/dav/mokuro-reader/{href}");
            assert_eq!(b.pid_from_href(&href).as_deref(), Some(pid), "{href}");
            assert_eq!(b.path_of(pid, false).unwrap(), href);
        }
    }

    /// A mark can hold what no address may: checked again once it is turned back.
    #[test]
    fn no_address_is_made_of_a_mark_that_leads_elsewhere() {
        let b = backend("https://h/dav/", "mokuro-reader");
        for bad in [
            "␛",
            "␛046",
            "␛046␛046",
            "S/␛046␛046/x",
            "a␛／b",
            "␛000",
            "a␛＼..␛＼b",
            "..␛＼x",
            // Not marks, or not clean.
            "a\\b",
            "..",
            "S/../x",
            "C:x",
            "␛x",
            "␛097",
        ] {
            assert_eq!(b.path_of(bad, false), Err(BErr::InvalidName), "{bad}");
        }
    }

    #[test]
    fn userinfo_is_redacted_and_refused() {
        assert_eq!(
            redact_userinfo("https://bob:s3cret@h/dav/"),
            "https://<redacted>@h/dav/"
        );
        assert_eq!(redact_userinfo("https://h/dav/"), "https://h/dav/");
        let cfg = WebDavConfig {
            url: "https://bob:s3cret@h/dav/".into(),
            username: "bob".into(),
            password: "s3cret".into(),
            folder: "mokuro-reader".into(),
            allow_http: false,
            allow_bunko_backend_for_tests: false,
            disable_cas: false,
            probe_timeout: None,
            state_dir: PathBuf::new(),
        };
        assert!(!format!("{cfg:?}").contains("s3cret"));
        let err = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(WebDavBackend::connect(cfg))
            .err()
            .expect("refused");
        assert!(!format!("{err:?}").contains("s3cret"), "{err:?}");
    }

    #[test]
    fn hrefs_map_to_pids_inside_the_folder_only() {
        let b = backend("https://h/remote.php/dav/files/u%20x/", "mokuro-reader");
        assert_eq!(
            b.pid_from_href("/remote.php/dav/files/u%20x/mokuro-reader/"),
            Some(String::new())
        );
        assert_eq!(
            b.pid_from_href("https://h/remote.php/dav/files/u%20x/mokuro-reader/S/v%201.cbz"),
            Some("S/v 1.cbz".into())
        );
        assert_eq!(
            b.pid_from_href("/remote.php/dav/files/U%20X/Mokuro-Reader/a"),
            Some("a".into())
        );
        assert_eq!(b.pid_from_href("/remote.php/dav/files/u%20x/other/a"), None);
        assert_eq!(b.pid_from_href("/remote.php/dav/files/u%20x/"), None);
        assert_eq!(
            b.pid_from_href("/remote.php/dav/files/u%20x/mokuro-reader/../x"),
            None
        );
        assert_eq!(b.pid_from_href("relative/x"), None);
        assert_eq!(
            b.path_of("S/v 1#.cbz", false).unwrap(),
            "/remote.php/dav/files/u%20x/mokuro-reader/S/v%201%23.cbz"
        );
        assert_eq!(
            b.path_of("", true).unwrap(),
            "/remote.php/dav/files/u%20x/mokuro-reader/"
        );
        assert_eq!(b.root_pid("mokuro-reader"), "");
        assert_eq!(
            backend("https://h/", "").root_pid("mokuro-reader"),
            "mokuro-reader"
        );
        assert_eq!(backend("https://h", "").path_of("", true).unwrap(), "/");
    }

    #[test]
    fn internal_names_and_paths() {
        assert!(is_internal(".bunko-probe-d/x"));
        assert!(is_internal("S/.v.cbz.bunko-op1.tmp"));
        // An upload on its way: known as one whatever the file and the op are called.
        let long = "巻".repeat(82);
        for (pid, op) in [("S/v.cbz", "17"), (&long, &"o".repeat(200)), ("x", "")] {
            let name = temp_name(pid, op);
            assert!(name.len() <= 100 && is_internal(&name), "{name}");
            assert!(is_temp_name(&name), "{name}");
            assert!(crate::names::is_reserved_name(&name), "{name}");
            assert!(crate::names::junk_after(&name).is_some(), "{name}");
        }
        assert_eq!(temp_name("S/v.cbz", "17"), temp_name("S/v.cbz", "17"));
        assert_ne!(temp_name("S/v.cbz", "17"), temp_name("S/w.cbz", "17"));
        assert_ne!(temp_name("S/v.cbz", "17"), temp_name("S/v.cbz", "18"));
        assert!(is_temp_name(".v.cbz.bunko-17.tmp"));
        for name in [
            ".bunko-17.tmp",
            ".bunko-probe-Aa",
            "v.cbz.bunko-17.tmp",
            ".v.tmp",
        ] {
            assert!(!is_temp_name(name), "{name}");
        }
        assert!(!is_internal("S/.hidden"));
        assert!(under("a/b", "a"));
        assert!(!under("ab", "a"));
        assert!(under("x", ""));
        assert_eq!(split_pid("a/b/c"), ("a/b", "c"));
        assert_eq!(join_pid("", "c"), "c");
    }
}
