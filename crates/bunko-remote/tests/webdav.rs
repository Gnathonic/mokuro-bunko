//! The WebDAV driver against a real WebDAV server in-process: bunko-dav over a temp
//! directory, behind Basic auth and the server's NTFS-style path-case rewrite.
//!
//! One opt-in test runs against rclone's `serve webdav` (whose listings are cut short
//! when an entry vanishes under them):
//!
//! BUNKO_LIVE_RCLONE=rclone \
//!     cargo test -p bunko-remote --test webdav live_rclone -- --ignored --nocapture
#![cfg(feature = "webdav")]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use bunko_core::{Role, StorageLayout};
use bunko_dav::{Dav, DavConfig, DavContext, NoHooks, PathCase};
use bunko_remote::backend::read_to_vec;
use bunko_remote::webdav::{
    BUNKO_BACKEND_REFUSED, PutEtag, WebDavBackend, WebDavConfig, snapshot_path,
};
use bunko_remote::{
    BErr, Backend, ChangeItem, ChangePage, Cursor, Held, OpCtx, RNode, Unlisted, UploadSource,
    UploadTarget,
};
use futures_util::StreamExt;
use http::{Request, Response};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

/// `admin:secret`.
const AUTH: &str = "Basic YWRtaW46c2VjcmV0";

#[derive(Default)]
struct Flags {
    /// Answer `Depth: infinity` with 403 (Apache, SabreDAV defaults).
    refuse_infinity: AtomicBool,
    /// Drop `Range` headers (a server that answers 200 to a Range request).
    ignore_range: AtomicBool,
    /// Give folders ETags that change with anything below them (Nextcloud, ownCloud).
    propagate: AtomicBool,
    /// `METHOD path depth` of every request.
    log: Mutex<Vec<String>>,
    /// Answer a PROPFIND of this exact path with this body instead.
    inject: Mutex<Option<(String, String)>>,
    /// Cut listings (Depth 1 and infinity) short.
    cut: Mutex<Option<Cut>>,
    /// Answer PUTs without an `ETag` (nginx, many plain servers).
    drop_put_etag: AtomicBool,
    /// Answer some requests with this instead (method and path given).
    answer: Mutex<Option<Answer>>,
    /// Redirect a PROPFIND of a folder without its final `/` to the one with it (Apache).
    redirect_folders: AtomicBool,
    /// Refuse requests for a folder without its final `/`, each in this server's way.
    short_address: Mutex<Option<ShortAddress>>,
    /// Answer every PROPFIND of a path with a final `/` with this status; `Some(0)` closes
    /// the connection without an answer.
    slash_answer: Mutex<Option<u16>>,
    /// Give entity tags as Apache does: `"x"`, and `W/"x"` while this is `Some(true)` (there
    /// for a file written within the last second).
    weak: Mutex<Option<bool>>,
    /// A PUT writes into the file itself ([`put_in_place`]).
    in_place: Mutex<Option<GoOn>>,
    /// Refuse a `Destination` with a host in it (a server that does not know the address its
    /// proxy has).
    own_paths_only: AtomicBool,
    /// Take every `Overwrite` header for `T`.
    ignore_overwrite: AtomicBool,
    /// Read a `Destination` as [`decoded_first`] does.
    decodes_first: AtomicBool,
    /// Answer `Depth: infinity` like `Depth: 1` (SabreDAV as it comes).
    shallow: AtomicBool,
    /// How far the server's clock is ahead.
    ahead: Mutex<Duration>,
    /// The connection breaks before the answer to the request with this number, from 1.
    lose_answer_to: AtomicUsize,
}

/// Asked after each piece of a PUT that writes into the file itself, with its path in the
/// library and its size so far. `false`: the connection breaks there.
type GoOn = Arc<dyn Fn(&str, u64) -> bool + Send + Sync>;

/// The status for a method on a folder that is named without its final `/`; `None` for one
/// that the server does all the same.
type ShortAddress = fn(&str) -> Option<u16>;

/// Apache as it comes: a redirect to the address with the `/`.
const APACHE: ShortAddress =
    |method| matches!(method, "PROPFIND" | "DELETE" | "MOVE" | "COPY" | "GET").then_some(301);
const NGINX: ShortAddress = |method| match method {
    "DELETE" => Some(409),
    "MOVE" | "COPY" => Some(400),
    _ => None,
};
const REFUSES_405: ShortAddress =
    |method| matches!(method, "DELETE" | "MOVE" | "COPY").then_some(405);

/// What a server answers instead of doing the request: a status, or [`DROPPED`].
type Answer = Box<dyn Fn(&str, &str) -> Option<u16> + Send + Sync>;

/// The connection is closed without an answer.
const DROPPED: u16 = 0;

/// A listing whose walk the server gave up part-way: the response whose href contains
/// `at` and every one after it are left out, and the multistatus is closed all the same.
#[derive(Clone)]
struct Cut {
    at: &'static str,
    /// What follows the closing tag. Go's `x/net/webdav` (rclone, and most Go servers)
    /// writes the text of the 500 it can no longer send; `""` is a document nothing is
    /// wrong with.
    trailer: &'static str,
    /// How many more listings are cut.
    times: usize,
}

/// What Go's `x/net/webdav` appends to a multistatus whose walk failed.
const GO_TRAILER: &str = "Internal Server Error";

#[derive(Clone)]
struct App {
    dav: Dav,
    lib: PathBuf,
    flags: Arc<Flags>,
}

async fn handle(State(app): State<App>, req: Request<Body>) -> Response<Body> {
    if req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some(AUTH)
    {
        return Response::builder()
            .status(401)
            .header("www-authenticate", "Basic realm=\"test\"")
            .body(Body::empty())
            .unwrap();
    }
    let answer = app
        .flags
        .answer
        .lock()
        .as_ref()
        .and_then(|a| a(req.method().as_str(), req.uri().path()));
    match answer {
        // Ends this connection's task without a word on stderr.
        Some(DROPPED) => std::panic::resume_unwind(Box::new("dropped")),
        Some(status) => {
            app.flags
                .log
                .lock()
                .push(format!("{} {} {status}", req.method(), req.uri().path()));
            let mut r = Response::builder().status(status);
            if status == 429 {
                r = r.header("retry-after", "7");
            }
            // Read the request to its end first, as real servers do: with bytes left
            // unread the connection is reset, and Windows then drops the answer too.
            let _ = axum::body::to_bytes(req.into_body(), usize::MAX).await;
            return r.body(Body::empty()).unwrap();
        }
        None => {}
    }
    let propfind = req.method().as_str() == "PROPFIND";
    let depth_header = req
        .headers()
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-")
        .to_string();
    app.flags.log.lock().push(format!(
        "{} {} {depth_header}",
        req.method(),
        req.uri().path()
    ));
    let propagate = propfind && app.flags.propagate.load(Ordering::SeqCst);
    let mut cut = None;
    if propfind && depth_header != "0" {
        let mut slot = app.flags.cut.lock();
        if let Some(c) = slot.as_mut().filter(|c| c.times > 0) {
            c.times -= 1;
            cut = Some(c.clone());
        }
    }
    if propfind && app.flags.redirect_folders.load(Ordering::SeqCst) {
        let path = req.uri().path();
        let rel = path.strip_prefix("/mokuro-reader").unwrap_or(path);
        if !path.ends_with('/') && app.lib.join(rel.trim_matches('/')).is_dir() {
            return Response::builder()
                .status(301)
                .header("location", format!("{path}/"))
                .body(Body::empty())
                .unwrap();
        }
    }
    let short_address = *app.flags.short_address.lock();
    if let Some(refusal) = short_address {
        let path = req.uri().path();
        let name = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
        let name = name.strip_prefix("/mokuro-reader").unwrap_or(&name);
        let to = req.headers().get("destination");
        let to = to.is_some_and(|d| d.as_bytes().ends_with(b"/"));
        // Of a MOVE or COPY both addresses are in the same form.
        let short = !path.ends_with('/') || req.headers().contains_key("destination") && !to;
        if short
            && app.lib.join(name.trim_matches('/')).is_dir()
            && let Some(status) = refusal(req.method().as_str())
        {
            return Response::builder()
                .status(status)
                .header("location", format!("{path}/"))
                .body(Body::empty())
                .unwrap();
        }
    }
    if propfind && req.uri().path().ends_with('/') {
        let status = *app.flags.slash_answer.lock();
        match status {
            Some(0) => std::panic::resume_unwind(Box::new("dropped")),
            Some(status) => {
                return Response::builder()
                    .status(status)
                    .body(Body::empty())
                    .unwrap();
            }
            None => {}
        }
    }
    if propfind {
        let depth = req
            .headers()
            .get("depth")
            .and_then(|v| v.to_str().ok())
            .map(str::to_ascii_lowercase);
        if app.flags.refuse_infinity.load(Ordering::SeqCst)
            && matches!(depth.as_deref(), None | Some("infinity"))
        {
            return Response::builder().status(403).body(Body::empty()).unwrap();
        }
        let injected = app.flags.inject.lock().clone();
        if let Some((path, xml)) = injected
            && req.uri().path() == path
        {
            return Response::builder()
                .status(207)
                .header("content-type", "application/xml; charset=utf-8")
                .body(Body::from(xml))
                .unwrap();
        }
    }
    let (mut parts, body) = req.into_parts();
    if app.flags.ignore_range.load(Ordering::SeqCst) {
        parts.headers.remove("range");
    }
    if app.flags.shallow.load(SeqCst) && depth_header.eq_ignore_ascii_case("infinity") {
        parts.headers.insert("depth", "1".parse().unwrap());
    }
    if app.flags.decodes_first.load(SeqCst)
        && let Some(to) = parts.headers.get_mut("destination")
    {
        *to = decoded_first(to.to_str().unwrap()).parse().unwrap();
    }
    // nginx deletes whatever a condition says.
    if short_address.is_some() && parts.method == "DELETE" {
        parts.headers.remove("if-match");
    }
    let weak = *app.flags.weak.lock();
    if propagate || weak.is_some() || cut.is_some() {
        parts.headers.remove("accept-encoding");
    }
    if PathCase::may_rewrite(&parts) {
        let dav = app.dav.clone();
        parts = bunko_core::mem::spawn_blocking(move || {
            dav.path_case().rewrite_request(&mut parts);
            parts
        })
        .await
        .unwrap();
    }
    let ctx = DavContext::user("admin", Role::Admin, Arc::new(NoHooks));
    let put = parts.method.as_str() == "PUT";
    // nginx: a PUT has to say how much it carries, an empty one too.
    let says = |h| parts.headers.contains_key(h);
    if put && !says("content-length") && !says("transfer-encoding") {
        return Response::builder().status(411).body(Body::empty()).unwrap();
    }
    let in_place = app.flags.in_place.lock().clone();
    if put && let Some(go_on) = in_place {
        return put_in_place(&app, &parts, body, go_on).await;
    }
    if let Some(to) = parts.headers.get("destination") {
        if app.flags.own_paths_only.load(SeqCst) && !to.as_bytes().starts_with(b"/") {
            return Response::builder().status(502).body(Body::empty()).unwrap();
        }
        if app.flags.ignore_overwrite.load(SeqCst) {
            parts.headers.insert("overwrite", "T".parse().unwrap());
        }
    }
    let mut resp = app.dav.handle(Request::from_parts(parts, body), ctx).await;
    let lose = &app.flags.lose_answer_to;
    if lose.load(SeqCst) > 0 && lose.fetch_sub(1, SeqCst) == 1 {
        std::panic::resume_unwind(Box::new("dropped"));
    }
    let ahead = *app.flags.ahead.lock();
    if !ahead.is_zero() {
        let now = httpdate::fmt_http_date(std::time::SystemTime::now() + ahead);
        resp.headers_mut().insert("date", now.parse().unwrap());
    }
    if put && app.flags.drop_put_etag.load(Ordering::SeqCst) {
        resp.headers_mut().remove("etag");
    }
    if propagate {
        resp = propagate_etags(&app.lib, resp).await;
    }
    if let Some(weak) = weak {
        resp = apache_tags(resp, weak).await;
    }
    if let Some(c) = cut {
        resp = cut_short(resp, &c).await;
    }
    resp
}

/// The `Destination` of a server that decodes it before it takes it apart: the path ends at a
/// `?`, and the last name in it at a `;`.
fn decoded_first(to: &str) -> String {
    let at = to.find("/mokuro-reader").unwrap();
    let path = percent_encoding::percent_decode_str(&to[at..])
        .decode_utf8()
        .unwrap();
    let path = path.split('?').next().unwrap();
    let name = path.rfind('/').unwrap();
    let end = path[name..].find(';').map_or(path.len(), |i| name + i);
    let path =
        percent_encoding::utf8_percent_encode(&path[..end], percent_encoding::NON_ALPHANUMERIC);
    format!("{}{}", &to[..at], path.to_string().replace("%2F", "/"))
}

/// A PUT that everyone can watch: it checks the conditions, empties the file and writes each
/// piece into it as it comes. What has come stays there when the connection breaks.
async fn put_in_place(
    app: &App,
    parts: &http::request::Parts,
    body: Body,
    go_on: GoOn,
) -> Response<Body> {
    let path = parts.uri.path();
    let rel = path.strip_prefix(ROOT).unwrap();
    let rel = percent_encoding::percent_decode_str(rel)
        .decode_utf8()
        .unwrap();
    let file = app.lib.join(rel.as_ref());
    let tag = async || {
        let head = Request::head(path).body(Body::empty()).unwrap();
        let ctx = DavContext::user("admin", Role::Admin, Arc::new(NoHooks));
        let resp = app.dav.handle(head, ctx).await;
        resp.headers().get("etag").cloned()
    };
    let refused = if file.is_dir() {
        Some(405)
    } else if !file.parent().unwrap().is_dir() {
        Some(409)
    } else if parts.headers.contains_key("if-none-match") && file.exists()
        || (parts.headers.get("if-match")).is_some_and(|_| !file.exists())
        || parts.headers.contains_key("if-match")
            && parts.headers.get("if-match") != tag().await.as_ref()
    {
        Some(412)
    } else {
        None
    };
    if let Some(status) = refused {
        let _ = axum::body::to_bytes(body, usize::MAX).await;
        return Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap();
    }
    let mut out = std::fs::File::create(&file).unwrap();
    app.dav.propfind_cache().invalidate();
    let mut pieces = body.into_data_stream();
    let mut size = 0;
    while let Some(piece) = pieces.next().await {
        let Ok(piece) = piece else {
            std::panic::resume_unwind(Box::new("dropped"));
        };
        out.write_all(&piece).unwrap();
        size += piece.len() as u64;
        app.dav.propfind_cache().invalidate();
        if !go_on(&rel, size) {
            std::panic::resume_unwind(Box::new("dropped"));
        }
    }
    drop(out);
    let mut resp = Response::builder().status(201).body(Body::empty()).unwrap();
    if let Some(tag) = tag().await {
        resp.headers_mut().insert("etag", tag);
    }
    resp
}

/// Every entity tag of the answer in quotes, with the mark of a weak one if `weak`.
async fn apache_tags(resp: Response<Body>, weak: bool) -> Response<Body> {
    let form = |tag: &str| {
        let mark = if weak { "W/" } else { "" };
        format!("{mark}\"{}\"", tag.trim_matches('"'))
    };
    let (mut parts, mut body) = resp.into_parts();
    if let Some(tag) = parts.headers.remove("etag") {
        let tag = form(tag.to_str().unwrap());
        parts.headers.insert("etag", tag.parse().unwrap());
    }
    if parts.status.as_u16() == 207 {
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let mut chunks = text.split("<D:getetag>");
        let mut out = chunks.next().unwrap().to_string();
        for chunk in chunks {
            let (tag, rest) = chunk.split_once('<').unwrap();
            out.push_str(&format!("<D:getetag>{}<{rest}", form(tag)));
        }
        parts.headers.remove("content-length");
        body = Body::from(out);
    }
    Response::from_parts(parts, body)
}

/// Leave out the response naming `cut.at` and every later one; close the document.
async fn cut_short(resp: Response<Body>, cut: &Cut) -> Response<Body> {
    if resp.status().as_u16() != 207 {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let mut chunks = text.split("<D:response>");
    let mut out = chunks.next().unwrap().to_string();
    let mut dropped = false;
    for chunk in chunks {
        let href = &chunk[..chunk.find("</D:href>").unwrap()];
        if href.contains(cut.at) {
            dropped = true;
            break;
        }
        out.push_str("<D:response>");
        out.push_str(chunk);
    }
    if dropped {
        out.push_str("</D:multistatus>");
        out.push_str(cut.trailer);
    }
    parts.headers.remove("content-length");
    Response::from_parts(parts, Body::from(out))
}

/// A digest of everything below `dir` (names, sizes, mtimes), as a folder ETag.
fn subtree_tag(dir: &Path) -> String {
    fn feed(dir: &Path, h: &mut Sha256) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let meta = e.metadata().unwrap();
            h.update(e.file_name().as_encoded_bytes());
            h.update([u8::from(meta.is_dir())]);
            if meta.is_dir() {
                feed(&e.path(), h);
            } else {
                let t = meta.modified().unwrap();
                h.update(format!("{t:?}-{}", meta.len()).as_bytes());
            }
            h.update([0]);
        }
    }
    let mut h = Sha256::new();
    feed(dir, &mut h);
    format!("\"p-{}\"", &hex::encode(h.finalize())[..16])
}

/// Rewrite each folder's ETag in a multistatus to [`subtree_tag`].
async fn propagate_etags(lib: &Path, resp: Response<Body>) -> Response<Body> {
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let mut out = String::new();
    for (i, chunk) in text.split("<D:response>").enumerate() {
        if i > 0 {
            out.push_str("<D:response>");
        }
        let open = "<D:getetag>";
        if chunk.contains("<D:collection />")
            && let (Some(a), Some(b)) = (chunk.find(open), chunk.find("</D:getetag>"))
            && let (Some(h0), Some(h1)) = (chunk.find("<D:href>"), chunk.find("</D:href>"))
        {
            let href = &chunk[h0 + "<D:href>".len()..h1];
            let rel = href
                .strip_prefix("/mokuro-reader")
                .unwrap()
                .trim_matches('/');
            let rel = percent_encoding::percent_decode_str(rel)
                .decode_utf8()
                .unwrap();
            out.push_str(&chunk[..a + open.len()]);
            out.push_str(&subtree_tag(&lib.join(rel.as_ref())));
            out.push_str(&chunk[b..]);
        } else {
            out.push_str(chunk);
        }
    }
    parts.headers.remove("content-length");
    Response::from_parts(parts, Body::from(out))
}

struct Server {
    _dir: tempfile::TempDir,
    lib: PathBuf,
    dav: Dav,
    url: String,
    flags: Arc<Flags>,
    state: tempfile::TempDir,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        let lib = base.join("library");
        std::fs::create_dir_all(lib.join("series")).unwrap();
        std::fs::create_dir_all(lib.join("Other/a")).unwrap();
        std::fs::write(lib.join("series/vol1.cbz"), b"volume one bytes").unwrap();
        std::fs::write(lib.join("series/vol1.mokuro"), b"{\"pages\":[]}").unwrap();
        std::fs::write(lib.join("Other/a/b.txt"), b"deep").unwrap();
        std::fs::write(lib.join("catalog.json"), b"{}").unwrap();
        let dav = Dav::new(&StorageLayout::new(&base), DavConfig::default()).unwrap();
        let flags = Arc::new(Flags::default());
        let lib = std::fs::canonicalize(lib).unwrap();
        let app = Router::new().fallback(handle).with_state(App {
            dav: dav.clone(),
            lib: lib.clone(),
            flags: flags.clone(),
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Server {
            _dir: dir,
            lib,
            dav,
            url: format!("http://{addr}/"),
            flags,
            state: tempfile::tempdir().unwrap(),
        }
    }

    fn cfg(&self) -> WebDavConfig {
        WebDavConfig {
            url: self.url.clone(),
            username: "admin".into(),
            password: "secret".into(),
            folder: "mokuro-reader".into(),
            allow_http: true,
            allow_bunko_backend_for_tests: true,
            state_dir: self.state.path().to_path_buf(),
            disable_cas: false,
            probe_timeout: None,
        }
    }

    /// [`Self::cfg`] for a server that fails: the pauses of the probe are short.
    fn hasty(&self) -> WebDavConfig {
        WebDavConfig {
            probe_timeout: Some(Duration::from_secs(3)),
            ..self.cfg()
        }
    }

    async fn connect(&self) -> WebDavBackend {
        WebDavBackend::connect(self.cfg()).await.unwrap()
    }

    /// A change made straight on the served disk, as another client or the host would;
    /// the listing cache is dropped as the server's watcher would.
    fn out_of_band(&self, f: impl FnOnce(&Path)) {
        f(&self.lib);
        self.dav.propfind_cache().invalidate();
    }
}

fn source(dir: &Path, name: &str, data: &[u8]) -> (PathBuf, u64, [u8; 32]) {
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    (p, data.len() as u64, Sha256::digest(data).into())
}

async fn upload(
    b: &WebDavBackend,
    to: UploadTarget<'_>,
    tmp: &Path,
    data: &[u8],
) -> Result<RNode, BErr> {
    let (path, size, sha256) = source(tmp, "src.bin", data);
    let mut op = OpCtx {
        op_id: "op1".into(),
        resume: None,
    };
    b.upload(
        to,
        UploadSource::File {
            path: &path,
            size,
            sha256,
        },
        &mut op,
    )
    .await
}

async fn overwrite(
    b: &WebDavBackend,
    pid: &str,
    if_cver: Option<&str>,
    tmp: &Path,
    data: &[u8],
) -> Result<RNode, BErr> {
    let (path, size, sha256) = source(tmp, "src.bin", data);
    let mut op = OpCtx {
        op_id: "op2".into(),
        resume: None,
    };
    b.overwrite(
        pid,
        if_cver,
        UploadSource::File {
            path: &path,
            size,
            sha256,
        },
        &mut op,
    )
    .await
}

/// The request log since the last call, emptied.
fn take_log(s: &Server) -> Vec<String> {
    std::mem::take(&mut *s.flags.log.lock())
}

async fn read_all(b: &WebDavBackend, pid: &str) -> Vec<u8> {
    read_to_vec(b.read(pid, None, None).await.unwrap())
        .await
        .unwrap()
}

async fn listed(b: &WebDavBackend) -> BTreeMap<String, RNode> {
    let mut out = BTreeMap::new();
    b.list_all(&[String::new()], &mut |n| {
        out.insert(n.pid.clone(), n);
    })
    .await
    .unwrap();
    out
}

fn dotfiles(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect()
}

#[tokio::test]
async fn probe_reports_what_bunko_dav_does() {
    let s = Server::start().await;
    let b = s.connect().await;
    let p = b.probe();
    assert!(p.folder_exists && p.writable, "{p:?}");
    assert!(p.bunko, "X-Mokuro-Put on OPTIONS");
    assert!(p.depth_infinity);
    assert!(p.range);
    assert!(p.strong_etags);
    assert!(p.if_match);
    assert!(p.if_none_match);
    // The server resolves library paths as on NTFS.
    assert_eq!(p.case_sensitive, Some(false));
    // Folder ETags are the folder's own mtime: nothing propagates upwards.
    assert!(!p.nested_propagation);
    assert_eq!(p.hash_kind, None);
    let caps = b.caps();
    assert!(caps.cas_create && caps.cas_overwrite && caps.pinned_read && caps.range);
    assert!(caps.path_ids && caps.server_copy && !caps.push);
    assert!(caps.atomic_replace);
    assert_eq!(caps.mtime_granularity_ns, 1_000_000_000);
    // The probe cleans up after itself.
    assert!(dotfiles(&s.lib).is_empty(), "{:?}", dotfiles(&s.lib));
}

#[tokio::test]
async fn probe_sees_a_server_without_infinity_or_ranges() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    s.flags.ignore_range.store(true, Ordering::SeqCst);
    let b = s.connect().await;
    let p = b.probe();
    assert!(!p.depth_infinity && !p.range, "{p:?}");
    assert!(p.if_match && p.if_none_match);
}

#[tokio::test]
async fn refusals_at_connect() {
    let s = Server::start().await;
    let err = WebDavBackend::connect(WebDavConfig {
        allow_bunko_backend_for_tests: false,
        ..s.cfg()
    })
    .await
    .err()
    .unwrap();
    assert_eq!(err, BErr::Fatal(BUNKO_BACKEND_REFUSED.into()));
    // Refused before the probe wrote anything.
    let log = s.flags.log.lock().clone();
    assert!(
        log.iter()
            .all(|l| l.starts_with("OPTIONS ") || l.starts_with("PROPFIND ")),
        "{log:?}"
    );

    // A loopback server (this mock, on 127.0.0.1) needs no allow_http: its http never
    // leaves the machine.
    assert!(s.url.starts_with("http://127.0.0.1"), "{}", s.url);
    WebDavBackend::connect(WebDavConfig {
        allow_http: false,
        ..s.cfg()
    })
    .await
    .unwrap();
    // Any other host is refused before a request is made.
    for url in [
        "http://nas.invalid/dav",
        "http://localhost.invalid/dav",
        "http://127.0.0.1.invalid/dav",
        "http://192.0.2.1/dav",
    ] {
        let err = WebDavBackend::connect(WebDavConfig {
            allow_http: false,
            url: url.into(),
            ..s.cfg()
        })
        .await
        .err()
        .unwrap();
        assert!(
            matches!(&err, BErr::Fatal(m) if m.contains("http://")),
            "{url}: {err:?}"
        );
    }

    let err = WebDavBackend::connect(WebDavConfig {
        password: "wrong".into(),
        ..s.cfg()
    })
    .await
    .err()
    .unwrap();
    assert_eq!(err, BErr::AuthExpired);
}

#[tokio::test]
async fn locate_and_create_roots() {
    let s = Server::start().await;
    let b = s.connect().await;
    let roots = b.locate_roots("mokuro-reader").await.unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].pid, "");
    assert_eq!(roots[0].parent, None);
    assert_eq!(roots[0].name_raw, b"mokuro-reader");
    assert!(roots[0].is_dir);
    assert_eq!(
        b.create_root("mokuro-reader").await.err(),
        Some(BErr::NameConflict)
    );

    // A folder that does not exist yet: nothing to probe in, until it is created.
    let b = WebDavBackend::connect(WebDavConfig {
        folder: "mokuro-reader/nested/lib".into(),
        ..s.cfg()
    })
    .await
    .unwrap();
    assert!(!b.probe().folder_exists);
    assert!(!b.caps().cas_create);
    assert!(b.locate_roots("lib").await.unwrap().is_empty());
    // Its parent is missing too.
    assert_eq!(b.create_root("lib").await.err(), Some(BErr::NotFound));
    std::fs::create_dir(s.lib.join("nested")).unwrap();
    let root = b.create_root("lib").await.unwrap();
    assert_eq!((root.pid.as_str(), root.parent.clone()), ("", None));
    assert_eq!(root.name_raw, b"lib");
    assert!(s.lib.join("nested/lib").is_dir());
    let p = b.probe();
    assert!(p.folder_exists && p.writable && p.if_match, "{p:?}");
    assert!(b.caps().cas_create);
    assert_eq!(b.locate_roots("lib").await.unwrap(), vec![root]);
    assert!(dotfiles(&s.lib.join("nested/lib")).is_empty());

    // A root that is a child of the folder (`folder` names its parent).
    let b = WebDavBackend::connect(WebDavConfig {
        folder: "mokuro-reader/nested".into(),
        ..s.cfg()
    })
    .await
    .unwrap();
    let roots = b.locate_roots("lib").await.unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].pid, "lib");
    assert_eq!(roots[0].parent.as_deref(), Some(""));
}

async fn check_listing(s: &Server) {
    let b = s.connect().await;
    let all = listed(&b).await;
    let pids: BTreeSet<&str> = all.keys().map(String::as_str).collect();
    let want: BTreeSet<&str> = [
        "Other",
        "Other/a",
        "Other/a/b.txt",
        "catalog.json",
        "series",
        "series/vol1.cbz",
        "series/vol1.mokuro",
    ]
    .into_iter()
    .collect();
    assert_eq!(pids, want);
    let v = &all["series/vol1.cbz"];
    assert_eq!(v.parent.as_deref(), Some("series"));
    assert_eq!(v.name_raw, b"vol1.cbz");
    assert!(!v.is_dir);
    assert_eq!(v.size, 16);
    assert_eq!(v.version, v.cver);
    assert_eq!(v.pin.as_deref(), Some(v.cver.as_str()));
    assert!(v.base_mtime_ms > 0 && v.base_mtime_ms % 1000 == 0);
    assert!(v.created_ms > 0);
    assert!(all["Other/a"].is_dir);
    assert_eq!(all["Other/a"].pin, None);
    // A stat agrees with the listing.
    assert_eq!(b.stat("series/vol1.cbz").await.unwrap().as_ref(), Some(v));

    let mut children = Vec::new();
    b.list_dir("series", &mut |n| children.push(n.pid))
        .await
        .unwrap();
    children.sort();
    assert_eq!(children, ["series/vol1.cbz", "series/vol1.mokuro"]);
    assert_eq!(
        b.list_dir("series/vol1.cbz", &mut |_| {}).await.err(),
        Some(BErr::NotFound)
    );
    assert_eq!(
        b.list_dir("missing", &mut |_| {}).await.err(),
        Some(BErr::NotFound)
    );
}

#[tokio::test]
async fn list_all_with_depth_infinity() {
    let s = Server::start().await;
    check_listing(&s).await;
}

#[tokio::test]
async fn list_all_with_recursive_depth_1() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    check_listing(&s).await;
}

/// A merge looks at folders by id: at the one it moves into, and at the one it emptied.
#[tokio::test]
async fn a_folder_is_found_on_a_server_that_wants_its_final_slash() {
    let s = Server::start().await;
    let b = s.connect().await;
    let mut listed = Vec::new();
    b.list_dir("Other", &mut |n| listed.push(n)).await.unwrap();
    s.flags.redirect_folders.store(true, Ordering::SeqCst);
    for pid in ["Other/a", "series"] {
        let n = b.stat(pid).await.unwrap().unwrap();
        assert!(n.is_dir && n.pid == pid, "{n:?}");
    }
    assert_eq!(b.stat("Other/a").await.unwrap().as_ref(), Some(&listed[0]));
    // Files and absent names cost one request, as before.
    take_log(&s);
    assert!(!b.stat("series/vol1.cbz").await.unwrap().unwrap().is_dir);
    assert_eq!(b.stat("nope").await.unwrap(), None);
    assert_eq!(take_log(&s).len(), 2);
}

/// An error of the look with the final slash is not hidden behind the redirect: a merge
/// waits for one that may pass, and gives up on the redirect.
#[tokio::test]
async fn a_failed_look_at_a_redirected_folder_says_why() {
    let s = Server::start().await;
    let b = s.connect().await;
    s.flags.redirect_folders.store(true, Ordering::SeqCst);
    let look = async |status: u16| {
        *s.flags.slash_answer.lock() = Some(status);
        b.stat("Other/a").await.unwrap_err()
    };
    for status in [0, 500, 503] {
        let e = look(status).await;
        assert!(matches!(e, BErr::Transient(_)), "{status}: {e:?}");
    }
    assert_eq!(look(429).await, BErr::Throttled(None));
    assert_eq!(look(401).await, BErr::AuthExpired);
    // Nothing better to say: the first answer.
    for status in [400, 404] {
        let e = look(status).await;
        assert!(
            matches!(&e, BErr::Fatal(m) if m.contains("redirected (301)")),
            "{status}: {e:?}"
        );
    }
    *s.flags.slash_answer.lock() = None;
    assert!(b.stat("Other/a").await.unwrap().unwrap().is_dir);
}

/// A folder that was moved or renamed there is reported as done, with its new id.
#[tokio::test]
async fn a_folder_moves_on_a_server_that_wants_its_final_slash() {
    let s = Server::start().await;
    let b = s.connect().await;
    s.flags.redirect_folders.store(true, Ordering::SeqCst);
    let moved = b.update("Other/a", Some("series"), None, None).await;
    let moved = moved.unwrap();
    assert!(moved.is_dir && moved.pid == "series/a", "{moved:?}");
    assert_eq!(moved.parent.as_deref(), Some("series"));
    assert!(s.lib.join("series/a/b.txt").is_file() && !s.lib.join("Other/a").exists());
    let renamed = b.update("series/a", None, Some("c"), None).await.unwrap();
    assert!(renamed.is_dir && renamed.pid == "series/c", "{renamed:?}");
    assert!(s.lib.join("series/c/b.txt").is_file() && !s.lib.join("series/a").exists());
    // Nothing to change.
    let same = b.update("series/c", None, Some("c"), None).await.unwrap();
    assert_eq!(same, renamed);
    // A folder that has the name already.
    let f = b.stat("series/vol1.cbz").await.unwrap().unwrap();
    assert_eq!(
        b.update(&f.pid, None, Some("c"), Some(&f.cver)).await.err(),
        Some(BErr::NameConflict)
    );
}

/// Servers that want a folder's final `/` are connected with everything they can do, and
/// the probe folder goes, one left from before too.
#[tokio::test]
async fn a_server_that_wants_final_slashes_is_probed_like_any_other() {
    let s = Server::start().await;
    let plain = s.connect().await.probe();
    assert!(plain.writable && plain.range && plain.if_match, "{plain:?}");
    for (server, refusal) in [("apache", APACHE), ("nginx", NGINX)] {
        *s.flags.short_address.lock() = Some(refusal);
        for left in [false, true] {
            if left {
                s.out_of_band(|lib| std::fs::create_dir_all(lib.join(".bunko-probe-d/n")).unwrap());
            }
            let b = WebDavBackend::connect(s.cfg()).await;
            let b = b.unwrap_or_else(|e| panic!("{server}, a folder left {left}: {e:?}"));
            assert_eq!(b.probe(), plain, "{server}, a folder left {left}");
            // Asks which names the server keeps, in a folder of its own. A disk of Windows
            // has none with a control character.
            let kept = match cfg!(windows) {
                true => Err(BErr::InvalidName),
                false => Ok(()),
            };
            assert_eq!(b.accepts_name("Icon␛013", false).await, kept, "{server}");
            assert_eq!(dotfiles(&s.lib), Vec::<String>::new(), "{server}");
        }
    }
}

/// A folder is moved, copied and deleted on them, and a file costs no more requests.
#[tokio::test]
async fn a_folder_is_moved_copied_and_deleted_on_a_server_that_wants_its_final_slash() {
    let s = Server::start().await;
    let b = s.connect().await;
    let there = |p: &str| s.lib.join(p).exists();
    for (server, refusal) in [("apache", APACHE), ("nginx", NGINX), ("405", REFUSES_405)] {
        *s.flags.short_address.lock() = Some(refusal);
        let n = b
            .update_folder("Other/a", Some("series"), Some("c d"))
            .await;
        assert_eq!(n.expect(server).pid, "series/c d", "{server}");
        assert!(there("series/c d/b.txt") && !there("Other/a"), "{server}");
        let n = b.copy("series/c d", "Other", "a").await;
        assert!(n.expect(server).is_dir, "{server}");
        assert!(there("series/c d/b.txt") && there("Other/a/b.txt"));
        // A name that is taken.
        assert_eq!(
            b.update_folder("series/c d", Some("Other"), Some("a"))
                .await,
            Err(BErr::NameConflict),
            "{server}"
        );
        let (found, _) = b.find_named("series", "c d").await.expect(server);
        assert!(found[0].is_dir, "{server}");
        b.trash_folder("series/c d", &[]).await.expect(server);
        assert!(!there("series/c d") && there("series/vol1.cbz"), "{server}");
        // Gone already.
        assert_eq!(b.trash_folder("series/c d", &[]).await, Err(BErr::NotFound));

        std::fs::write(s.lib.join("series/x"), b"x").unwrap();
        s.dav.propfind_cache().invalidate();
        take_log(&s);
        b.update("series/x", None, Some("y"), None).await.unwrap();
        b.trash("series/y", None).await.unwrap();
        assert_eq!(take_log(&s).len(), 3, "{server}");
    }
}

/// rclone refuses a name that is too long for the disk with a 403, and then does not list the
/// folder for a while. Such a name is refused before, and not tried again and again.
#[tokio::test]
async fn a_403_for_a_name_no_disk_holds_is_about_the_name() {
    let s = Server::start().await;
    let b = WebDavBackend::connect(WebDavConfig {
        disable_cas: true,
        ..s.cfg()
    })
    .await
    .unwrap();
    // The disk under this server may count letters and take the name.
    let too_long = |path: &str| {
        let name = path.rsplit('/').next().unwrap();
        percent_encoding::percent_decode_str(name).count() > 255
    };
    answer(&s, move |m, path| {
        (m == "MOVE" || m == "PUT" && too_long(path)).then_some(403)
    });
    let tmp = tempfile::tempdir().unwrap();
    let write = async |name: &str| upload(&b, new_in("series", name), tmp.path(), b"x").await;
    let long = format!("{}.mokuro", "巻".repeat(83));
    assert_eq!(long.len(), 256);
    take_log(&s);
    assert_eq!(write(&long).await.err(), Some(BErr::InvalidName));
    let log = take_log(&s);
    assert!(!log.iter().any(|l| l.starts_with("MOVE")), "{log:?}");
    let r = write("vol2.mokuro").await;
    assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
}

/// The delete or move of a file that finds a folder is refused, and never sent again as one
/// of a folder.
#[tokio::test]
async fn the_delete_or_move_of_a_file_is_not_repeated_for_a_folder() {
    let s = Server::start().await;
    let b = s.connect().await;
    for refusal in [APACHE, NGINX, REFUSES_405] {
        *s.flags.short_address.lock() = Some(refusal);
        take_log(&s);
        let gone = Err(BErr::PreconditionFailed);
        assert_eq!(b.trash("Other/a", None).await, gone);
        assert_eq!(b.trash("Other/a", Some("\"x\"")).await, gone);
        assert_eq!(b.delete_permanent("Other/a").await, gone);
        let r = b.update("Other/a", None, Some("b"), None).await;
        assert_eq!(r.unwrap_err(), BErr::PreconditionFailed);
        let log = take_log(&s);
        let again = |l: &String| {
            ["DELETE", "MOVE"]
                .iter()
                .any(|m| l.starts_with(&format!("{m} /mokuro-reader/Other/a/")))
        };
        assert!(!log.iter().any(again), "{log:?}");
        assert!(s.lib.join("Other/a/b.txt").is_file());
    }
}

/// A 409 for a DELETE says that the server did not do it. The node counts as gone only when
/// the server says so when asked for it.
#[tokio::test]
async fn a_409_for_a_delete_is_a_refusal() {
    let s = Server::start().await;
    let b = s.connect().await;
    answer(&s, |m, _| (m == "DELETE").then_some(409));
    let refused = |r: Result<(), BErr>, what: &str| match r {
        Err(BErr::Fatal(m)) => assert!(m.contains("refused to delete"), "{what}: {m}"),
        r => panic!("{what}: {r:?}"),
    };
    refused(b.trash("series/vol1.cbz", None).await, "a file");
    refused(b.delete_permanent("series/vol1.cbz").await, "for good");
    refused(b.trash_folder("series", &[]).await, "a folder");
    assert_eq!(b.trash("nope", None).await, Err(BErr::NotFound));
    assert_eq!(b.trash_folder("nope", &[]).await, Err(BErr::NotFound));
    // The question itself fails: no answer about the node, and it may pass.
    for looks in [500, 503, DROPPED] {
        answer(&s, move |m, _| match m {
            "DELETE" => Some(409),
            "PROPFIND" => Some(looks),
            _ => None,
        });
        for r in [
            b.trash("nope", None).await,
            b.trash_folder("series", &[]).await,
        ] {
            assert!(matches!(r, Err(BErr::Transient(_))), "{looks}: {r:?}");
        }
    }
}

#[tokio::test]
async fn find_named_is_exact() {
    let s = Server::start().await;
    let b = s.connect().await;
    let (found, t) = b.find_named("series", "vol1.cbz").await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].pid, "series/vol1.cbz");
    assert!(t.0 > 0);
    // The host folds case, but the name asked for is not the one stored.
    assert!(
        b.find_named("series", "VOL1.cbz")
            .await
            .unwrap()
            .0
            .is_empty()
    );
    assert!(b.find_named("series", "nope").await.unwrap().0.is_empty());
    assert_eq!(
        b.find_named("missing", "x").await.err(),
        Some(BErr::NotFound)
    );
}

#[tokio::test]
async fn upload_with_cas() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    let new = UploadTarget::New {
        parent: "series",
        name: "vol2.mokuro",
    };
    let n = upload(&b, new, tmp.path(), b"first").await.unwrap();
    assert_eq!(n.pid, "series/vol2.mokuro");
    assert_eq!(n.size, 5);
    assert_eq!(read_all(&b, &n.pid).await, b"first");
    // If-None-Match: * — a second create loses.
    assert_eq!(
        upload(&b, new, tmp.path(), b"other").await.err(),
        Some(BErr::PreconditionFailed)
    );
    // A folder in the way.
    let dir = UploadTarget::New {
        parent: "",
        name: "series",
    };
    assert_eq!(
        upload(&b, dir, tmp.path(), b"x").await.err(),
        Some(BErr::NameConflict)
    );
    let r = UploadTarget::Replace {
        pid: &n.pid,
        if_cver: Some(&n.cver),
    };
    let n2 = upload(&b, r, tmp.path(), b"second!").await.unwrap();
    assert_ne!(n2.cver, n.cver);
    assert_eq!(read_all(&b, &n.pid).await, b"second!");
    // A stale base: If-Match fails.
    assert_eq!(
        upload(&b, r, tmp.path(), b"third").await.err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(read_all(&b, &n.pid).await, b"second!");
    // Without a base: a plain replace.
    let n3 = upload(
        &b,
        UploadTarget::Replace {
            pid: &n.pid,
            if_cver: None,
        },
        tmp.path(),
        b"fourth",
    )
    .await
    .unwrap();
    assert_ne!(n3.cver, n2.cver);
    assert_eq!(read_all(&b, &n.pid).await, b"fourth");
    // Missing parent.
    assert_eq!(
        upload(
            &b,
            UploadTarget::New {
                parent: "missing",
                name: "x"
            },
            tmp.path(),
            b"x"
        )
        .await
        .err(),
        Some(BErr::NotFound)
    );
    assert_eq!(
        upload(
            &b,
            UploadTarget::New {
                parent: "series",
                name: "a/b"
            },
            tmp.path(),
            b"x"
        )
        .await
        .err(),
        Some(BErr::InvalidName)
    );
    assert!(dotfiles(&s.lib.join("series")).is_empty());
}

/// The Status fast path (queue file v2 §6.6): with CAS, an overwrite is one PUT
/// with `If-Match`, and its answer's `ETag` is the version a listing then reports.
#[tokio::test]
async fn overwrite_with_cas_is_one_put() {
    let s = Server::start().await;
    let b = s.connect().await;
    // bunko-dav lists `getetag` unquoted and answers a PUT with it quoted.
    assert_eq!(b.probe().put_etag, PutEtag::Unquoted);
    let tmp = tempfile::tempdir().unwrap();
    let new = UploadTarget::New {
        parent: "series",
        name: "queue.json",
    };
    let n = upload(&b, new, tmp.path(), b"first").await.unwrap();
    take_log(&s);
    let n2 = overwrite(&b, &n.pid, Some(&n.cver), tmp.path(), b"second!")
        .await
        .unwrap();
    assert_eq!(
        take_log(&s),
        vec!["PUT /mokuro-reader/series/queue.json -"],
        "no stat before or after"
    );
    assert_eq!(read_all(&b, &n.pid).await, b"second!");
    let listed = b.stat(&n.pid).await.unwrap().unwrap();
    assert_ne!(n2.cver, n.cver);
    assert_eq!(
        n2.cver, listed.cver,
        "the answer's version is the listing's"
    );
    assert_eq!(n2.version, listed.version);
    assert_eq!(n2.pin, listed.pin);
    assert_eq!(
        (n2.pid.as_str(), n2.parent.as_deref(), n2.size),
        ("series/queue.json", Some("series"), 7)
    );
    assert_eq!(n2.name_raw, b"queue.json");
    // A version that no longer holds: 412, nothing written.
    assert_eq!(
        overwrite(&b, &n.pid, Some(&n.cver), tmp.path(), b"third")
            .await
            .err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(read_all(&b, &n.pid).await, b"second!");
    // A file that is gone: `If-Match` fails, and the name is not created.
    s.out_of_band(|lib| std::fs::remove_file(lib.join("series/queue.json")).unwrap());
    assert_eq!(
        overwrite(&b, &n.pid, Some(&n2.cver), tmp.path(), b"fourth")
            .await
            .err(),
        Some(BErr::PreconditionFailed)
    );
    assert!(!s.lib.join("series/queue.json").exists());
}

/// A server whose PUT answers carry no `ETag`: the overwrite is the PUT and one stat.
#[tokio::test]
async fn overwrite_without_a_put_etag_stats_once() {
    let s = Server::start().await;
    s.flags.drop_put_etag.store(true, Ordering::SeqCst);
    let b = s.connect().await;
    assert_eq!(b.probe().put_etag, PutEtag::Unusable);
    assert!(b.caps().cas_overwrite);
    let tmp = tempfile::tempdir().unwrap();
    let new = UploadTarget::New {
        parent: "series",
        name: "queue.json",
    };
    let n = upload(&b, new, tmp.path(), b"first").await.unwrap();
    take_log(&s);
    let n2 = overwrite(&b, &n.pid, Some(&n.cver), tmp.path(), b"second!")
        .await
        .unwrap();
    assert_eq!(
        take_log(&s),
        vec![
            "PUT /mokuro-reader/series/queue.json -",
            "PROPFIND /mokuro-reader/series/queue.json 0",
        ]
    );
    assert_eq!(n2.cver, b.stat(&n.pid).await.unwrap().unwrap().cver);
}

/// Without CAS an overwrite is the temporary name, a look at it and at the file it
/// replaces, its MOVE and one stat.
#[tokio::test]
async fn overwrite_without_cas_goes_through_a_temporary_name() {
    let s = Server::start().await;
    let b = WebDavBackend::connect(WebDavConfig {
        disable_cas: true,
        ..s.cfg()
    })
    .await
    .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let new = UploadTarget::New {
        parent: "series",
        name: "queue.json",
    };
    let n = upload(&b, new, tmp.path(), b"first").await.unwrap();
    take_log(&s);
    let n2 = overwrite(&b, &n.pid, Some(&n.cver), tmp.path(), b"second!")
        .await
        .unwrap();
    let log = take_log(&s);
    assert_eq!(log.len(), 5, "{log:?}");
    let stat = "PROPFIND /mokuro-reader/series/queue.json 0";
    assert!(log[0].starts_with("PUT /mokuro-reader/series/.bunko-"));
    assert!(log[1].starts_with("PROPFIND /mokuro-reader/series/.bunko-"));
    assert_eq!(log[2], stat);
    assert!(log[3].starts_with("MOVE /mokuro-reader/series/.bunko-"));
    assert_eq!(log[4], stat);
    assert_eq!(read_all(&b, &n2.pid).await, b"second!");
}

#[tokio::test]
async fn upload_without_cas_goes_through_a_temporary_name() {
    let s = Server::start().await;
    let b = WebDavBackend::connect(WebDavConfig {
        disable_cas: true,
        ..s.cfg()
    })
    .await
    .unwrap();
    let caps = b.caps();
    assert!(!caps.cas_create && !caps.cas_overwrite && !caps.pinned_read);
    let tmp = tempfile::tempdir().unwrap();
    let new = UploadTarget::New {
        parent: "series",
        name: "vol2.mokuro",
    };
    let n = upload(&b, new, tmp.path(), b"first").await.unwrap();
    assert_eq!(n.pin, None);
    assert_eq!(read_all(&b, &n.pid).await, b"first");
    // MOVE Overwrite: F still refuses to replace on a create.
    assert_eq!(
        upload(&b, new, tmp.path(), b"other").await.err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(read_all(&b, &n.pid).await, b"first");
    // A replace looks at the version that is there, where it was told one.
    let over = |if_cver| UploadTarget::Replace {
        pid: &n.pid,
        if_cver,
    };
    let stale = upload(&b, over(Some("stale")), tmp.path(), b"second!").await;
    assert_eq!(stale.err(), Some(BErr::PreconditionFailed));
    assert_eq!(read_all(&b, &n.pid).await, b"first");
    for (base, data) in [(Some(&*n.cver), "second!"), (None, "third")] {
        let n2 = upload(&b, over(base), tmp.path(), data.as_bytes()).await;
        assert_ne!(n2.unwrap().cver, n.cver);
        assert_eq!(read_all(&b, &n.pid).await, data.as_bytes());
    }
    // No staging file is left behind, and none is ever listed.
    assert!(dotfiles(&s.lib.join("series")).is_empty());
    std::fs::write(s.lib.join("series/.vol9.cbz.bunko-x.tmp"), b"half").unwrap();
    s.dav.propfind_cache().invalidate();
    assert!(!listed(&b).await.keys().any(|p| p.contains(".bunko-")));
}

#[tokio::test]
async fn ranged_and_pinned_reads() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    let n = upload(
        &b,
        UploadTarget::New {
            parent: "",
            name: "digits.bin",
        },
        tmp.path(),
        b"0123456789",
    )
    .await
    .unwrap();
    let read = |pin: Option<String>, range| {
        let b = &b;
        async move {
            match b.read("digits.bin", pin.as_deref(), range).await {
                Ok(body) => Ok(read_to_vec(body).await.unwrap()),
                Err(e) => Err(e),
            }
        }
    };
    assert_eq!(read(None, Some((2, Some(5)))).await.unwrap(), b"2345");
    assert_eq!(read(None, Some((7, None))).await.unwrap(), b"789");
    assert_eq!(read(n.pin.clone(), None).await.unwrap(), b"0123456789");
    // A server that ignores Range: the driver skips to the offset itself.
    s.flags.ignore_range.store(true, Ordering::SeqCst);
    assert_eq!(read(None, Some((2, Some(5)))).await.unwrap(), b"2345");
    assert_eq!(read(n.pin.clone(), Some((7, None))).await.unwrap(), b"789");
    s.flags.ignore_range.store(false, Ordering::SeqCst);
    // Replaced: the old pin no longer reads.
    let n2 = upload(
        &b,
        UploadTarget::Replace {
            pid: &n.pid,
            if_cver: Some(&n.cver),
        },
        tmp.path(),
        b"abcdefghij",
    )
    .await
    .unwrap();
    assert_eq!(
        read(n.pin.clone(), Some((0, Some(3)))).await.err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(
        read(n2.pin.clone(), Some((0, Some(3)))).await.unwrap(),
        b"abcd"
    );
    assert_eq!(
        b.read("nope.bin", None, None).await.err(),
        Some(BErr::NotFound)
    );
}

#[tokio::test]
async fn mkdir_move_copy_delete() {
    let s = Server::start().await;
    let b = s.connect().await;
    let op = OpCtx::default();
    let d = b.mkdir("", "New Series", &op).await.unwrap();
    assert!(d.is_dir);
    assert_eq!(
        (d.pid.as_str(), d.parent.as_deref()),
        ("New Series", Some(""))
    );
    assert!(s.lib.join("New Series").is_dir());
    assert_eq!(
        b.mkdir("", "New Series", &op).await.err(),
        Some(BErr::NameConflict)
    );
    assert_eq!(
        b.mkdir("missing", "x", &op).await.err(),
        Some(BErr::NotFound)
    );

    // Move into another folder.
    let m = b.stat("series/vol1.mokuro").await.unwrap().unwrap();
    let moved = b
        .update(&m.pid, Some("New Series"), None, Some(&m.cver))
        .await
        .unwrap();
    assert_eq!(moved.pid, "New Series/vol1.mokuro");
    assert_eq!(moved.parent.as_deref(), Some("New Series"));
    assert!(s.lib.join("New Series/vol1.mokuro").is_file());
    assert!(!s.lib.join("series/vol1.mokuro").exists());
    // Rename in place.
    let renamed = b
        .update(&moved.pid, None, Some("v1.mokuro"), None)
        .await
        .unwrap();
    assert_eq!(renamed.pid, "New Series/v1.mokuro");
    // Overwrite: F.
    assert_eq!(
        b.update(
            "series/vol1.cbz",
            Some("New Series"),
            Some("v1.mokuro"),
            None
        )
        .await
        .err(),
        Some(BErr::NameConflict)
    );
    // A stale if_cver.
    assert_eq!(
        b.update("series/vol1.cbz", None, Some("x.cbz"), Some("\"stale\""))
            .await
            .err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(
        b.update("nope", None, Some("x"), None).await.err(),
        Some(BErr::NotFound)
    );
    // A folder rename moves its subtree (new pids).
    let f = b.update("Other", None, Some("Others"), None).await.unwrap();
    assert!(f.is_dir);
    assert!(b.stat("Others/a/b.txt").await.unwrap().is_some());
    assert!(b.stat("Other/a/b.txt").await.unwrap().is_none());

    // Copy.
    let c = b
        .copy("series/vol1.cbz", "New Series", "copy.cbz")
        .await
        .unwrap();
    assert_eq!(c.pid, "New Series/copy.cbz");
    assert_eq!(read_all(&b, &c.pid).await, b"volume one bytes");
    assert_eq!(
        b.copy("series/vol1.cbz", "New Series", "copy.cbz")
            .await
            .err(),
        Some(BErr::NameConflict)
    );

    // Delete, conditionally and not.
    assert_eq!(
        b.trash(&c.pid, Some("\"stale\"")).await.err(),
        Some(BErr::PreconditionFailed)
    );
    b.trash(&c.pid, Some(&c.cver)).await.unwrap();
    assert!(b.stat(&c.pid).await.unwrap().is_none());
    b.delete_permanent("New Series/v1.mokuro").await.unwrap();
    assert!(!s.lib.join("New Series/v1.mokuro").exists());
    assert_eq!(b.trash("nope", None).await.err(), Some(BErr::NotFound));
    assert_eq!(b.delete_permanent("nope").await.err(), Some(BErr::NotFound));
    b.trash("Others", None).await.unwrap();
    assert!(!s.lib.join("Others").exists());
}

fn page(p: ChangePage) -> (Vec<ChangeItem>, Cursor) {
    match p {
        ChangePage::Page { items, next, more } => {
            assert!(!more);
            (items, next)
        }
        ChangePage::CursorLost => panic!("cursor lost"),
    }
}

fn split(items: &[ChangeItem]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut up = BTreeSet::new();
    let mut gone = BTreeSet::new();
    for i in items {
        match i {
            ChangeItem::Upsert(n) => {
                up.insert(n.pid.clone());
            }
            ChangeItem::Removed { pid } => {
                gone.insert(pid.clone());
            }
        }
    }
    (up, gone)
}

async fn check_changes(s: &Server) {
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    assert!(snapshot_path(s.state.path()).is_file());
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    assert!(items.is_empty(), "{items:?}");

    s.out_of_band(|lib| {
        std::fs::write(lib.join("series/vol2.cbz"), b"volume two").unwrap();
        std::fs::write(lib.join("catalog.json"), b"{\"series\":[]}").unwrap();
        std::fs::remove_file(lib.join("Other/a/b.txt")).unwrap();
        std::fs::create_dir(lib.join("Fresh")).unwrap();
    });
    let (items, c3) = page(b.changes(&c2).await.unwrap());
    let (up, gone) = split(&items);
    for p in [
        "series/vol2.cbz",
        "catalog.json",
        "Fresh",
        "series",
        "Other/a",
    ] {
        assert!(up.contains(p), "{p} not upserted: {up:?}");
    }
    assert!(!up.contains("series/vol1.cbz"), "{up:?}");
    assert_eq!(gone, BTreeSet::from(["Other/a/b.txt".to_string()]));
    let vol2 = items
        .iter()
        .find_map(|i| match i {
            ChangeItem::Upsert(n) if n.pid == "series/vol2.cbz" => Some(n),
            _ => None,
        })
        .unwrap();
    assert_eq!(vol2.size, 10);

    // Delivery is at least once: the same cursor again gives the same diff.
    let (again, c3b) = page(b.changes(&c2).await.unwrap());
    assert_eq!(split(&again), (up.clone(), gone.clone()));
    assert_eq!(c3b, c3);
    let (items, c4) = page(b.changes(&c3).await.unwrap());
    assert!(items.is_empty(), "{items:?}");

    // A folder removed with its contents: children before the folder.
    s.out_of_band(|lib| std::fs::remove_dir_all(lib.join("Other")).unwrap());
    let (items, c5) = page(b.changes(&c4).await.unwrap());
    let removed: Vec<&str> = items
        .iter()
        .filter_map(|i| match i {
            ChangeItem::Removed { pid } => Some(pid.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(removed, ["Other/a", "Other"]);

    // Driver writes show up too (as the echoes the feed engine matches).
    let tmp = tempfile::tempdir().unwrap();
    let n = upload(
        &b,
        UploadTarget::New {
            parent: "Fresh",
            name: "v.mokuro",
        },
        tmp.path(),
        b"x",
    )
    .await
    .unwrap();
    let (items, _) = page(b.changes(&c5).await.unwrap());
    assert!(items.contains(&ChangeItem::Upsert(n)), "{items:?}");
}

#[tokio::test]
async fn changes_diff_out_of_band_writes_depth_infinity() {
    let s = Server::start().await;
    check_changes(&s).await;
}

#[tokio::test]
async fn changes_diff_out_of_band_writes_depth_1() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    check_changes(&s).await;
}

/// A server can take `Depth: infinity` and list no deeper than with Depth 1. It is asked
/// folder by folder.
#[tokio::test]
async fn a_server_that_lists_one_level_only_is_asked_by_folder() {
    let s = Server::start().await;
    s.flags.shallow.store(true, SeqCst);
    let p = s.connect().await.probe();
    assert!(!p.depth_infinity, "{p:?}");
    check_listing(&s).await;
    let s = Server::start().await;
    s.flags.shallow.store(true, SeqCst);
    check_changes(&s).await;
}

#[tokio::test]
async fn unknown_generations_lose_the_cursor() {
    let s = Server::start().await;
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    assert_eq!(
        b.changes(&Cursor("whatever".into())).await.unwrap(),
        ChangePage::CursorLost
    );
    let c1 = b.start_cursor().await.unwrap();
    let (_, c2) = page(b.changes(&c1).await.unwrap());
    let (_, c3) = page(b.changes(&c2).await.unwrap());
    // c1 is two generations back now.
    assert_eq!(b.changes(&c1).await.unwrap(), ChangePage::CursorLost);
    let (epoch, _) = c3.0.rsplit_once(':').unwrap();
    assert_eq!(
        b.changes(&Cursor(format!("{epoch}:99"))).await.unwrap(),
        ChangePage::CursorLost
    );
    // The snapshot survives a restart of the driver.
    let b2 = s.connect().await;
    assert!(matches!(
        b2.changes(&c3).await.unwrap(),
        ChangePage::Page { .. }
    ));
    // A new feed invalidates every older cursor.
    let c_new = b2.start_cursor().await.unwrap();
    assert_ne!(c_new, c3);
    assert_eq!(b2.changes(&c3).await.unwrap(), ChangePage::CursorLost);
    // So does losing the snapshot.
    std::fs::remove_file(snapshot_path(s.state.path())).unwrap();
    let b3 = s.connect().await;
    assert_eq!(b3.changes(&c_new).await.unwrap(), ChangePage::CursorLost);
}

#[tokio::test]
async fn error_mapping() {
    let s = Server::start().await;
    let b = s.connect().await;
    // 404
    assert_eq!(b.stat("nope").await.unwrap(), None);
    assert_eq!(b.read("nope", None, None).await.err(), Some(BErr::NotFound));
    // 409 (missing parent) on MKCOL
    assert_eq!(
        b.mkdir("a/b/c", "d", &OpCtx::default()).await.err(),
        Some(BErr::NotFound)
    );
    // 412
    let n = b.stat("catalog.json").await.unwrap().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(
        upload(
            &b,
            UploadTarget::Replace {
                pid: &n.pid,
                if_cver: Some("\"not-the-tag\""),
            },
            tmp.path(),
            b"x",
        )
        .await
        .err(),
        Some(BErr::PreconditionFailed)
    );
    assert_eq!(
        b.read(&n.pid, Some("\"not-the-tag\""), None).await.err(),
        Some(BErr::PreconditionFailed)
    );
    // No quota properties on this server.
    assert_eq!(b.quota().await.unwrap(), None);
    let acct = b.account().await.unwrap();
    assert!(acct.id.starts_with("admin@http://127.0.0.1:"), "{acct:?}");
    assert!(acct.id.ends_with("/mokuro-reader/"));
    assert_eq!(
        b.wait_change(&Cursor("x".into()), std::time::Duration::ZERO)
            .await
            .err(),
        Some(BErr::Unsupported)
    );
}

#[tokio::test]
async fn hrefs_outside_the_folder_are_ignored() {
    let s = Server::start().await;
    let b = s.connect().await;
    let xml = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:multistatus xmlns:D="DAV:">
<D:response><D:href>/mokuro-reader/series/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype><D:getetag>"d1"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/mokuro-reader/series/ok%20one.cbz</D:href><D:propstat><D:prop><D:resourcetype/><D:getcontentlength>3</D:getcontentlength><D:getetag>"f1"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/elsewhere/evil.cbz</D:href><D:propstat><D:prop><D:resourcetype/><D:getetag>"e"</D:getetag></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/mokuro-reader/../etc/passwd</D:href><D:propstat><D:prop><D:resourcetype/></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/mokuro-reader/series/deeper/x.cbz</D:href><D:propstat><D:prop><D:resourcetype/></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
<D:response><D:href>/mokuro-reader/series/gone.cbz</D:href><D:status>HTTP/1.1 404 Not Found</D:status></D:response>
</D:multistatus>"#;
    *s.flags.inject.lock() = Some(("/mokuro-reader/series/".into(), xml.into()));
    let mut got = Vec::new();
    b.list_dir("series", &mut |n| got.push(n)).await.unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].pid, "series/ok one.cbz");
    assert_eq!(got[0].version, "\"f1\"");
    assert_eq!(got[0].size, 3);
}

/// Before a folder is removed as empty the server is asked what it holds, and every entry it
/// answers with counts, the ones a listing leaves out too. An answer that does not say what
/// the folder itself is settles nothing.
#[tokio::test]
async fn a_folder_holds_what_a_listing_leaves_out() {
    let s = Server::start().await;
    let b = s.connect().await;
    let dated = |href: &str, age: Option<u64>| {
        let at = age.map_or(String::new(), |a| {
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(a);
            let at = httpdate::fmt_http_date(at);
            format!("<D:getlastmodified>{at}</D:getlastmodified>")
        });
        format!(
            "<D:response><D:href>/mokuro-reader/series/{href}</D:href><D:propstat><D:prop>\
             <D:resourcetype/>{at}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
             </D:response>"
        )
    };
    let file = |href: &str| dated(href, Some(100 * 3600));
    let folder = |href: &str| {
        file(href).replace(
            "<D:resourcetype/>",
            "<D:resourcetype><D:collection/></D:resourcetype>",
        )
    };
    let itself = folder("");
    let refused = "<D:response><D:href>/mokuro-reader/series/v3.cbz</D:href>\
                   <D:status>HTTP/1.1 403 Forbidden</D:status></D:response>";
    let nameless = refused.replace("/mokuro-reader/series/v3.cbz", "");
    let answer = |entries: &[&str]| {
        *s.flags.inject.lock() = Some((
            "/mokuro-reader/series/".into(),
            format!(
                "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">{}</D:multistatus>",
                entries.concat()
            ),
        ));
    };
    let ask = async || {
        let mut got = Vec::new();
        let left = b.contents("series", &mut |n| got.push(n.pid)).await?;
        Ok::<_, BErr>((got, left.young, left.other))
    };
    let staged = ".v1.cbz.bunko-17.tmp";
    let (nothing, young, other) = ((false, false), (true, false), (false, true));
    for (what, entry, is) in [
        ("a failed entry", refused.to_string(), other),
        // A `?` or `#` the server did not escape: read as an address, the entry would be
        // the folder itself, or a leftover.
        ("a raw # folder", folder("#extras/"), other),
        ("a raw ? folder", folder("?what/"), other),
        ("a raw # file", file("#1 extra.cbz"), other),
        ("a raw ? file", file("?.cbz"), other),
        (
            "a raw # after a staged name",
            file(".a.bunko-1.tmp#.cbz"),
            other,
        ),
        (
            "a failed raw # file",
            refused.replace("v3.cbz", "#1.cbz"),
            other,
        ),
        ("the folder twice", itself.clone(), other),
        (
            "the folder, failed too",
            refused.replace("v3.cbz", ""),
            other,
        ),
        ("an empty href", nameless.clone(), other),
        ("no href", nameless.replace("<D:href></D:href>", ""), other),
        ("an empty response", "<D:response/>".into(), other),
        ("an entry of another folder", file("deeper/x.cbz"), other),
        // Bunko's own names.
        ("a staged upload", file(staged), nothing),
        ("one of an hour ago", dated(staged, Some(3600)), young),
        ("one without a time", dated(staged, None), other),
        (
            "a folder called like one",
            folder(".v1.cbz.bunko-17.tmp/"),
            other,
        ),
        ("a case rename's stop", file(".bunko-case-1f.tmp"), other),
        ("a probe's folder", folder(".bunko-probe-1f/"), other),
    ] {
        for entries in [[&itself, &entry], [&entry, &itself]] {
            answer(&entries.map(String::as_str));
            assert_eq!(ask().await, Ok((vec![], is.0, is.1)), "{what}");
        }
    }
    // Escaped they are names like any other.
    answer(&[&itself, &file("%231%3F.cbz"), &file("%5C.cbz")]);
    let listed = vec!["series/#1?.cbz".to_string(), "series/\u{241b}＼.cbz".into()];
    assert_eq!(ask().await, Ok((listed, false, false)));
    answer(&[&itself]);
    assert_eq!(ask().await, Ok((vec![], false, false)));
    // Nothing else hears of a response without an href.
    *s.flags.inject.lock() = Some((
        "/mokuro-reader/series".into(),
        format!("<D:multistatus xmlns:D=\"DAV:\">{nameless}<D:response/>{itself}</D:multistatus>"),
    ));
    assert!(b.stat("series").await.unwrap().is_some_and(|n| n.is_dir));
    // The folder is missing from the answer, its own entry failed, or a file is there now.
    let failed = refused.replace("v3.cbz", "");
    for entries in [vec![], vec![failed.as_str()], vec![&file("")]] {
        answer(&entries);
        let a = ask().await;
        assert!(matches!(a, Err(BErr::Fatal(_))), "{entries:?}: {a:?}");
    }
    // Real answers.
    *s.flags.inject.lock() = None;
    s.out_of_band(|lib| std::fs::create_dir(lib.join("T")).unwrap());
    let left = b.contents("T", &mut |n| panic!("{n:?}")).await;
    assert_eq!(left, Ok(Unlisted::default()));
    let gone = b.contents("Gone", &mut |n| panic!("{n:?}")).await;
    assert_eq!(gone, Err(BErr::NotFound));
}

#[tokio::test]
async fn changes_diff_out_of_band_writes_propagating_etags() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    s.flags.propagate.store(true, Ordering::SeqCst);
    check_changes(&s).await;
}

/// Where folder ETags propagate, a poll lists only the folders on the changed path.
#[tokio::test]
async fn changes_skip_folders_whose_etag_held() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    s.flags.propagate.store(true, Ordering::SeqCst);
    let b = s.connect().await;
    let p = b.probe();
    assert!(p.nested_propagation && !p.depth_infinity, "{p:?}");
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    let (_, c2) = page(b.changes(&c1).await.unwrap());

    s.flags.log.lock().clear();
    s.out_of_band(|lib| std::fs::write(lib.join("series/vol2.cbz"), b"two").unwrap());
    let (items, c3) = page(b.changes(&c2).await.unwrap());
    let (up, gone) = split(&items);
    assert_eq!(
        up,
        BTreeSet::from(["series".to_string(), "series/vol2.cbz".to_string()])
    );
    assert!(gone.is_empty());
    let log = s.flags.log.lock().clone();
    assert!(
        log.contains(&"PROPFIND /mokuro-reader/series/ 1".to_string()),
        "{log:?}"
    );
    assert!(!log.iter().any(|l| l.contains("/Other")), "{log:?}");

    // Two levels down: both folders on the path change, and only they are listed.
    s.flags.log.lock().clear();
    s.out_of_band(|lib| {
        std::fs::write(lib.join("Other/a/new.txt"), b"n").unwrap();
        std::fs::remove_file(lib.join("Other/a/b.txt")).unwrap();
    });
    let (items, c4) = page(b.changes(&c3).await.unwrap());
    let (up, gone) = split(&items);
    assert_eq!(
        up,
        BTreeSet::from([
            "Other".to_string(),
            "Other/a".to_string(),
            "Other/a/new.txt".to_string()
        ])
    );
    assert_eq!(gone, BTreeSet::from(["Other/a/b.txt".to_string()]));
    assert!(!s.flags.log.lock().iter().any(|l| l.contains("/series")));
    // The copied subtrees are still in the snapshot: nothing comes back as removed.
    let (items, _) = page(b.changes(&c4).await.unwrap());
    assert!(items.is_empty(), "{items:?}");
}

/// A file on the served disk: where it is, its bytes, its modification time.
type FileOnDisk = (PathBuf, Vec<u8>, std::time::SystemTime);

fn as_it_is(lib: &Path, files: &[&str]) -> Vec<FileOnDisk> {
    let read = |f: &&str| {
        let p = lib.join(f);
        let at = std::fs::metadata(&p).unwrap().modified().unwrap();
        (p.clone(), std::fs::read(p).unwrap(), at)
    };
    files.iter().map(read).collect()
}

/// The file has the ETag it had again.
fn put_back((p, bytes, at): &FileOnDisk) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
    let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(*at).unwrap();
}

/// A folder Bunko deleted, put back before the next poll with every ETag as it was, those of
/// the folders above too where they come from what is below: the poll names it again.
#[tokio::test]
async fn a_deleted_folder_put_back_as_it_was_is_named_again() {
    for propagate in [false, true] {
        let s = Server::start().await;
        s.flags.refuse_infinity.store(propagate, Ordering::SeqCst);
        s.flags.propagate.store(propagate, Ordering::SeqCst);
        std::fs::create_dir(s.lib.join("Other/a 2")).unwrap();
        std::fs::write(s.lib.join("Other/a 2/c.txt"), b"near").unwrap();
        let b = s.connect().await;
        b.locate_roots("mokuro-reader").await.unwrap();
        let c1 = b.start_cursor().await.unwrap();
        let (_, c2) = page(b.changes(&c1).await.unwrap());
        let was = as_it_is(&s.lib, &["Other/a/b.txt"]);
        b.trash("Other/a", None).await.unwrap();
        b.removed("Other/a");
        s.out_of_band(|_| was.iter().for_each(put_back));
        let (items, c3) = page(b.changes(&c2).await.unwrap());
        let (up, gone) = split(&items);
        for p in ["Other/a", "Other/a/b.txt"] {
            assert!(up.contains(p), "{p}, propagate {propagate}: {up:?}");
        }
        assert!(!up.contains("Other/a 2/c.txt"), "{up:?}");
        assert!(gone.is_empty(), "{gone:?}");
        let (items, _) = page(b.changes(&c3).await.unwrap());
        assert!(items.is_empty(), "named once: {items:?}");
    }
}

/// The reader root of this server is virtual: no ETag, and a last-modified of *now*.
/// That must not look like a change on every poll.
#[tokio::test]
async fn a_folder_without_an_etag_is_not_a_change_every_second() {
    let s = Server::start().await;
    let b = s.connect().await;
    let root = b.locate_roots("mokuro-reader").await.unwrap().remove(0);
    let c1 = b.start_cursor().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (items, _) = page(b.changes(&c1).await.unwrap());
    assert!(items.is_empty(), "{items:?}");
    assert_eq!(
        b.locate_roots("mokuro-reader").await.unwrap()[0].version,
        root.version
    );
}

/// Every `PROPFIND <path> 0` in the request log, as paths under the folder.
fn stats(s: &Server) -> Vec<String> {
    s.flags
        .log
        .lock()
        .iter()
        .filter_map(|l| {
            l.strip_prefix("PROPFIND /mokuro-reader/")?
                .strip_suffix(" 0")
                .map(str::to_string)
        })
        .collect()
}

fn cut(s: &Server, at: &'static str, trailer: &'static str, times: usize) {
    *s.flags.cut.lock() = Some(Cut { at, trailer, times });
}

/// A listing the server cut short (it closed the multistatus early, as Go's
/// `x/net/webdav` does when an entry vanishes under its walk) is never read as a
/// folder that lost what the listing left out. `at` is where the listing is cut;
/// `trailer` what follows the closing tag.
async fn check_cut_listing_removes_nothing(s: &Server, at: &'static str, trailer: &'static str) {
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    // Something new in `series`, so that every way of listing has to list it.
    s.out_of_band(|lib| std::fs::write(lib.join("series/vol2.cbz"), b"two").unwrap());

    // Every listing is cut: no page, and so no removal.
    cut(s, at, trailer, usize::MAX);
    let err = b.changes(&c1).await.err();
    assert!(
        matches!(&err, Some(BErr::Transient(m)) if m.contains("cut a listing short")),
        "{err:?}"
    );

    // One listing is cut: the driver lists again, and the page is the truth.
    cut(s, at, trailer, 1);
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    let (up, gone) = split(&items);
    assert!(up.contains("series/vol2.cbz"), "{up:?}");
    assert_eq!(gone, BTreeSet::new());

    // A real removal next to a cut listing is still reported, alone.
    s.out_of_band(|lib| {
        std::fs::write(lib.join("series/vol3.cbz"), b"three").unwrap();
        std::fs::remove_file(lib.join("Other/a/b.txt")).unwrap();
    });
    cut(s, at, trailer, 1);
    let (items, c3) = page(b.changes(&c2).await.unwrap());
    let (up, gone) = split(&items);
    assert!(up.contains("series/vol3.cbz"), "{up:?}");
    assert_eq!(gone, BTreeSet::from(["Other/a/b.txt".to_string()]));
    assert_eq!(s.flags.cut.lock().as_ref().map(|c| c.times), Some(0));
    let (items, _) = page(b.changes(&c3).await.unwrap());
    assert!(items.is_empty(), "{items:?}");
}

#[tokio::test]
async fn a_listing_cut_short_removes_nothing_depth_infinity() {
    let s = Server::start().await;
    check_cut_listing_removes_nothing(&s, "/mokuro-reader/series/", "").await;
    let s = Server::start().await;
    check_cut_listing_removes_nothing(&s, "/mokuro-reader/series/", GO_TRAILER).await;
    // Cut inside a folder: its later children are missing, the folder is not.
    let s = Server::start().await;
    check_cut_listing_removes_nothing(&s, "/series/vol1.mokuro", "").await;
}

#[tokio::test]
async fn a_listing_cut_short_removes_nothing_depth_1() {
    for trailer in ["", GO_TRAILER] {
        let s = Server::start().await;
        s.flags.refuse_infinity.store(true, Ordering::SeqCst);
        check_cut_listing_removes_nothing(&s, "/series/vol1.mokuro", trailer).await;
    }
}

#[tokio::test]
async fn a_listing_cut_short_removes_nothing_propagating_etags() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    s.flags.propagate.store(true, Ordering::SeqCst);
    check_cut_listing_removes_nothing(&s, "/series/vol1.mokuro", "").await;
}

/// What follows the closing tag of a multistatus says the server gave up: no listing
/// call takes such an answer for the folder's contents.
#[tokio::test]
async fn text_after_the_multistatus_fails_every_listing() {
    let s = Server::start().await;
    let b = s.connect().await;
    let whole = listed(&b).await.len();
    cut(&s, "/series/vol1.mokuro", GO_TRAILER, usize::MAX);
    let mut seen = 0;
    let err = b.list_all(&[String::new()], &mut |_| seen += 1).await.err();
    assert!(
        matches!(&err, Some(BErr::Transient(m)) if m.contains("cut a listing short")),
        "{err:?}"
    );
    assert!(seen < whole);
    let err = b.list_dir("series", &mut |_| {}).await.err();
    assert!(
        matches!(&err, Some(BErr::Transient(m)) if m.contains("cut a listing short")),
        "{err:?}"
    );
    assert!(b.start_cursor().await.is_err());
}

/// A removal is reported once the server confirms it: one PROPFIND Depth 0 for the top
/// of each removed subtree, none for what went with a removed folder.
#[tokio::test]
async fn removals_are_confirmed_at_the_top_of_each_removed_subtree() {
    let s = Server::start().await;
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    s.out_of_band(|lib| {
        std::fs::remove_dir_all(lib.join("Other")).unwrap();
        std::fs::remove_file(lib.join("series/vol1.mokuro")).unwrap();
    });
    s.flags.log.lock().clear();
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    let (_, gone) = split(&items);
    assert_eq!(
        gone,
        ["Other", "Other/a", "Other/a/b.txt", "series/vol1.mokuro"]
            .map(String::from)
            .into()
    );
    let mut asked = stats(&s);
    asked.sort();
    assert_eq!(asked, ["Other/", "series/vol1.mokuro"]);

    // Nothing removed, nothing asked.
    s.flags.log.lock().clear();
    s.out_of_band(|lib| std::fs::write(lib.join("series/vol3.cbz"), b"three").unwrap());
    let (items, _) = page(b.changes(&c2).await.unwrap());
    assert_eq!(split(&items).1, BTreeSet::new());
    assert_eq!(stats(&s), Vec::<String>::new());
}

/// On a server that folds case, the old spelling of a renamed file still answers a
/// PROPFIND: the listing showing the new spelling is what says the old one is gone.
#[tokio::test]
async fn a_case_only_rename_is_a_removal_the_listing_explains() {
    let s = Server::start().await;
    let b = s.connect().await;
    assert_eq!(b.probe().case_sensitive, Some(false));
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    // The old spelling answers.
    assert!(b.stat("series/vol1.cbz").await.unwrap().is_some());
    s.out_of_band(|lib| {
        std::fs::rename(lib.join("series/vol1.cbz"), lib.join("series/VOL1.cbz")).unwrap();
        std::fs::rename(lib.join("Other"), lib.join("OTHER")).unwrap();
        std::fs::remove_file(lib.join("OTHER/a/b.txt")).unwrap();
    });
    assert!(b.stat("series/vol1.cbz").await.unwrap().is_some());
    s.flags.log.lock().clear();
    let (items, _) = page(b.changes(&c1).await.unwrap());
    let (up, gone) = split(&items);
    assert_eq!(
        gone,
        ["Other", "Other/a", "Other/a/b.txt", "series/vol1.cbz"]
            .map(String::from)
            .into()
    );
    for p in ["series/VOL1.cbz", "OTHER", "OTHER/a"] {
        assert!(up.contains(p), "{p} not upserted: {up:?}");
    }
    // Only what no spelling of the listing shows is asked about.
    assert_eq!(stats(&s), ["Other/a/b.txt"]);
}

/// From now on a PROPFIND of `asked` is answered with the entry of `with`.
fn answer_with(s: &Server, asked: &str, with: &str) {
    let xml = format!(
        "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\"><D:response>\
         <D:href>/mokuro-reader/{with}</D:href><D:propstat><D:prop><D:resourcetype />\
         <D:getcontentlength>16</D:getcontentlength><D:getetag>\"x-16\"</D:getetag></D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"
    );
    *s.flags.inject.lock() = Some((format!("/mokuro-reader/{asked}"), xml));
}

/// Nextcloud takes a name whose bytes are not UTF-8 for the proper one and answers with
/// that entry. It is not the one asked for, which is gone; one in another spelling is.
#[tokio::test]
async fn an_answer_about_another_entry_does_not_keep_a_removed_one() {
    let s = Server::start().await;
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    s.out_of_band(|lib| std::fs::remove_file(lib.join("series/vol1.mokuro")).unwrap());
    answer_with(&s, "series/vol1.mokuro", "series/VOL1.mokuro");
    let err = b.changes(&c1).await.err();
    assert!(
        matches!(&err, Some(BErr::Transient(m)) if m.contains("cut a listing short")),
        "{err:?}"
    );
    answer_with(&s, "series/vol1.mokuro", "series/vol1.cbz");
    let (items, _) = page(b.changes(&c1).await.unwrap());
    let gone = BTreeSet::from(["series/vol1.mokuro".to_string()]);
    assert_eq!(split(&items).1, gone);
}

fn held(pid: &str, version: &str, is_dir: bool) -> Held {
    Held {
        pid: pid.into(),
        version: version.into(),
        is_dir,
    }
}

/// What the index holds is missed although no listing has shown it: it is asked for at the
/// top of each missing subtree, reported until the caller moves on, and then forgotten.
/// Also where the folders above it look unchanged by their ETags.
async fn check_what_the_index_holds_is_missed(s: &Server) {
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    let there = b.stat("series/vol1.cbz").await.unwrap().unwrap();
    b.held(vec![
        held("series", "an older one", true),
        held("series/vol1.cbz", &there.version, false),
        held("Other/a/new.mokuro", "v1", false),
        held("Made", "v1", true),
        held("Made/Sub", "v1", true),
        held("Made/Sub/1.cbz", "v1", false),
        held("Made/.1.cbz.bunko-op1.tmp", "v1", false),
    ]);
    let want = |items: &[ChangeItem]| {
        let (up, gone) = split(items);
        assert!(!up.iter().any(|p| p.contains('.')), "{up:?}");
        let gone: Vec<&str> = gone.iter().map(String::as_str).collect();
        assert_eq!(
            gone,
            ["Made", "Made/Sub", "Made/Sub/1.cbz", "Other/a/new.mokuro"]
        );
        let at = |p: &str| {
            items
                .iter()
                .position(|i| matches!(i, ChangeItem::Removed { pid } if pid == p))
        };
        assert!(at("Made/Sub/1.cbz") < at("Made/Sub") && at("Made/Sub") < at("Made"));
    };
    take_log(s);
    let (items, _) = page(b.changes(&c1).await.unwrap());
    want(&items);
    let mut asked = stats(s);
    asked.retain(|p| p.contains("Made") || p.contains('.'));
    assert_eq!(asked, ["Made/", "Other/a/new.mokuro"]);
    // The page was lost on its way.
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    want(&items);
    let (items, _) = page(b.changes(&c2).await.unwrap());
    assert!(items.is_empty(), "{items:?}");
}

#[tokio::test]
async fn what_the_index_holds_is_missed_depth_infinity() {
    check_what_the_index_holds_is_missed(&Server::start().await).await;
}

#[tokio::test]
async fn what_the_index_holds_is_missed_depth_one() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    check_what_the_index_holds_is_missed(&s).await;
}

#[tokio::test]
async fn what_the_index_holds_is_missed_propagating_etags() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    s.flags.propagate.store(true, Ordering::SeqCst);
    check_what_the_index_holds_is_missed(&s).await;
}

/// A name the server answers for but never lists says nothing about the listing: other
/// changes come through, and it stays until it is gone. (bunko-dav hides a series' queue
/// file.)
#[tokio::test]
async fn a_name_the_server_hides_is_not_missed_until_it_is_gone() {
    const HIDDEN: &str = "series/.mokuro-series-queue.json";
    let s = Server::start().await;
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    s.out_of_band(|lib| {
        std::fs::write(lib.join(HIDDEN), b"{}").unwrap();
        std::fs::write(lib.join("series/vol2.cbz"), b"two").unwrap();
    });
    b.held(vec![held(HIDDEN, "v1", false)]);
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    let (up, gone) = split(&items);
    assert!(
        up.contains("series/vol2.cbz") && !up.contains(HIDDEN),
        "{up:?}"
    );
    assert!(gone.is_empty(), "{gone:?}");
    s.out_of_band(|lib| std::fs::remove_file(lib.join(HIDDEN)).unwrap());
    b.held(vec![held(HIDDEN, "v1", false)]);
    let (items, _) = page(b.changes(&c2).await.unwrap());
    assert_eq!(split(&items).1, BTreeSet::from([HIDDEN.to_string()]));
}

/// A folder Bunko deleted, put back with a name the server never lists: that name says
/// nothing about the listing here either, and the rest is named again.
#[tokio::test]
async fn a_folder_put_back_with_a_hidden_name_is_named_again() {
    const HIDDEN: &str = "series/.mokuro-series-queue.json";
    let s = Server::start().await;
    s.out_of_band(|lib| std::fs::write(lib.join(HIDDEN), b"{}").unwrap());
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    let files = ["series/vol1.cbz", "series/vol1.mokuro", HIDDEN];
    let was = as_it_is(&s.lib, &files);
    b.held(vec![held(HIDDEN, "v1", false)]);
    b.trash_folder("series", &[]).await.unwrap();
    b.removed("series");
    s.out_of_band(|_| was.iter().for_each(put_back));
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    let (up, gone) = split(&items);
    assert!(files[..2].iter().all(|f| up.contains(*f)), "{up:?}");
    assert!(gone.is_empty(), "{gone:?}");
    let (items, _) = page(b.changes(&c2).await.unwrap());
    assert!(items.is_empty(), "named once: {items:?}");
}

/// The index has a file in another version than the last listing: the listing's is brought,
/// also when it is the old one again. A listing that leaves the file out is still one cut
/// short.
#[tokio::test]
async fn a_file_the_index_has_in_another_version_is_brought_again() {
    let s = Server::start().await;
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    b.held(vec![held("series/vol1.cbz", "another", false)]);
    cut(&s, "series/vol1.cbz", "", usize::MAX);
    let err = b.changes(&c1).await.err();
    assert!(
        matches!(&err, Some(BErr::Transient(m)) if m.contains("cut a listing short")),
        "{err:?}"
    );
    *s.flags.cut.lock() = None;
    let (items, c2) = page(b.changes(&c1).await.unwrap());
    let one = BTreeSet::from(["series/vol1.cbz".to_string()]);
    assert_eq!(split(&items), (one, BTreeSet::new()));
    let (items, _) = page(b.changes(&c2).await.unwrap());
    assert!(items.is_empty(), "{items:?}");
}

/// rclone's `serve webdav` (Go's `x/net/webdav`) cuts a listing short when an entry
/// vanishes between its readdir and its stat, and the driver's own staged uploads
/// (PUT to a temporary name, MOVE into place) make exactly that happen. While one
/// driver uploads in a loop, another polls: no poll may report a file that was never
/// touched as removed, and no full listing may come back short.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs BUNKO_LIVE_RCLONE (the rclone binary)"]
async fn live_rclone_cut_listings_remove_nothing() {
    let Ok(rclone) = std::env::var("BUNKO_LIVE_RCLONE") else {
        eprintln!("BUNKO_LIVE_RCLONE not set; skipping");
        return;
    };
    let secs: u64 = std::env::var("BUNKO_LIVE_RCLONE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("served/mokuro-reader");
    let mut stable = BTreeSet::new();
    for series in ["Rig Series", "zz Series"] {
        std::fs::create_dir_all(lib.join(series)).unwrap();
        stable.insert(series.to_string());
        for i in 1..=8 {
            std::fs::write(lib.join(format!("{series}/Vol {i}.cbz")), b"volume").unwrap();
            stable.insert(format!("{series}/Vol {i}.cbz"));
        }
    }
    std::fs::create_dir_all(lib.join(".bunko")).unwrap();
    stable.insert(".bunko".to_string());
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut server = std::process::Command::new(&rclone)
        .args(["serve", "webdav"])
        .arg(dir.path().join("served"))
        .args(["--addr", &format!("127.0.0.1:{port}")])
        .args(["--config", "/dev/null"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("rclone starts");
    struct Kill<'a>(&'a mut std::process::Child);
    impl Drop for Kill<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _kill = Kill(&mut server);
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let state = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let cfg = |i: usize| WebDavConfig {
        url: format!("http://127.0.0.1:{port}/"),
        username: "u".into(),
        password: "p".into(),
        folder: "mokuro-reader".into(),
        allow_http: true,
        allow_bunko_backend_for_tests: false,
        state_dir: state[i].path().to_path_buf(),
        disable_cas: false,
        probe_timeout: None,
    };
    let b = WebDavBackend::connect(cfg(0)).await.unwrap();
    eprintln!("probe: {:?}", b.probe());
    // No conditional requests on this server: uploads are staged.
    assert!(!b.caps().cas_overwrite && !b.caps().cas_create);
    b.locate_roots("mokuro-reader").await.unwrap();
    let mut cursor = b.start_cursor().await.unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (w, stop) = (WebDavBackend::connect(cfg(1)).await.unwrap(), stop.clone());
        let tmp = tempfile::tempdir().unwrap();
        tokio::spawn(async move {
            let mut n = 0u64;
            while !stop.load(Ordering::SeqCst) {
                // A cover in a series, and a status file in the folder listed first.
                for (parent, name) in [("Rig Series", "Vol 1.webp"), (".bunko", "status.json")] {
                    let pid = format!("{parent}/{name}");
                    let to = if n == 0 {
                        UploadTarget::New { parent, name }
                    } else {
                        UploadTarget::Replace {
                            pid: &pid,
                            if_cver: None,
                        }
                    };
                    let (path, size, sha256) = source(tmp.path(), "src.bin", &n.to_le_bytes());
                    let mut op = OpCtx {
                        op_id: format!("op{n}"),
                        resume: None,
                    };
                    let src = UploadSource::File {
                        path: &path,
                        size,
                        sha256,
                    };
                    // rclone replaces by delete-then-rename: a stat right after may miss it.
                    let _ = w.upload(to, src, &mut op).await;
                }
                n += 1;
            }
            n
        })
    };

    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let (mut polls, mut refused_polls, mut lists, mut refused_lists) = (0u32, 0u32, 0u32, 0u32);
    while std::time::Instant::now() < until {
        match b.changes(&cursor).await {
            Ok(p) => {
                let (items, next) = page(p);
                let (_, gone) = split(&items);
                let lost: Vec<&String> = gone.intersection(&stable).collect();
                assert!(lost.is_empty(), "reported as removed: {lost:?}");
                cursor = next;
                polls += 1;
            }
            Err(e) => {
                assert!(
                    matches!(&e, BErr::Transient(m) if m.contains("cut a listing short")),
                    "{e:?}"
                );
                refused_polls += 1;
            }
        }
        let mut seen = BTreeSet::new();
        match b
            .list_all(&[String::new()], &mut |n| {
                seen.insert(n.pid);
            })
            .await
        {
            Ok(()) => {
                let lost: Vec<&String> = stable.difference(&seen).collect();
                assert!(lost.is_empty(), "left out of a full listing: {lost:?}");
                lists += 1;
            }
            Err(e) => {
                assert!(
                    matches!(&e, BErr::Transient(m) if m.contains("cut a listing short")),
                    "{e:?}"
                );
                refused_lists += 1;
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    let uploads = writer.await.unwrap();
    eprintln!(
        "{uploads} upload rounds; changes: {polls} pages, {refused_polls} refused; \
         list_all: {lists} whole, {refused_lists} refused as cut short"
    );
}

// ---- a refusal of one item (403), and of a PUT (405) ----

const ROOT: &str = "/mokuro-reader/";

/// From now on: `f`'s status for a method and path, the real answer where it has none.
fn answer(s: &Server, f: impl Fn(&str, &str) -> Option<u16> + Send + Sync + 'static) {
    *s.flags.answer.lock() = Some(Box::new(f));
}

/// The account may read `series/` and nothing more.
fn read_only_series(method: &str, path: &str) -> Option<u16> {
    let write = !matches!(method, "GET" | "HEAD" | "OPTIONS" | "PROPFIND");
    (write && path.starts_with("/mokuro-reader/series")).then_some(403)
}

fn new_in<'a>(parent: &'a str, name: &'a str) -> UploadTarget<'a> {
    UploadTarget::New { parent, name }
}

/// Refused, and the message says where.
fn refused_here<T: std::fmt::Debug>(r: Result<T, BErr>, what: &str) {
    match r {
        Err(BErr::Transient(m)) if m.contains("403") && m.contains("\"series/") => {}
        r => panic!("{what}: {r:?}"),
    }
}

#[tokio::test]
async fn a_403_on_one_item_is_not_a_lost_sign_in() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    for disable_cas in [false, true] {
        let b = WebDavBackend::connect(WebDavConfig {
            disable_cas,
            ..s.cfg()
        })
        .await
        .unwrap();
        answer(&s, read_only_series);
        let op = OpCtx::default();
        take_log(&s);
        refused_here(b.mkdir("series", "d", &op).await, "mkdir");
        assert_eq!(
            take_log(&s),
            [
                "MKCOL /mokuro-reader/series/d/ 403",
                "PROPFIND /mokuro-reader/ 0"
            ],
            "one look at the root"
        );
        refused_here(
            upload(&b, new_in("series", "v.webp"), tmp.path(), b"x").await,
            "a new file",
        );
        let old = b.stat("series/vol1.mokuro").await.unwrap().unwrap();
        let replace = UploadTarget::Replace {
            pid: &old.pid,
            if_cver: Some(&old.cver),
        };
        refused_here(upload(&b, replace, tmp.path(), b"x").await, "a replace");
        refused_here(
            overwrite(&b, &old.pid, Some(&old.cver), tmp.path(), b"x").await,
            "an overwrite",
        );
        refused_here(b.trash(&old.pid, None).await, "a delete");
        refused_here(b.delete_permanent(&old.pid).await, "a permanent delete");
        refused_here(
            b.update(&old.pid, None, Some("other.mokuro"), None).await,
            "a rename",
        );
        refused_here(b.copy(&old.pid, "series", "c.mokuro").await, "a copy");
        // Elsewhere everything goes on.
        let name = format!("free-{disable_cas}.txt");
        upload(&b, new_in("Other", &name), tmp.path(), b"x")
            .await
            .unwrap();
        assert_eq!(read_all(&b, &old.pid).await, b"{\"pages\":[]}");
        *s.flags.answer.lock() = None;
    }
}

/// A folder the account may not even list: its download fails alone, and the feed fails
/// as a whole for now (the library reads as unreachable until the folder can be listed).
/// Nothing in it is reported as removed, and the cursor stays.
#[tokio::test]
async fn a_403_on_listing_one_folder_removes_nothing_and_is_no_lost_sign_in() {
    let s = Server::start().await;
    s.flags.refuse_infinity.store(true, Ordering::SeqCst);
    let b = s.connect().await;
    b.locate_roots("mokuro-reader").await.unwrap();
    let c = b.start_cursor().await.unwrap();
    answer(&s, |_, p| {
        p.starts_with("/mokuro-reader/series").then_some(403)
    });
    let e = b.changes(&c).await.map(drop).unwrap_err();
    assert!(
        matches!(&e, BErr::Transient(m) if m.contains("403") && m.contains("\"series\"")),
        "the log says which folder: {e:?}"
    );
    refused_here(
        b.read("series/vol1.cbz", None, None).await.map(drop),
        "a read",
    );
    assert_eq!(read_all(&b, "Other/a/b.txt").await, b"deep");
    *s.flags.answer.lock() = None;
    let (items, _) = page(b.changes(&c).await.unwrap());
    assert_eq!(items, []);
}

#[tokio::test]
async fn a_403_the_root_confirms_is_a_lost_sign_in() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    for at_root in [401, 403] {
        answer(&s, move |_, p| Some(if p == ROOT { at_root } else { 403 }));
        assert_eq!(
            upload(&b, new_in("series", "v.webp"), tmp.path(), b"x")
                .await
                .err(),
            Some(BErr::AuthRevoked)
        );
        assert_eq!(b.stat("series/vol1.cbz").await, Err(BErr::AuthRevoked));
        assert!(b.account().await.is_err());
    }
    // A plain 401 needs no look.
    answer(&s, |_, _| Some(401));
    take_log(&s);
    assert_eq!(b.stat("series/vol1.cbz").await, Err(BErr::AuthExpired));
    assert_eq!(take_log(&s).len(), 1);
}

/// The look at the root says nothing when it fails for another reason: neither a lost
/// sign-in, nor anything final about the item.
#[tokio::test]
async fn a_fault_while_looking_at_the_root_is_no_lost_sign_in() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    for at_root in [DROPPED, 404, 500, 502, 503] {
        answer(&s, move |_, p| Some(if p == ROOT { at_root } else { 403 }));
        refused_here(
            upload(&b, new_in("series", "v.webp"), tmp.path(), b"x").await,
            &format!("the root answers {at_root}"),
        );
    }
    // A server that asks for a pause gets it.
    answer(&s, |_, p| Some(if p == ROOT { 429 } else { 403 }));
    assert_eq!(
        b.trash("series/vol1.cbz", None).await,
        Err(BErr::Throttled(Some(std::time::Duration::from_secs(7))))
    );
}

/// Go's WebDAV library (rclone, SFTPGo) answers 405 to any PUT it could not store: a full
/// disk, a folder without write permission.
#[tokio::test]
async fn a_405_on_a_put_is_a_name_conflict_only_where_a_folder_is() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    for disable_cas in [false, true] {
        let b = WebDavBackend::connect(WebDavConfig {
            disable_cas,
            ..s.cfg()
        })
        .await
        .unwrap();
        let old = b.stat("series/vol1.mokuro").await.unwrap().unwrap();
        let replace = UploadTarget::Replace {
            pid: &old.pid,
            if_cver: Some(&old.cver),
        };
        answer(&s, |m, _| (m == "PUT").then_some(405));
        for to in [new_in("series", "v.webp"), replace] {
            match upload(&b, to, tmp.path(), b"x").await {
                Err(BErr::Transient(m)) if m.contains("405") => {}
                r => panic!("{to:?}, disable_cas {disable_cas}: {r:?}"),
            }
        }
        // The look fails: still no conflict.
        answer(&s, |m, _| match m {
            "PUT" => Some(405),
            "PROPFIND" => Some(500),
            _ => None,
        });
        assert!(matches!(
            upload(&b, new_in("series", "v.webp"), tmp.path(), b"x").await,
            Err(BErr::Transient(_))
        ));
        *s.flags.answer.lock() = None;
    }
    // A folder holds the name, also on a server that wants its final slash (Apache), and
    // whichever way the server refuses the file.
    let b = s.connect().await;
    for slash in [false, true] {
        s.flags.redirect_folders.store(slash, Ordering::SeqCst);
        for refusal in [405, 412] {
            answer(&s, move |m, _| (m == "MOVE").then_some(refusal));
            assert_eq!(
                upload(&b, new_in("Other", "a"), tmp.path(), b"x")
                    .await
                    .err(),
                Some(BErr::NameConflict),
                "{refusal}, final slash wanted: {slash}"
            );
        }
    }
}

/// A store on the test server, opened again on the same folder by [`StoreRig::restart`].
struct StoreRig {
    rt: tokio::runtime::Runtime,
    s: Server,
    tmp: tempfile::TempDir,
    root: PathBuf,
    open: Option<(
        Arc<bunko_remote::RemoteStore<WebDavBackend>>,
        bunko_store::MountGuard,
    )>,
}

impl StoreRig {
    fn start(mount_id: u64) -> StoreRig {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let s = rt.block_on(Server::start());
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cloud/s/library");
        let mut r = StoreRig {
            rt,
            s,
            tmp,
            root,
            open: None,
        };
        r.restart(mount_id);
        r
    }

    fn restart(&mut self, mount_id: u64) {
        self.open = None;
        let be = WebDavBackend::connect(self.s.hasty());
        let be = self.rt.block_on(be).unwrap();
        self.open_on(mount_id, be);
        assert!(self.store().wait_steady(std::time::Duration::from_secs(30)));
    }

    fn open_on(&mut self, mount_id: u64, be: WebDavBackend) {
        use bunko_remote::{RemoteStore, RemoteStoreConfig};
        use std::time::Duration;
        let mut cfg =
            RemoteStoreConfig::new(&self.root, self.tmp.path().join("cloud/s"), "mokuro-reader");
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        cfg.retry_base = Duration::from_millis(5);
        cfg.mount_id = mount_id;
        let store = RemoteStore::open(cfg, be).unwrap();
        store.set_lease_gate(Arc::new(|| true));
        let mount = bunko_store::mount(store.clone() as Arc<dyn bunko_store::LibraryStore>);
        self.open = Some((store, mount));
    }

    fn store(&self) -> &bunko_remote::RemoteStore<WebDavBackend> {
        &self.open.as_ref().unwrap().0
    }

    fn write(
        &self,
        rel: &str,
        origin: bunko_store::Origin,
        durability: bunko_store::Durability,
    ) -> std::io::Result<()> {
        self.write_bytes(
            rel,
            rel.as_bytes(),
            bunko_store::Mode::CreateNew,
            origin,
            durability,
        )
    }

    fn write_bytes(
        &self,
        rel: &str,
        bytes: &[u8],
        mode: bunko_store::Mode,
        origin: bunko_store::Origin,
        durability: bunko_store::Durability,
    ) -> std::io::Result<()> {
        let src = self.tmp.path().join("src");
        std::fs::write(&src, bytes).unwrap();
        let intent = bunko_store::WriteIntent::new(mode, origin, durability);
        bunko_store::fs::publish(&src, self.root.join(rel), &intent).map(drop)
    }

    /// Two results of Bunko's own for `series/`, written behind the caller's back.
    fn write_results(&self) {
        use bunko_store::{Durability, Origin};
        let ocr = Origin::Ocr {
            claim: "v1".to_string(),
        };
        self.write("series/new.mokuro", ocr, Durability::Deferred)
            .unwrap();
        self.write("series/new.webp", Origin::Thumbs, Durability::Deferred)
            .unwrap();
    }

    /// Both results wait, were tried `times` times or more, and say why.
    fn wait_tried(&self, times: u32, why: &str) {
        let t0 = std::time::Instant::now();
        loop {
            let ops = self.store().outbox();
            let conflicts = self.store().conflicts();
            assert!(conflicts.is_empty(), "{conflicts:?}");
            let waiting = ops
                .iter()
                .filter(|o| {
                    o.dest.starts_with("series/new.")
                        && o.attempts >= times
                        && o.last_error.as_deref().is_some_and(|e| e.contains(why))
                })
                .count();
            if waiting == 2 {
                return;
            }
            assert!(t0.elapsed().as_secs() < 30, "{ops:?}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn wait(&self, what: &str, done: impl Fn() -> bool) {
        let t0 = std::time::Instant::now();
        while !done() {
            assert!(
                t0.elapsed().as_secs() < 30,
                "not in time: {what}; {:?}",
                self.store().outbox()
            );
            // The worker confirms what the feed brought.
            self.store().wait_outbox_idle(Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The change feed brings that `rel` is gone.
    fn wait_gone(&self, rel: &str) {
        self.wait(&format!("{rel} is gone"), || {
            bunko_store::fs::metadata(self.root.join(rel)).is_err()
        });
    }

    fn landed(&self) {
        assert!(
            self.store()
                .wait_outbox_idle(std::time::Duration::from_secs(30)),
            "{:?}",
            self.store().outbox()
        );
        for f in ["series/new.mokuro", "series/new.webp"] {
            assert_eq!(
                std::fs::read_to_string(self.s.lib.join(f)).unwrap(),
                f,
                "{f}"
            );
        }
        assert!(self.store().conflicts().is_empty());
    }
}

impl Drop for StoreRig {
    fn drop(&mut self) {
        self.open = None;
    }
}

/// A reader deletes a volume whose new files the server refuses for now: they are over with
/// it, and do not come once the server takes files again.
#[test]
fn a_refused_file_that_was_deleted_never_comes_later() {
    use bunko_store::fs;
    for (status, why, mount_id) in [(403, "403", 81), (405, "405", 82), (500, "500", 83)] {
        let r = StoreRig::start(mount_id);
        answer(&r.s, move |m, _| (m == "PUT").then_some(status));
        r.write_results();
        r.wait_tried(1, why);
        for f in ["series/new.mokuro", "series/new.webp"] {
            fs::remove_file(r.root.join(f)).unwrap();
            assert!(!fs::exists(r.root.join(f)), "{status}: {f}");
        }
        assert_eq!(r.store().outbox().len(), 0, "{status}");
        answer(&r.s, |_, _| None);
        assert!(r.store().wait_outbox_idle(Duration::from_secs(30)));
        for f in ["series/new.mokuro", "series/new.webp"] {
            assert!(!r.s.lib.join(f).exists(), "{status}: {f}");
        }
        assert!(r.store().conflicts().is_empty(), "{status}");
    }
}

/// One folder the account may not write to: what Bunko made for it waits, visibly and
/// across a restart, while other files are written and read and a reader's own write
/// there gets its answer. Once the folder may be written, the waiting files land.
#[test]
fn one_folder_that_refuses_writes_stops_nothing_else() {
    use bunko_store::{Durability, ErrorClass, Health, LibraryStore, Origin, fs};
    let mut r = StoreRig::start(31);
    answer(&r.s, read_only_series);
    r.write_results();
    r.wait_tried(3, "403");
    for mount_id in [31, 32] {
        let dav = || Origin::Dav { user: None };
        assert_eq!(r.store().health(), Health::Online);
        assert_eq!(fs::read(r.root.join("Other/a/b.txt")).unwrap(), b"deep");
        r.write(&format!("Other/{mount_id}.txt"), dav(), Durability::Sync)
            .unwrap();
        let e = r
            .write("series/by-reader.mokuro", dav(), Durability::Sync)
            .unwrap_err();
        assert!(
            matches!(bunko_store::classify(&e), ErrorClass::Unavailable { .. }),
            "{e:?}"
        );
        assert!(e.to_string().contains("403"), "{e}");
        let e = fs::remove_file(r.root.join("series/vol1.cbz")).unwrap_err();
        assert!(e.to_string().contains("403"), "{e}");
        assert!(r.s.lib.join("series/vol1.cbz").is_file());
        assert_eq!(r.store().health(), Health::Online);
        r.wait_tried(1, "403");
        if mount_id == 31 {
            r.restart(32);
            r.wait_tried(1, "403");
        }
    }
    *r.s.flags.answer.lock() = None;
    r.restart(33);
    r.landed();
}

/// A server that cannot store anything now (405 to every PUT: a full disk behind rclone
/// or SFTPGo): every file waits, and lands once there is room.
#[test]
fn a_full_server_that_answers_405_keeps_every_file_waiting() {
    let mut r = StoreRig::start(41);
    answer(&r.s, |m, _| (m == "PUT").then_some(405));
    r.write_results();
    r.wait_tried(3, "405");
    r.restart(42);
    r.wait_tried(1, "405");
    *r.s.flags.answer.lock() = None;
    r.restart(43);
    r.landed();
}

/// A sign-in that really is withdrawn is still found with the first refused call.
#[test]
fn a_withdrawn_sign_in_is_found_at_once() {
    use bunko_store::{Durability, Health, LibraryStore, Origin};
    let r = StoreRig::start(51);
    // Withdrawn as the write starts: the change feed may look at the library folder at any
    // moment, and would find it first.
    let withdrawn = AtomicBool::new(false);
    answer(&r.s, move |_, path| {
        let write = path.ends_with("/series/x.mokuro");
        (withdrawn.fetch_or(write, Ordering::SeqCst) || write).then_some(403)
    });
    take_log(&r.s);
    r.write(
        "series/x.mokuro",
        Origin::Dav { user: None },
        Durability::Sync,
    )
    .unwrap_err();
    assert_eq!(r.store().health(), Health::NeedsReauth);
    let log = take_log(&r.s);
    let sent = log.iter().filter(|l| l.contains("series/x.mokuro")).count();
    assert_eq!(sent, 1, "the call: {log:?}");
    assert!(
        log.iter().any(|l| l == "PROPFIND /mokuro-reader/ 403"),
        "the look at the library folder: {log:?}"
    );
}

/// The same answer does not keep an entry a full listing no longer shows.
#[test]
fn a_full_listing_goes_on_past_an_answer_about_another_entry() {
    let mut r = StoreRig::start(61);
    let gone = r.root.join("series/vol1.mokuro");
    assert!(bunko_store::fs::metadata(&gone).is_ok());
    r.open = None;
    r.s.out_of_band(|lib| std::fs::remove_file(lib.join("series/vol1.mokuro")).unwrap());
    answer_with(&r.s, "series/vol1.mokuro", "series/vol1.cbz");
    // Without its snapshot the change feed starts anew, with a full listing.
    std::fs::remove_file(snapshot_path(r.s.state.path())).unwrap();
    r.restart(62);
    r.wait_gone("series/vol1.mokuro");
    assert!(bunko_store::fs::metadata(r.root.join("series/vol1.cbz")).is_ok());
}

/// What Bunko wrote goes from the index when it goes from the server, also when that
/// happens before a listing has shown it.
#[test]
fn a_file_bunko_wrote_is_missed_before_any_listing_showed_it() {
    use bunko_store::{Durability, Origin, fs};
    let mut r = StoreRig::start(65);
    let ocr = || Origin::Ocr {
        claim: "v1".to_string(),
    };
    let there = |r: &StoreRig, rel: &str| fs::metadata(r.root.join(rel)).is_ok();
    for rel in ["series/new.mokuro", "series/kept.mokuro"] {
        r.write(rel, ocr(), Durability::Sync).unwrap();
    }
    fs::create_dir(r.root.join("Made")).unwrap();
    r.write("Made/1.mokuro", ocr(), Durability::Sync).unwrap();
    // Moved with what is in it.
    fs::rename(r.root.join("Other"), r.root.join("Moved")).unwrap();
    assert!(there(&r, "Moved/a/b.txt"));
    r.s.out_of_band(|lib| {
        std::fs::remove_file(lib.join("series/new.mokuro")).unwrap();
        std::fs::remove_dir_all(lib.join("Made")).unwrap();
        std::fs::remove_file(lib.join("Moved/a/b.txt")).unwrap();
    });
    r.store().feed().poll_now();
    r.wait_gone("series/new.mokuro");
    for rel in ["Made/1.mokuro", "Made", "Moved/a/b.txt", "Other"] {
        assert!(!there(&r, rel), "{rel}");
    }
    assert!(there(&r, "series/kept.mokuro") && there(&r, "Moved/a"));

    // Gone while Bunko was stopped.
    r.write("series/late.mokuro", ocr(), Durability::Sync)
        .unwrap();
    r.open = None;
    r.s.out_of_band(|lib| std::fs::remove_file(lib.join("series/late.mokuro")).unwrap());
    r.restart(66);
    r.wait_gone("series/late.mokuro");
    assert!(there(&r, "series/kept.mokuro"));
    assert!(r.store().conflicts().is_empty());
}

/// A server that lists a name in decomposed form (macOS) while it answered the write with
/// the composed one: one file, which goes when the server's goes.
#[test]
fn a_file_listed_in_another_form_than_written_goes_with_the_servers() {
    use bunko_store::{Durability, Origin, fs};
    let r = StoreRig::start(67);
    let (written, listed) = ("series/Caf\u{e9}.mokuro", "series/Cafe\u{301}.mokuro");
    r.write(written, Origin::Admin, Durability::Sync).unwrap();
    r.s.out_of_band(|lib| std::fs::rename(lib.join(written), lib.join(listed)).unwrap());
    r.s.out_of_band(|lib| std::fs::write(lib.join("series/mark"), b"1").unwrap());
    r.store().feed().poll_now();
    let there = |rel: &str| fs::metadata(r.root.join(rel)).is_ok();
    r.wait("the listing", || there("series/mark"));
    assert_eq!(fs::read(r.root.join(written)).unwrap(), written.as_bytes());
    r.s.out_of_band(|lib| std::fs::remove_file(lib.join(listed)).unwrap());
    r.store().feed().poll_now();
    r.wait_gone(written);
}

/// A weak tag is a version of its own: the driver gives it as listed, with no pin, sends no
/// condition, and the tag without the mark is a change. So what was read under the weak tag
/// is read again.
#[tokio::test]
async fn a_weak_tag_pins_nothing_and_is_another_version_than_the_strong_one() {
    let s = Server::start().await;
    let weakly = |weak: bool| *s.flags.weak.lock() = Some(weak);
    weakly(true);
    let b = s.connect().await;
    assert!(!b.caps().cas_overwrite && !b.caps().pinned_read);
    b.locate_roots("mokuro-reader").await.unwrap();
    let c1 = b.start_cursor().await.unwrap();
    let weak = b.stat("series/vol1.cbz").await.unwrap().unwrap();
    assert!(weak.cver.starts_with("W/\""), "{}", weak.cver);
    assert_eq!(weak.pin, None);
    weakly(false);
    let (items, _) = page(b.changes(&c1).await.unwrap());
    let listed = items.iter().find_map(|i| match i {
        ChangeItem::Upsert(n) if n.pid == weak.pid => Some(n.cver.as_str()),
        _ => None,
    });
    assert_eq!(listed, Some(&weak.cver[2..]));

    // The probe saw strong tags: a weak one still gets no pin.
    let b = s.connect().await;
    assert!(b.caps().cas_overwrite && b.caps().pinned_read);
    assert!(
        b.stat("series/vol1.cbz")
            .await
            .unwrap()
            .unwrap()
            .pin
            .is_some()
    );
    weakly(true);
    assert_eq!(b.stat("series/vol1.cbz").await.unwrap().unwrap().pin, None);
}

/// Apache marks a file's tag weak in its first second: a file Bunko wrote is recorded with
/// the mark and listed without it later. It is still the one Bunko wrote: its echo confirms
/// the write, and the next write goes over it. Another tag is somebody else's file.
#[test]
fn a_file_whose_tag_loses_its_weak_mark_stays_bunkos_own() {
    use bunko_store::{Durability, Mode, Origin, WriteIntent, fs};
    let mut r = StoreRig::start(63);
    *r.s.flags.weak.lock() = Some(true);
    r.restart(64);
    let rel = "series/new.mokuro";
    let ocr = || Origin::Ocr {
        claim: "v1".to_string(),
    };
    r.write(rel, ocr(), Durability::Deferred).unwrap();
    assert!(r.store().wait_outbox_idle(Duration::from_secs(30)));
    let meta = || fs::metadata(r.root.join(rel)).unwrap();
    let version = || meta().version().unwrap().as_str().to_string();
    let weak = version();
    assert!(weak.starts_with("W/\"") && meta().own(), "{weak}");

    *r.s.flags.weak.lock() = Some(false);
    r.store().feed().poll_now();
    r.wait("the write is confirmed", || r.store().outbox().is_empty());
    assert_eq!(version(), weak[2..]);
    assert!(meta().own());

    // Two writes with no look at the storage in between.
    for text in ["second", "third"] {
        let src = r.tmp.path().join("src");
        std::fs::write(&src, text).unwrap();
        let base = meta().version().cloned();
        let intent = WriteIntent::new(Mode::Replace { base }, ocr(), Durability::Deferred);
        *r.s.flags.weak.lock() = Some(text == "second");
        fs::publish(&src, r.root.join(rel), &intent).unwrap();
        assert!(r.store().wait_outbox_idle(Duration::from_secs(30)));
        assert_eq!(std::fs::read_to_string(r.s.lib.join(rel)).unwrap(), text);
        assert!(meta().own());
    }
    let conflicts = r.store().conflicts();
    assert!(conflicts.is_empty(), "{conflicts:?}");

    r.s.out_of_band(|lib| std::fs::write(lib.join(rel), "somebody else's").unwrap());
    r.store().feed().poll_now();
    r.wait("the other file is listed", || meta().len() == 15);
    assert!(!meta().own());
}

/// A series Bunko deleted, put back on the server before the next poll as it was: that poll
/// lists it again.
#[test]
fn a_deleted_folder_put_back_as_it_was_is_listed_again() {
    use bunko_store::fs;
    let r = StoreRig::start(68);
    let files = ["series/vol1.cbz", "series/vol1.mokuro"];
    let was = as_it_is(&r.s.lib, &files);
    fs::remove_dir_all(r.root.join("series")).unwrap();
    assert!(!r.s.lib.join("series").exists());
    r.s.out_of_band(|_| was.iter().for_each(put_back));
    r.store().feed().poll_now();
    r.wait("the series is listed again", || {
        files.iter().all(|f| fs::exists(r.root.join(f)))
    });
    assert_eq!(
        fs::read(r.root.join("series/vol1.cbz")).unwrap(),
        b"volume one bytes"
    );
}

/// A driver that has not reached its server yet: every call fails as the server does and
/// sends nothing but the probe, and the caps are the least there is. The first call after
/// the server is back finds out what it can do.
#[tokio::test]
async fn a_server_that_is_away_is_asked_what_it_can_do_when_it_is_back() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    answer(&s, |_, _| Some(503));
    let b = WebDavBackend::new(s.cfg()).unwrap();
    assert!(take_log(&s).is_empty(), "nothing is sent yet");
    assert!(matches!(b.ready().await, Err(BErr::Transient(_))));
    assert!(matches!(
        b.locate_roots("mokuro-reader").await,
        Err(BErr::Transient(_))
    ));
    let bytes = b"by nobody";
    assert!(matches!(
        upload(&b, new_in("series", "x.txt"), tmp.path(), bytes).await,
        Err(BErr::Transient(_))
    ));
    assert!(matches!(
        b.trash("series/vol1.cbz", None).await,
        Err(BErr::Transient(_))
    ));
    let log = take_log(&s);
    assert!(
        !log.is_empty()
            && log.iter().all(|l| ["OPTIONS", "PROPFIND"]
                .map(|m| format!("{m} /mokuro-reader/ 503"))
                .contains(l)),
        "{log:?}"
    );
    let caps = b.caps();
    assert!(!caps.cas_create && !caps.cas_overwrite && !caps.pinned_read);

    *s.flags.answer.lock() = None;
    assert_eq!(b.locate_roots("mokuro-reader").await.unwrap().len(), 1);
    assert_eq!(b.probe(), s.connect().await.probe());
    assert_eq!(b.caps(), s.connect().await.caps());
    take_log(&s);
    assert_eq!(read_all(&b, "series/vol1.cbz").await, b"volume one bytes");
    assert_eq!(take_log(&s).len(), 1, "the probe has run");
}

/// A server that takes requests and is too busy to write yet has not said that nobody may:
/// the next call finds out. One that refuses is read as it is.
#[tokio::test]
async fn a_server_too_busy_to_write_is_asked_again() {
    let s = Server::start().await;
    let can = s.connect().await.probe();
    for method in ["MKCOL", "PUT"] {
        for status in [423, 429, 502, 503, 504] {
            answer(&s, move |m, _| (m == method).then_some(status));
            let b = WebDavBackend::new(s.hasty()).unwrap();
            let e = b.locate_roots("mokuro-reader").await.unwrap_err();
            assert!(
                matches!(e, BErr::Transient(_) | BErr::Throttled(_)),
                "{method} {status}: {e:?}"
            );
            answer(&s, |_, _| None);
            assert_eq!(b.locate_roots("mokuro-reader").await.unwrap().len(), 1);
            assert_eq!(b.probe(), can, "{method} {status}");
        }
        for status in [403, 405, 500, 507] {
            answer(&s, move |m, _| (m == method).then_some(status));
            let b = WebDavBackend::new(s.hasty()).unwrap();
            assert_eq!(b.locate_roots("mokuro-reader").await.unwrap().len(), 1);
            assert!(!b.probe().writable, "{method} {status}");
        }
        answer(&s, |_, _| None);
    }
}

/// A server that gets too busy while it is asked what it can do has not said that it can do
/// less: the next call asks again.
#[tokio::test]
async fn a_server_that_gets_busy_during_the_probe_is_asked_again() {
    let s = Server::start().await;
    take_log(&s);
    let can = s.connect().await.probe();
    let puts = take_log(&s);
    let puts = puts.iter().filter(|l| l.starts_with("PUT")).count();
    assert!(can.if_match && can.if_none_match && puts > 4, "{can:?}");
    for before in 1..puts {
        let sent = std::sync::atomic::AtomicUsize::new(0);
        let busy = move |m: &str| m == "PUT" && sent.fetch_add(1, SeqCst) >= before;
        answer(&s, move |m, _| busy(m).then_some(503));
        let b = WebDavBackend::new(s.hasty()).unwrap();
        let e = b.locate_roots("mokuro-reader").await.unwrap_err();
        assert!(matches!(e, BErr::Transient(_)), "{before}: {e:?}");
        answer(&s, |_, _| None);
        assert_eq!(b.locate_roots("mokuro-reader").await.unwrap().len(), 1);
        assert_eq!(b.probe(), can, "{before}");
    }
}

/// The folder of a probe that broke off is still there and cannot be deleted now: that says
/// nothing about the server either. Where only the folder stays, the probe runs in it.
#[tokio::test]
async fn a_leftover_probe_folder_is_no_answer() {
    let s = Server::start().await;
    s.flags.propagate.store(true, SeqCst);
    let can = s.connect().await.probe();
    assert!(can.if_none_match && can.nested_propagation, "{can:?}");
    let leftover = s.lib.join(".bunko-probe-d");
    answer(&s, |m, _| (m == "DELETE").then_some(502));
    assert_eq!(s.connect().await.probe(), can);
    let left = |name: &str| leftover.join(name).exists();
    assert!(left(".bunko-probe-new") && left("n/f"));

    answer(&s, |m, _| matches!(m, "DELETE" | "PUT").then_some(502));
    let b = WebDavBackend::new(s.hasty()).unwrap();
    let e = b.locate_roots("mokuro-reader").await.unwrap_err();
    assert!(matches!(e, BErr::Transient(_)), "{e:?}");
    let folder = |m: &str, p: &str| m == "DELETE" && p.ends_with("/.bunko-probe-d/");
    answer(&s, move |m, p| folder(m, p).then_some(502));
    assert_eq!(b.locate_roots("mokuro-reader").await.unwrap().len(), 1);
    assert_eq!(b.probe(), can);
    answer(&s, |_, _| None);
    assert_eq!(s.connect().await.probe(), can);
    assert!(!leftover.exists());
}

/// A library folder that somebody made after Bunko had looked for it: with it there, the
/// server is asked what it can do.
#[tokio::test]
async fn a_folder_that_comes_later_is_probed() {
    let s = Server::start().await;
    let can = s.connect().await.probe();
    let b = WebDavBackend::new(WebDavConfig {
        folder: "mokuro-reader/Later".into(),
        ..s.cfg()
    })
    .unwrap();
    assert_eq!(b.locate_roots("Later").await, Ok(vec![]));
    assert!(!b.probe().folder_exists);
    s.out_of_band(|lib| std::fs::create_dir(lib.join("Later")).unwrap());
    assert_eq!(b.locate_roots("Later").await.unwrap().len(), 1);
    assert_eq!(b.probe(), can);
}

/// A server that takes a request and never answers it fails the call in the time the probe
/// has.
#[tokio::test]
async fn a_server_that_never_answers_is_given_up_on() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let b = WebDavBackend::new(WebDavConfig {
        url: format!("http://{}/dav/", listener.local_addr().unwrap()),
        username: "admin".into(),
        password: "secret".into(),
        folder: "mokuro-reader".into(),
        allow_http: true,
        state_dir: tmp.path().to_path_buf(),
        probe_timeout: Some(Duration::from_millis(50)),
        ..Default::default()
    })
    .unwrap();
    let look = tokio::time::timeout(Duration::from_secs(20), b.locate_roots("mokuro-reader"));
    let r = look.await.expect("an answer in time");
    assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
}

/// A password the server refuses is sent once, whatever is asked for afterwards.
#[tokio::test]
async fn a_refused_password_is_not_sent_again() {
    let s = Server::start().await;
    answer(&s, |_, _| Some(401));
    let b = WebDavBackend::new(s.cfg()).unwrap();
    // `AuthRevoked` stops every call of the store's too (the governor).
    let root = b.locate_roots("mokuro-reader").await;
    assert_eq!(root, Err(BErr::AuthRevoked));
    assert_eq!(b.stat("series/vol1.cbz").await, Err(BErr::AuthRevoked));
    assert!(b.ready().await.is_err());
    let log = take_log(&s);
    assert_eq!(log.len(), 1, "{log:?}");
}

/// A store opened while its server is away shows what its index holds and starts nothing
/// on the server. Once the server is back it catches up, and uses all the server can do:
/// a replace is moved into place.
#[test]
fn a_store_opened_while_its_server_is_away_catches_up() {
    use bunko_store::{Durability, Mode, Origin, WriteIntent, fs};
    use std::time::{Duration, Instant};
    let mut r = StoreRig::start(71);
    r.open = None;
    answer(&r.s, |_, _| Some(503));
    let be = WebDavBackend::new(r.s.cfg()).unwrap();
    r.open_on(72, be);
    let t0 = Instant::now();
    while r.store().feed().failing().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    let names = |r: &StoreRig| -> BTreeSet<String> {
        fs::read_dir(r.root.join("series"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    };
    assert_eq!(
        names(&r),
        BTreeSet::from(["vol1.cbz".into(), "vol1.mokuro".into()])
    );
    let e = fs::remove_file(r.root.join("series/vol1.cbz")).unwrap_err();
    assert!(
        matches!(
            bunko_store::classify(&e),
            bunko_store::ErrorClass::Unavailable { .. }
        ),
        "{e:?}"
    );

    r.s.out_of_band(|lib| std::fs::write(lib.join("series/vol2.cbz"), b"two").unwrap());
    *r.s.flags.answer.lock() = None;
    r.store().feed().poll_now();
    let t0 = Instant::now();
    while !names(&r).contains("vol2.cbz") {
        assert!(t0.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(names(&r).contains("vol1.cbz"));
    assert_eq!(r.store().feed().failing(), None);

    take_log(&r.s);
    let src = r.tmp.path().join("src");
    std::fs::write(&src, b"again").unwrap();
    let dav = Origin::Dav { user: None };
    let intent = WriteIntent::new(Mode::Replace { base: None }, dav, Durability::Sync);
    fs::publish(&src, r.root.join("series/vol1.mokuro"), &intent).unwrap();
    let log = take_log(&r.s);
    let sent: Vec<&String> = log
        .iter()
        .filter(|l| l.starts_with("PUT ") || l.starts_with("MOVE "))
        .collect();
    assert_eq!(sent.len(), 2, "{log:?}");
    assert!(sent[0].starts_with("PUT /mokuro-reader/series/.bunko-"));
    assert!(sent[1].starts_with("MOVE /mokuro-reader/series/.bunko-"));
}

/// Apache as it comes, away when Bunko starts: folders by their final `/`, weak tags for new
/// files. A series deleted and made again there is empty, and a file of the old one that
/// comes back is listed as somebody else's, although Bunko once wrote it.
#[test]
fn a_series_is_deleted_and_made_again_on_a_server_like_apache() {
    use bunko_store::{Durability, Origin, fs};
    let mut r = StoreRig::start(73);
    r.open = None;
    *r.s.flags.short_address.lock() = Some(APACHE);
    *r.s.flags.weak.lock() = Some(true);
    answer(&r.s, |_, _| Some(503));
    let be = WebDavBackend::new(r.s.cfg()).unwrap();
    r.open_on(74, be);
    r.wait("the storage is away", || {
        r.store().feed().failing().is_some()
    });
    *r.s.flags.answer.lock() = None;
    r.store().feed().poll_now();
    r.wait("the storage is back", || {
        r.store().feed().failing().is_none()
    });

    let ocr = || Origin::Ocr {
        claim: "v1".to_string(),
    };
    let own = |r: &StoreRig, rel: &str| fs::metadata(r.root.join(rel)).unwrap().own();
    let rel = "series/new.mokuro";
    r.write(rel, ocr(), Durability::Sync).unwrap();
    *r.s.flags.weak.lock() = Some(false);
    r.store().feed().poll_now();
    r.wait("the write is confirmed", || r.store().outbox().is_empty());
    assert!(own(&r, rel));

    let was = as_it_is(&r.s.lib, &[rel, "series/vol1.cbz"]);
    fs::remove_dir_all(r.root.join("series")).unwrap();
    assert!(!r.s.lib.join("series").exists());
    fs::create_dir(r.root.join("series")).unwrap();
    assert_eq!(fs::read_dir(r.root.join("series")).unwrap().count(), 0);
    r.write("series/next.mokuro", ocr(), Durability::Sync)
        .unwrap();
    r.s.out_of_band(|_| was.iter().for_each(put_back));
    r.store().feed().poll_now();
    r.wait("both are listed again", || {
        [rel, "series/vol1.cbz"]
            .iter()
            .all(|f| fs::exists(r.root.join(f)))
    });
    assert!(!own(&r, rel), "the one that was Bunko's is gone");
    assert!(own(&r, "series/next.mokuro"));
    assert!(!fs::exists(r.root.join("series/vol1.mokuro")));
    r.wait("nothing waits", || r.store().outbox().is_empty());
    let conflicts = r.store().conflicts();
    assert!(conflicts.is_empty(), "{conflicts:?}");
}

/// The Status fast path through a store (queue file v2 §6.6, §12.1): a series' queue
/// file the store holds is written with one PUT and no stat, and the version the PUT's
/// answer gave is the one the server reports for the file, so the write stays Bunko's
/// own. (bunko-dav never lists the name, so the version is checked with a stat.)
#[test]
fn a_status_write_through_the_store_is_one_put_and_keeps_the_servers_version() {
    use bunko_remote::{RemoteStore, RemoteStoreConfig};
    use bunko_store::{Durability, LibraryStore, Mode, Origin, WriteIntent, fs};
    use std::time::Duration;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let s = rt.block_on(Server::start());
    let be = Arc::new(rt.block_on(s.connect()));
    let other = rt.block_on(s.connect());
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cloud/s/library");
    let mut cfg = RemoteStoreConfig::new(&root, tmp.path().join("cloud/s"), "mokuro-reader");
    cfg.disk = bunko_remote::disk::DiskProbe::roomy();
    cfg.poll_active = Duration::from_secs(3600);
    cfg.poll_idle = Duration::from_secs(3600);
    cfg.lease = false;
    cfg.retry_base = Duration::from_millis(20);
    cfg.mount_id = 3;
    let store = RemoteStore::open_shared(cfg, be).unwrap();
    store.set_lease_gate(Arc::new(|| true));
    let _mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
    assert!(store.wait_steady(Duration::from_secs(30)));

    let dest = root.join("series").join(".mokuro-series-queue.json");
    let write = |n: u32| {
        let src = tmp.path().join(format!("q{n}.json"));
        std::fs::write(&src, format!("{{\"v\":2,\"rev\":{n}}}")).unwrap();
        fs::publish(
            &src,
            &dest,
            &WriteIntent::new(
                Mode::Replace { base: None },
                Origin::Status,
                Durability::Deferred,
            ),
        )
        .unwrap();
        assert!(store.wait_outbox_idle(Duration::from_secs(30)));
    };
    let check = || {
        let meta = fs::metadata(&dest).unwrap();
        let server = rt
            .block_on(other.stat("series/.mokuro-series-queue.json"))
            .unwrap()
            .unwrap();
        assert_eq!(
            meta.version().map(|v| v.as_str().to_string()),
            Some(server.cver),
            "the version kept is the server's"
        );
        assert!(meta.own());
    };
    write(1);
    check();
    for n in 2..4 {
        take_log(&s);
        write(n);
        assert_eq!(
            take_log(&s),
            vec!["PUT /mokuro-reader/series/.mokuro-series-queue.json -"]
        );
        assert_eq!(
            std::fs::read(s.lib.join("series/.mokuro-series-queue.json")).unwrap(),
            format!("{{\"v\":2,\"rev\":{n}}}").as_bytes()
        );
        check();
    }
    assert!(store.conflicts().is_empty(), "{:?}", store.conflicts());
    drop(_mount);
    drop(store);
    drop(s);
    rt.shutdown_timeout(Duration::from_secs(5));
}

/// A whole library on a server that wants a folder's final `/`: a series is renamed and
/// deleted there. One the server refuses to delete stays in the library.
#[test]
fn a_series_is_renamed_and_deleted_on_a_server_that_wants_final_slashes() {
    use std::fs;
    for refusal in [APACHE, NGINX] {
        let r = StoreRig::start(7701);
        let abs = |rel: &str| r.root.join(rel);
        *r.s.flags.short_address.lock() = Some(refusal);
        bunko_store::fs::rename(abs("series"), abs("Saga 1")).unwrap();
        assert!(r.s.lib.join("Saga 1/vol1.cbz").is_file() && !r.s.lib.join("series").exists());

        answer(&r.s, |m, _| (m == "DELETE").then_some(409));
        bunko_store::fs::remove_dir_all(abs("Saga 1")).unwrap_err();
        bunko_store::fs::remove_file(abs("Saga 1/vol1.cbz")).unwrap_err();
        assert!(bunko_store::fs::is_file(abs("Saga 1/vol1.cbz")));
        assert!(bunko_store::fs::is_file(abs("Saga 1/vol1.mokuro")));

        *r.s.flags.answer.lock() = None;
        bunko_store::fs::remove_dir_all(abs("Saga 1")).unwrap();
        assert!(!r.s.lib.join("Saga 1").exists());
        assert!(!bunko_store::fs::exists(abs("Saga 1")));
        assert_eq!(fs::read(r.s.lib.join("Other/a/b.txt")).unwrap(), b"deep");
    }
}

/// A folder takes the place of a file after Bunko's last look, right before the delete is
/// sent: such a server refuses it, and the folder stays with what is in it.
#[test]
fn a_folder_that_came_right_before_the_delete_of_a_file_stays() {
    for refusal in [APACHE, NGINX] {
        let r = StoreRig::start(7702);
        *r.s.flags.short_address.lock() = Some(refusal);
        let (dav, file) = (r.s.dav.clone(), r.s.lib.join("series/vol1.mokuro"));
        let once = AtomicBool::new(false);
        r.store().set_failpoint(Some(Arc::new(move |p: &str| {
            if p == "UPLOADING" && !once.swap(true, Ordering::AcqRel) {
                std::fs::remove_file(&file).unwrap();
                std::fs::create_dir(&file).unwrap();
                std::fs::write(file.join("new.cbz"), b"new").unwrap();
                dav.propfind_cache().invalidate();
            }
            false
        })));
        let e = bunko_store::fs::remove_file(r.root.join("series/vol1.mokuro")).unwrap_err();
        assert!(bunko_store::is_conflict(&e), "{e}");
        let new = r.s.lib.join("series/vol1.mokuro/new.cbz");
        assert_eq!(std::fs::read(new).unwrap(), b"new");
        r.store().set_failpoint(None);
    }
}

// ---- new names a server may not keep ------------------------------------------------------

/// What [`NameServer`] does with the names of the name probe.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Keeps {
    /// Every name, byte for byte (a Linux server).
    All,
    /// `\` separates folders; a file whose folder is missing makes it.
    BackslashAsFolder,
    /// The part after a `:` is dropped, as a stream of the file it names.
    NotAfterColon,
    /// A name with a `\` is refused, with this status; every other is kept.
    AllButBackslash(u16),
    /// A byte that is not UTF-8 is shown as U+FFFD.
    ReplacesBytes,
    /// Such a byte is kept as the letter it is in Latin-1 (Nextcloud).
    BytesAsLatin1,
    /// A listing with one of these names in it is no XML.
    BreaksListings,
    /// A listing ends at one of these names (Go's WebDAV library).
    CutsListings,
    /// A listing with one of these names in it is an error.
    FailsListings,
    /// A folder with one of these names in it is not deleted.
    FolderStays,
    /// No folder can be made: the answer is this status.
    NoNewFolder(u16),
    /// A listing leaves out every name that starts with a `.`.
    HidesDotNames,
}

struct NameState {
    keeps: Keeps,
    /// Every path (decoded, no edge slashes), and whether it is a folder.
    tree: BTreeMap<Vec<u8>, bool>,
    /// What the next PUTs answer instead (`None`: as ever).
    fail_puts: VecDeque<Option<u16>>,
    /// Another program empties the folder before its next listing.
    empty_next: bool,
    log: Vec<String>,
}

/// A small WebDAV server that treats names as [`Keeps`] says.
struct NameServer {
    url: String,
    state: Arc<Mutex<NameState>>,
    dir: tempfile::TempDir,
}

fn name_answer(st: &mut NameState, method: &str, path: &str) -> (u16, String) {
    let enc = |b: &[u8]| {
        percent_encoding::percent_encode(b, percent_encoding::NON_ALPHANUMERIC)
            .to_string()
            .replace("%2F", "/")
    };
    let mut p: Vec<u8> = percent_encoding::percent_decode_str(path.trim_matches('/')).collect();
    st.log.push(format!("{method} {}", p.escape_ascii()));
    if method == "PUT" {
        if let Some(s) = st.fail_puts.pop_front().flatten() {
            return (s, String::new());
        }
        match st.keeps {
            Keeps::AllButBackslash(s) if p.contains(&b'\\') => return (s, String::new()),
            Keeps::BackslashAsFolder => {
                p.iter_mut()
                    .filter(|b| **b == b'\\')
                    .for_each(|b| *b = b'/');
                if let Some(i) = p.iter().rposition(|b| *b == b'/') {
                    st.tree.insert(p[..i].to_vec(), true);
                }
            }
            Keeps::NotAfterColon => {
                p.truncate(p.iter().position(|b| *b == b':').unwrap_or(p.len()));
            }
            Keeps::ReplacesBytes => p = String::from_utf8_lossy(&p).into_owned().into_bytes(),
            Keeps::BytesAsLatin1 if std::str::from_utf8(&p).is_err() => {
                p = p.iter().map(|b| char::from(*b)).collect::<String>().into();
            }
            _ => {}
        }
        st.tree.insert(p, false);
        return (201, String::new());
    }
    match method {
        "OPTIONS" => (200, String::new()),
        "MKCOL" if st.tree.contains_key(&p) => (405, String::new()),
        "MKCOL" => {
            if let Keeps::NoNewFolder(s) = st.keeps {
                return (s, String::new());
            }
            st.tree.insert(p, true);
            (201, String::new())
        }
        "DELETE" => {
            let below = [&p[..], b"/"].concat();
            let odd = |k: &Vec<u8>| k.starts_with(&below) && k.contains(&b':');
            if st.keeps == Keeps::FolderStays && st.tree.keys().any(odd) {
                return (500, String::new());
            }
            st.tree.retain(|k, _| *k != p && !k.starts_with(&below));
            (204, String::new())
        }
        "PROPFIND" if !st.tree.contains_key(&p) => (404, String::new()),
        "PROPFIND" => {
            let below = [&p[..], b"/"].concat();
            if std::mem::take(&mut st.empty_next) {
                st.tree.retain(|k, _| !k.starts_with(&below));
            }
            let mut out = String::from("<D:multistatus xmlns:D=\"DAV:\">");
            for (k, dir) in &st.tree {
                let child = k
                    .strip_prefix(&below[..])
                    .is_some_and(|r| !r.contains(&b'/'));
                if *k != p && !child {
                    continue;
                }
                match st.keeps {
                    Keeps::HidesDotNames if child && k[below.len()] == b'.' => continue,
                    Keeps::BreaksListings if k.contains(&b':') => out.push_str("<<"),
                    Keeps::CutsListings if k.contains(&b':') => return (207, out),
                    Keeps::FailsListings if k.contains(&b':') => return (500, String::new()),
                    _ => {}
                }
                let kind = if *dir { "<D:collection/>" } else { "" };
                out.push_str(&format!(
                    "<D:response><D:href>/{}</D:href><D:propstat><D:prop>\
                     <D:resourcetype>{kind}</D:resourcetype></D:prop>\
                     <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                    enc(k)
                ));
            }
            out.push_str("</D:multistatus>");
            (207, out)
        }
        _ => (405, String::new()),
    }
}

impl NameServer {
    async fn start(keeps: Keeps) -> NameServer {
        let state = Arc::new(Mutex::new(NameState {
            keeps,
            tree: [
                (b"dav".to_vec(), true),
                (b"dav/mokuro-reader".to_vec(), true),
            ]
            .into(),
            fail_puts: VecDeque::new(),
            empty_next: false,
            log: Vec::new(),
        }));
        let st = state.clone();
        let app = Router::new().fallback(move |req: Request<Body>| {
            let st = st.clone();
            async move {
                let (parts, body) = req.into_parts();
                let _ = axum::body::to_bytes(body, usize::MAX).await;
                let (status, xml) =
                    name_answer(&mut st.lock(), parts.method.as_str(), parts.uri.path());
                Response::builder()
                    .status(status)
                    .body(Body::from(xml))
                    .unwrap()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/dav/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        NameServer {
            url,
            state,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    /// Connected, with the connect probe out of the log.
    async fn connect(&self) -> WebDavBackend {
        let b = WebDavBackend::connect(WebDavConfig {
            url: self.url.clone(),
            username: "admin".into(),
            password: "secret".into(),
            folder: "mokuro-reader".into(),
            allow_http: true,
            state_dir: self.dir.path().to_path_buf(),
            ..Default::default()
        })
        .await
        .unwrap();
        self.state.lock().log.clear();
        b
    }

    /// The requests since the last look; nothing of a probe is left on the server.
    fn log(&self) -> Vec<String> {
        let mut st = self.state.lock();
        assert_eq!(st.tree.len(), 2, "left behind: {:?}", st.tree);
        std::mem::take(&mut st.log)
    }
}

const COLON: &str = "Re:Zero 1.cbz";
const BACKSLASH: &str = "a␛＼b.cbz";
const CONTROL: &str = "Icon␛013";
const STRAY_BYTE: &str = "caf␛233.cbz";

/// A server that gives the names back as they were sent takes new ones like them. It is
/// asked once, when the first such name comes, and with six files (one has a plain
/// name) in a folder of Bunko's own, which goes again.
#[tokio::test]
async fn new_names_are_taken_once_the_server_was_seen_to_keep_them() {
    let s = NameServer::start(Keeps::All).await;
    let b = s.connect().await;
    for plain in [
        "Vol 1.cbz",
        "Who? * \"<a|b>\" #1 100%.cbz",
        "巻 1. ",
        "a\u{85}b",
        "␛␛.cbz",
    ] {
        assert_eq!(b.accepts_name(plain, false).await, Ok(()), "{plain:?}");
    }
    // No clean name, or one whose mark may be in no address.
    for bad in [
        "",
        ".",
        "..",
        "a/b",
        "a\0b",
        "a\\b",
        "a␛",
        "␛",
        "␛046␛046",
        "a␛／b",
        "a␛000b",
        "a␛＼..␛＼b",
    ] {
        assert_eq!(
            b.accepts_name(bad, false).await,
            Err(BErr::InvalidName),
            "{bad:?}"
        );
    }
    assert!(s.log().is_empty(), "no request for a name like these");
    assert_eq!(b.accepts_name(COLON, false).await, Ok(()));
    let log = s.log();
    let puts: Vec<_> = log.iter().filter(|l| l.starts_with("PUT")).collect();
    assert_eq!(puts.len(), 6, "{log:?}");
    assert!(
        log.iter()
            .all(|l| l.contains(" dav/mokuro-reader/.bunko-probe-names")),
        "{log:?}"
    );
    assert_eq!(b.accepts_name(BACKSLASH, true).await, Ok(()));
    assert_eq!(b.accepts_name(CONTROL, false).await, Ok(()));
    // Another way to write the name before it, on a Windows disk.
    for stream in ["Vol 1.cbz::$DATA", "Vol 1.cbz:x:$data"] {
        assert_eq!(
            b.accepts_name(stream, false).await,
            Err(BErr::InvalidName),
            "{stream}"
        );
    }
    assert!(s.log().is_empty(), "asked once");
    // A new connection asks again: the server may be another one.
    let b = s.connect().await;
    assert_eq!(b.accepts_name(CONTROL, false).await, Ok(()));
    assert!(!s.log().is_empty());
}

/// A server that takes a file and then lists it under another name gets no new one like
/// it: there one name can lead to another file or folder. The other kinds of names, which
/// it gives back as they were sent, are taken. Where a listing fails, none is.
#[tokio::test]
async fn a_server_that_changes_a_name_gets_no_new_one_like_it() {
    let all = [COLON, BACKSLASH, CONTROL, STRAY_BYTE];
    for (keeps, changed) in [
        (Keeps::BackslashAsFolder, &[BACKSLASH][..]),
        (Keeps::NotAfterColon, &[COLON]),
        (Keeps::ReplacesBytes, &[STRAY_BYTE]),
        (Keeps::BytesAsLatin1, &[STRAY_BYTE]),
        (Keeps::HidesDotNames, &[]),
        (Keeps::BreaksListings, &all),
        (Keeps::CutsListings, &all),
        (Keeps::FailsListings, &all),
    ] {
        let s = NameServer::start(keeps).await;
        let b = s.connect().await;
        for name in all {
            let want = match changed.contains(&name) {
                true => Err(BErr::InvalidName),
                false => Ok(()),
            };
            assert_eq!(
                b.accepts_name(name, false).await,
                want,
                "{keeps:?} {name:?}"
            );
        }
        // One name of two kinds.
        let both = b.accepts_name("Re:Zero caf␛233.cbz", false).await;
        let kept = !changed.contains(&COLON) && !changed.contains(&STRAY_BYTE);
        assert_eq!(both.is_ok(), kept, "{keeps:?}");
        let probes = s.log().iter().filter(|l| l.starts_with("MKCOL")).count();
        assert_eq!(probes, 1, "{keeps:?}: the answer is kept");
        assert_eq!(b.accepts_name("Vol 1.cbz", false).await, Ok(()));
    }
}

/// No request that would make such a file or folder leaves, whoever asks for it; a
/// move to another folder under the same name needs no answer.
#[tokio::test]
async fn an_unproven_name_is_never_sent() {
    let s = NameServer::start(Keeps::NotAfterColon).await;
    let b = s.connect().await;
    let to = UploadTarget::New {
        parent: "",
        name: COLON,
    };
    let op = OpCtx::default();
    let refused = Some(BErr::InvalidName);
    assert_eq!(upload(&b, to, s.dir.path(), b"x").await.err(), refused);
    assert_eq!(b.mkdir("", COLON, &op).await.err(), refused);
    assert_eq!(b.copy("a.cbz", "", COLON).await.err(), refused);
    let renamed = b.update("a.cbz", None, Some(COLON), None).await;
    assert_eq!(renamed.err(), refused);
    let log = s.log();
    assert!(
        log.iter().all(|l| l.contains("/.bunko-probe-names")),
        "{log:?}"
    );
    let _ = b.update("a␛：b.cbz", Some("Other"), None, None).await;
    assert!(s.log()[0].starts_with("MOVE dav/mokuro-reader/a:b.cbz"));
}

/// A server that refuses one kind of name, as many do with `\`, keeps the others. A
/// failure that would pass is a refusal too when only that name brings it, each time (a
/// proxy whose server drops the request): the server is asked once all the same.
#[tokio::test]
async fn a_kind_of_name_the_server_refuses_is_refused_alone() {
    for status in [400, 403, 404, 408, 500, 502, 503, 504] {
        let s = NameServer::start(Keeps::AllButBackslash(status)).await;
        let b = s.connect().await;
        assert_eq!(b.accepts_name(COLON, false).await, Ok(()), "{status}");
        assert_eq!(b.accepts_name(CONTROL, false).await, Ok(()), "{status}");
        for name in [BACKSLASH, "aa:␛＼b"] {
            assert_eq!(
                b.accepts_name(name, false).await,
                Err(BErr::InvalidName),
                "{status} {name:?}"
            );
        }
        let probes = s.log().iter().filter(|l| l.starts_with("MKCOL")).count();
        assert_eq!(probes, 1, "{status}: the answer is kept");
    }
}

/// A server that cannot answer now has not refused the name: the next one asks again.
/// One that takes no file or folder at all now has said nothing about the name either.
#[tokio::test]
async fn a_probe_that_could_not_run_is_not_an_answer() {
    let s = NameServer::start(Keeps::All).await;
    let b = s.connect().await;
    let error_500 = BErr::Transient("server error (500)".into());
    for (status, want) in [
        (500, error_500.clone()),
        (503, BErr::Transient("service unavailable (503)".into())),
        (429, BErr::Throttled(None)),
        (401, BErr::AuthExpired),
        (507, BErr::StorageFull),
    ] {
        // With the first file, and with the second and whatever is asked after it.
        for puts in [vec![Some(status)], vec![None, Some(status), Some(status)]] {
            s.state.lock().fail_puts = puts.into();
            let got = b.accepts_name(COLON, false).await;
            assert_eq!(got.as_ref(), Err(&want), "{status}");
            s.log();
        }
        s.state.lock().fail_puts.clear();
    }
    s.state.lock().empty_next = true;
    assert!(
        matches!(b.accepts_name(COLON, false).await, Err(BErr::Transient(_))),
        "another program's doing"
    );
    s.log();
    for status in [403, 405] {
        s.state.lock().fail_puts = [Some(status)].into();
        let got = b.accepts_name(COLON, false).await;
        assert!(matches!(got, Err(BErr::Transient(_))), "{status}: {got:?}");
        s.log();
    }
    s.state.lock().keeps = Keeps::NoNewFolder(500);
    assert_eq!(b.accepts_name(COLON, false).await, Err(error_500));
    s.state.lock().keeps = Keeps::NoNewFolder(403);
    let got = b.accepts_name(COLON, false).await;
    assert!(matches!(got, Err(BErr::Transient(_))), "{got:?}");
    s.state.lock().keeps = Keeps::All;
    assert_eq!(b.accepts_name(COLON, false).await, Ok(()));
    s.log();
}

/// One failure that passes in the middle of a probe is asked again there and then.
#[tokio::test]
async fn a_probe_rides_out_a_failure_that_passes() {
    for status in [500, 502] {
        let s = NameServer::start(Keeps::All).await;
        let b = s.connect().await;
        s.state.lock().fail_puts = [None, Some(status), None, None, None, Some(503)].into();
        for name in [COLON, BACKSLASH, CONTROL] {
            assert_eq!(
                b.accepts_name(name, false).await,
                Ok(()),
                "{status} {name:?}"
            );
        }
        let probes = s.log().iter().filter(|l| l.starts_with("MKCOL")).count();
        assert_eq!(probes, 1, "{status}");
    }
}

/// A server that takes a file with such a name and then does not delete its folder: the
/// next connection finds out all the same what the server can do and which names it
/// keeps, and leaves no second folder.
#[tokio::test]
async fn a_probe_folder_that_stays_does_not_hide_what_the_server_can_do() {
    let s = NameServer::start(Keeps::FolderStays).await;
    let b = s.connect().await;
    let before = b.probe();
    assert!(before.writable, "{before:?}");
    assert_eq!(b.accepts_name(COLON, false).await, Ok(()));
    let left = s.state.lock().tree.clone();
    assert!(left.len() > 2, "the folder stays");
    let b = s.connect().await;
    assert_eq!(b.probe(), before);
    assert_eq!(b.accepts_name(COLON, false).await, Ok(()));
    assert_eq!(s.state.lock().tree, left);
}

/// Several uploads at once that need the answer wait for one probe.
#[tokio::test]
async fn names_that_come_together_ask_once() {
    let s = NameServer::start(Keeps::All).await;
    let b = s.connect().await;
    let (x, y, z) = tokio::join!(
        b.accepts_name(COLON, false),
        b.accepts_name(BACKSLASH, false),
        b.accepts_name(CONTROL, false)
    );
    assert_eq!((x, y, z), (Ok(()), Ok(()), Ok(())));
    let probes = s.log().iter().filter(|l| l.starts_with("MKCOL")).count();
    assert_eq!(probes, 1);
}

// ---- a file has its name once it is whole ----

/// More bytes than one piece of a request holds, other ones for each `seed`.
fn big(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

fn write_in_place(s: &Server, go_on: impl Fn(&str, u64) -> bool + Send + Sync + 'static) {
    *s.flags.in_place.lock() = Some(Arc::new(go_on));
}

/// Do every MOVE by hand: `by` gets its number, from 0, and the file it is about, and may do
/// something with it before it answers. `None`: the server does it. The count of them.
fn on_move(
    s: &Server,
    by: impl Fn(usize, &Path) -> Option<u16> + Send + Sync + 'static,
) -> Arc<AtomicUsize> {
    let (lib, dav) = (s.lib.clone(), s.dav.clone());
    let moves = Arc::new(AtomicUsize::new(0));
    let n = moves.clone();
    answer(s, move |m, path| {
        if m != "MOVE" {
            return None;
        }
        let from = lib.join(path.strip_prefix(ROOT).unwrap());
        let r = by(n.fetch_add(1, SeqCst), &from);
        dav.propfind_cache().invalidate();
        r
    });
    moves
}

async fn without_cas(s: &Server) -> WebDavBackend {
    WebDavBackend::connect(WebDavConfig {
        disable_cas: true,
        ..s.cfg()
    })
    .await
    .unwrap()
}

/// Upload `data` to `rel`: as a new file, or over the one that is there.
async fn send(b: &WebDavBackend, rel: &str, tmp: &Path, data: &[u8]) -> Result<RNode, BErr> {
    let old = b.stat(rel).await.unwrap();
    let to = match &old {
        Some(n) => UploadTarget::Replace {
            pid: rel,
            if_cver: Some(&n.cver),
        },
        None => new_in("series", rel.strip_prefix("series/").unwrap()),
    };
    upload(b, to, tmp, data).await
}

fn sent(log: &[String], method: &str) -> usize {
    log.iter().filter(|l| l.starts_with(method)).count()
}

/// On a server that shows a file while it is being written: at no moment, and after no break,
/// is a part of a file there under its name, and the old one stays until the new one is whole.
#[tokio::test]
async fn a_file_has_its_name_once_it_is_whole() {
    const LEN: usize = 300_000;
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    let tmp = tempfile::tempdir().unwrap();
    for b in [s.connect().await, without_cas(&s).await] {
        for (i, name) in ["vol1.cbz", "vol2.cbz", "vol2.mokuro", "vol2.webp"]
            .into_iter()
            .enumerate()
        {
            let rel = format!("series/{name}");
            let file = s.lib.join(&rel);
            // Broken off after the first piece, half-way, and with every byte sent.
            for (n, last) in [1, LEN / 2, LEN, usize::MAX].into_iter().enumerate() {
                let before = std::fs::read(&file).ok();
                let new = big((i * 4 + n) as u8 + 1, LEN);
                let shown = Arc::new(Mutex::new(Vec::new()));
                write_in_place(&s, {
                    let (file, before, shown) = (file.clone(), before.clone(), shown.clone());
                    move |_, size| {
                        if std::fs::read(&file).ok() != before {
                            shown.lock().push(size);
                        }
                        size < last as u64
                    }
                });
                let r = send(&b, &rel, tmp.path(), &new).await;
                assert_eq!(*shown.lock(), Vec::<u64>::new(), "{name}, {last}");
                let there = std::fs::read(&file).ok();
                if last == usize::MAX {
                    assert_eq!(r.unwrap().size, LEN as u64);
                    assert!(there.as_ref() == Some(&new), "{name}");
                } else {
                    assert!(
                        matches!(r, Err(BErr::Transient(_))),
                        "{name}, {last}: {r:?}"
                    );
                    assert!(there == before, "{name}, {last}");
                }
                assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
            }
        }
        s.out_of_band(|lib| {
            for name in ["vol2.cbz", "vol2.mokuro", "vol2.webp"] {
                std::fs::remove_file(lib.join("series").join(name)).unwrap();
            }
        });
    }
}

/// What somebody else puts in the file's place while it is on its way stays there.
#[tokio::test]
async fn what_came_meanwhile_is_not_written_over() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    let tmp = tempfile::tempdir().unwrap();
    let cas = s.connect().await;
    let plain = without_cas(&s).await;
    let there = |rel: &str| std::fs::read(s.lib.join(rel)).ok();
    // Once, with the first piece.
    let meanwhile = |f: fn(&Path)| {
        let (lib, once) = (s.lib.join("series"), AtomicBool::new(false));
        write_in_place(&s, move |_, _| {
            if !once.swap(true, SeqCst) {
                f(&lib);
            }
            true
        });
    };
    let clean = || assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
    for (b, name) in [(&cas, "cas"), (&plain, "no cas")] {
        meanwhile(|d| std::fs::write(d.join("new.cbz"), b"theirs").unwrap());
        let r = send(b, "series/new.cbz", tmp.path(), &big(1, 90_000)).await;
        assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{name}");
        assert_eq!(there("series/new.cbz").unwrap(), b"theirs", "{name}");

        meanwhile(|d| {
            std::fs::remove_file(d.join("new.cbz")).unwrap();
            std::fs::create_dir(d.join("new.cbz")).unwrap();
            std::fs::write(d.join("new.cbz/theirs"), b"x").unwrap();
        });
        let r = send(b, "series/new.cbz", tmp.path(), &big(1, 90_000)).await;
        assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{name}");
        assert_eq!(there("series/new.cbz/theirs").unwrap(), b"x", "{name}");

        s.out_of_band(|lib| std::fs::remove_dir_all(lib.join("series/new.cbz")).unwrap());
        meanwhile(|d| std::fs::create_dir(d.join("new.cbz")).unwrap());
        let r = send(b, "series/new.cbz", tmp.path(), &big(1, 90_000)).await;
        assert_eq!(r.err(), Some(BErr::NameConflict), "{name}");
        s.out_of_band(|lib| std::fs::remove_dir(lib.join("series/new.cbz")).unwrap());
        clean();
    }
    // Another version of a file, and a deleted one.
    for (b, name) in [(&cas, "cas"), (&plain, "no cas")] {
        meanwhile(|d| std::fs::write(d.join("vol1.cbz"), b"theirs, and newer").unwrap());
        let r = send(b, "series/vol1.cbz", tmp.path(), &big(1, 90_000)).await;
        assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{name}");
        assert_eq!(there("series/vol1.cbz").unwrap(), b"theirs, and newer");
        meanwhile(|d| std::fs::remove_file(d.join("vol1.cbz")).unwrap());
        let r = send(b, "series/vol1.cbz", tmp.path(), &big(1, 90_000)).await;
        assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{name}");
        assert_eq!(there("series/vol1.cbz"), None, "{name}");
        clean();
        s.out_of_band(|lib| std::fs::write(lib.join("series/vol1.cbz"), b"again").unwrap());
    }
    // The folder went with all that was in it.
    meanwhile(|d| std::fs::remove_dir_all(d).unwrap());
    let r = send(&cas, "series/new.cbz", tmp.path(), &big(1, 90_000)).await;
    assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
    let r = upload(&cas, new_in("series", "new.cbz"), tmp.path(), b"x").await;
    assert_eq!(r.err(), Some(BErr::NotFound));
}

/// A MOVE without a good answer may have been done, may still be running, or not: Bunko looks,
/// and sends the bytes only once.
#[tokio::test]
async fn a_move_with_no_good_answer_is_looked_at() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    for b in [s.connect().await, without_cas(&s).await] {
        for (i, rel) in ["series/vol1.cbz", "series/new.cbz"]
            .into_iter()
            .enumerate()
        {
            let to = s.lib.join(rel);
            let clear = || {
                *s.flags.answer.lock() = None;
                if i == 1 {
                    s.out_of_band(|_| drop(std::fs::remove_file(&to)));
                }
                take_log(&s);
            };
            let landed = |what: &str, data: &[u8], moves: &AtomicUsize, times: usize| {
                assert!(std::fs::read(&to).unwrap() == data, "{what}, {rel}");
                let log = take_log(&s);
                assert_eq!(sent(&log, "PUT"), 1, "{what}, {rel}: {log:?}");
                assert_eq!(moves.load(SeqCst), times, "{what}, {rel}: {log:?}");
                assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
            };
            // Done. The old file of the first one has the same size.
            for (seed, status) in [DROPPED, 404, 500, 502, 504].into_iter().enumerate() {
                let what = format!("done, {status}");
                clear();
                let at = to.clone();
                let moves = on_move(&s, move |_, from| {
                    std::fs::rename(from, &at).unwrap();
                    Some(status)
                });
                let data = big(seed as u8 + 1, 16);
                send(&b, rel, tmp.path(), &data).await.expect(&what);
                landed(&what, &data, &moves, 1);
            }
            // Not done the first time.
            for (seed, status) in [DROPPED, 423, 500, 502].into_iter().enumerate() {
                let what = format!("not done, {status}");
                clear();
                let moves = on_move(&s, move |n, _| (n == 0).then_some(status));
                let data = big(seed as u8 + 11, 5000);
                send(&b, rel, tmp.path(), &data).await.expect(&what);
                landed(&what, &data, &moves, 2);
            }
            // The server removes the old file first, and stumbles then.
            clear();
            let at = to.clone();
            let moves = on_move(&s, move |n, _| {
                let _ = std::fs::remove_file(&at);
                (n == 0).then_some(500)
            });
            let data = big(21, 5000);
            send(&b, rel, tmp.path(), &data).await.unwrap();
            landed("removed first", &data, &moves, 2);
            // It copies, and its proxy does not wait for the end.
            clear();
            let at = to.clone();
            let moves = on_move(&s, move |_, from| {
                let (from, at) = (from.to_path_buf(), at.clone());
                let bytes = std::fs::read(&from).unwrap();
                std::fs::write(&at, &bytes[..1000]).unwrap();
                std::thread::spawn(move || {
                    for end in [2000, 4000, 5000] {
                        std::thread::sleep(Duration::from_millis(300));
                        std::fs::write(&at, &bytes[..end]).unwrap();
                    }
                    std::fs::remove_file(&from).unwrap();
                });
                Some(504)
            });
            let data = big(22, 5000);
            // The listing cache of the test server does not see what the copy does.
            let dav = s.dav.clone();
            let fresh = tokio::spawn(async move {
                loop {
                    dav.propfind_cache().invalidate();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            let r = send(&b, rel, tmp.path(), &data).await;
            fresh.abort();
            s.dav.propfind_cache().invalidate();
            r.unwrap();
            landed("copied", &data, &moves, 1);

            // Refused for good, or gone: the old file stays, and nothing else.
            for status in [403, 405, 423, 507] {
                clear();
                let before = std::fs::read(&to).ok();
                on_move(&s, move |_, _| Some(status));
                let r = send(&b, rel, tmp.path(), b"never").await;
                assert!(r.is_err(), "{status}: {r:?}");
                assert!(std::fs::read(&to).ok() == before, "{status}, {rel}");
                assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
            }
            clear();
            on_move(&s, |_, from| {
                let _ = std::fs::remove_file(from);
                Some(404)
            });
            let r = send(&b, rel, tmp.path(), b"never").await;
            assert!(matches!(r, Err(BErr::Transient(_))), "{rel}: {r:?}");
            // The old file is gone and the new one does not get its place: it is kept.
            if i == 0 {
                clear();
                let at = to.clone();
                on_move(&s, move |_, _| {
                    let _ = std::fs::remove_file(&at);
                    Some(500)
                });
                let r = send(&b, rel, tmp.path(), b"kept").await;
                assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
                let kept = dotfiles(&s.lib.join("series"));
                assert_eq!(kept.len(), 1, "{kept:?}");
                let kept = s.lib.join("series").join(&kept[0]);
                assert_eq!(std::fs::read(&kept).unwrap(), b"kept");
                clear();
                s.out_of_band(|_| std::fs::rename(kept, &to).unwrap());
            }
        }
        *s.flags.answer.lock() = None;
        s.out_of_band(|lib| drop(std::fs::remove_file(lib.join("series/new.cbz"))));
    }
}

/// A server that keeps only a part of the bytes and says that all went well.
#[tokio::test]
async fn a_part_of_a_file_never_gets_its_name() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    for rel in ["series/vol1.cbz", "series/new.cbz"] {
        let before = std::fs::read(s.lib.join(rel)).ok();
        let lib = s.lib.clone();
        write_in_place(&s, move |rel, size| {
            if size == 90_000 {
                let f = std::fs::File::options().write(true).open(lib.join(rel));
                f.unwrap().set_len(40_000).unwrap();
            }
            true
        });
        let r = send(&b, rel, tmp.path(), &big(1, 90_000)).await;
        assert!(matches!(r, Err(BErr::Transient(_))), "{rel}: {r:?}");
        assert!(std::fs::read(s.lib.join(rel)).ok() == before, "{rel}");
        assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
    }
}

/// The server still holds the temporary file of a try that broke off.
#[tokio::test]
async fn a_locked_temporary_file_is_left_alone() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    answer(&s, |m, p| {
        (matches!(m, "PUT" | "DELETE") && p.ends_with("-op1.tmp")).then_some(423)
    });
    for rel in ["series/vol1.cbz", "series/new.cbz"] {
        send(&b, rel, tmp.path(), b"whole").await.unwrap();
        assert_eq!(std::fs::read(s.lib.join(rel)).unwrap(), b"whole");
    }
    assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
}

/// Whether a MOVE puts a file in place is asked once, with small files. A server that takes
/// no `Destination` with a host in it gets the path alone, for every move.
#[tokio::test]
async fn the_probe_asks_what_a_move_does() {
    let s = Server::start().await;
    let can = s.connect().await.probe();
    assert!(can.moves && !can.path_destination, "{can:?}");
    s.flags.own_paths_only.store(true, SeqCst);
    let b = s.connect().await;
    let p = b.probe();
    assert!(p.moves && p.path_destination, "{p:?}");
    let tmp = tempfile::tempdir().unwrap();
    take_log(&s);
    send(&b, "series/é #1.cbz", tmp.path(), b"new")
        .await
        .unwrap();
    assert_eq!(sent(&take_log(&s), "MOVE /mokuro-reader/series/"), 1);
    b.update_folder("series", None, Some("renamed"))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(s.lib.join("renamed/é #1.cbz")).unwrap(),
        b"new"
    );
    s.flags.own_paths_only.store(false, SeqCst);
    // A name with signs in it that an address has too is a name like any other.
    let odd = match cfg!(windows) {
        true => "renamed/1; 100%41 a+b.cbz",
        false => "renamed/Who? 1; 100%41 a+b.cbz",
    };
    let b = s.connect().await;
    take_log(&s);
    let to = new_in("renamed", odd.strip_prefix("renamed/").unwrap());
    upload(&b, to, tmp.path(), b"new").await.unwrap();
    assert_eq!(sent(&take_log(&s), "MOVE /mokuro-reader/renamed/"), 1);
    assert_eq!(std::fs::read(s.lib.join(odd)).unwrap(), b"new");

    // It does not move, does not keep `Overwrite: F`, or says it is done and is not.
    for status in [204, 401, 403, 405, 500, 501, 502] {
        answer(&s, move |m, _| (m == "MOVE").then_some(status));
        let p = WebDavBackend::connect(s.hasty()).await.unwrap().probe();
        assert!(!p.moves && p.writable && p.if_match, "{status}: {p:?}");
    }
    // It is too busy, or breaks off: that is no answer, however long.
    for status in [DROPPED, 408, 423, 429, 503, 504] {
        answer(&s, move |m, _| (m == "MOVE").then_some(status));
        let r = WebDavBackend::connect(s.hasty()).await;
        let e = r.err().unwrap_or_else(|| panic!("{status}: connected"));
        assert!(e.passes(), "{status}: {e:?}");
    }
    *s.flags.answer.lock() = None;
    s.flags.ignore_overwrite.store(true, SeqCst);
    assert!(!s.connect().await.probe().moves);
    s.flags.ignore_overwrite.store(false, SeqCst);
    assert_eq!(s.connect().await.probe(), can);
    assert!(dotfiles(&s.lib).is_empty(), "{:?}", dotfiles(&s.lib));
}

/// From the MOVE with the number `from` on, the next `count` requests of any kind fail.
fn fail_from(s: &Server, from: usize, count: usize, status: u16) {
    let (moves, left) = (AtomicUsize::new(0), AtomicUsize::new(count));
    answer(s, move |m, _| {
        let new = usize::from(m == "MOVE");
        let at = moves.fetch_add(new, SeqCst) + new;
        let fails = at >= from && left.load(SeqCst) > 0;
        left.fetch_sub(fails.into(), SeqCst);
        fails.then_some(status)
    });
}

/// `ask` until no passing failure is in its way.
async fn at_last<T>(what: &str, mut ask: impl AsyncFnMut() -> Result<T, BErr>) -> T {
    for _ in 0..30 {
        match ask().await {
            Ok(v) => return v,
            Err(e) => assert!(e.passes(), "{what}: {e:?}"),
        }
    }
    panic!("{what}: still failing");
}

/// New names with signs that a MOVE may not keep.
const SIGNED: [&str; 2] = ["Vol #1 a+b 50%.cbz", "Steins;Gate 1.cbz"];

/// Each of [`SIGNED`] is uploaded and gets its name with a MOVE.
async fn signed_names_are_moved(s: &Server, b: &WebDavBackend, tmp: &Path, what: &str) {
    for name in SIGNED {
        take_log(s);
        upload(b, new_in("series", name), tmp, what.as_bytes())
            .await
            .unwrap_or_else(|e| panic!("{what}, {name}: {e:?}"));
        let log = take_log(s);
        let staged = sent(&log, "PUT /mokuro-reader/series/.bunko-");
        assert_eq!(staged, 1, "{what}, {name}: {log:?}");
        let file = s.lib.join("series").join(name);
        assert_eq!(std::fs::read(&file).unwrap(), what.as_bytes());
        s.out_of_band(|_| std::fs::remove_file(&file).unwrap());
    }
}

/// A failure that passes says nothing about what a MOVE does on the server: neither while Bunko
/// connects, nor when a name with signs in it comes later. The library is there once the server
/// is well again, and every name is taken as before.
#[tokio::test]
async fn a_failure_that_passes_is_no_answer_about_a_move() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let can = s.connect().await.probe();
    assert!(can.moves && !can.path_destination, "{can:?}");
    for status in [DROPPED, 500, 502, 503] {
        for (from, count) in [(1, 6), (3, 5), (4, 1), (4, 8)] {
            let what = format!("{status}, {count} from MOVE {from} on");
            fail_from(&s, from, count, status);
            let b = WebDavBackend::new(s.hasty()).unwrap();
            at_last(&what, async || b.ready().await).await;
            assert_eq!(b.probe(), can, "{what}");
            for name in SIGNED {
                let to = new_in("series", name);
                at_last(&what, async || upload(&b, to, tmp.path(), b"x").await).await;
                s.out_of_band(|lib| std::fs::remove_file(lib.join("series").join(name)).unwrap());
            }
            *s.flags.answer.lock() = None;
            signed_names_are_moved(&s, &b, tmp.path(), &what).await;
        }
    }
    assert_eq!(dotfiles(&s.lib), Vec::<String>::new());
}

/// One request of the connect fails, whichever it is: the server is taken for what it is.
#[tokio::test]
async fn one_failure_does_not_change_what_the_probe_finds() {
    let s = Server::start().await;
    let can = s.connect().await.probe();
    take_log(&s);
    s.connect().await;
    // OPTIONS and the first PROPFIND tell whether the server is there at all.
    for at in 2..take_log(&s).len() {
        for status in [DROPPED, 500, 502, 503] {
            let sent = AtomicUsize::new(0);
            answer(&s, move |_, _| {
                (sent.fetch_add(1, SeqCst) == at).then_some(status)
            });
            let b = WebDavBackend::connect(s.hasty()).await;
            let b = b.unwrap_or_else(|e| panic!("{status} at {at}: {e:?}"));
            assert_eq!(b.probe(), can, "{status} at {at}");
        }
    }
}

/// A request can be done and its answer get lost. It goes again and finds its own work: a file
/// that is there already, or another version, or nothing to move. That is no answer either.
#[tokio::test]
async fn a_request_of_the_probe_that_loses_its_answer_counts() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let can = s.connect().await.probe();
    take_log(&s);
    s.connect().await;
    for lost in 3..=take_log(&s).len() {
        s.flags.lose_answer_to.store(lost, SeqCst);
        let b = WebDavBackend::connect(s.hasty()).await.unwrap();
        assert_eq!(s.flags.lose_answer_to.load(SeqCst), 0, "{lost}");
        assert_eq!(b.probe(), can, "{lost}");
    }
    for lost in 1..=6 {
        let b = WebDavBackend::connect(s.hasty()).await.unwrap();
        for name in SIGNED {
            s.flags.lose_answer_to.store(lost, SeqCst);
            let r = upload(&b, new_in("series", name), tmp.path(), b"x").await;
            r.unwrap_or_else(|e| panic!("{lost}, {name}: {e:?}"));
            assert_eq!(s.flags.lose_answer_to.load(SeqCst), 0, "{lost}");
            s.out_of_band(|lib| std::fs::remove_file(lib.join("series").join(name)).unwrap());
        }
        signed_names_are_moved(&s, &b, tmp.path(), &format!("answer {lost}")).await;
    }
}

/// Where Bunko may not write in the library folder itself, it cannot ask about the signs. A file
/// with one goes under its own name then, what the server says about it is told, and nothing
/// is remembered. A question that failed leaves nothing behind.
#[tokio::test]
async fn a_question_about_signs_that_cannot_be_asked_is_no_answer() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    let tmp = tempfile::tempdir().unwrap();
    let writes = |m: &str| matches!(m, "MKCOL" | "PUT" | "MOVE" | "DELETE");
    answer(&s, move |m, p| {
        (writes(m) && p.contains("/.bunko-probe")).then_some(403)
    });
    let b = s.connect().await;
    assert!(!b.probe().writable);
    for name in SIGNED {
        let r = upload(&b, new_in("series", name), tmp.path(), b"x").await;
        r.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        let file = s.lib.join("series").join(name);
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
        s.out_of_band(|_| std::fs::remove_file(&file).unwrap());
    }
    answer(&s, move |m, _| writes(m).then_some(403));
    let r = upload(&b, new_in("series", SIGNED[0]), tmp.path(), b"x").await;
    let e = r.unwrap_err().to_string();
    assert!(e.contains("403") && e.contains(SIGNED[0]), "{e}");
    answer(&s, |_, _| None);
    signed_names_are_moved(&s, &b, tmp.path(), "allowed later").await;

    let b = WebDavBackend::connect(s.hasty()).await.unwrap();
    answer(&s, |m, _| (m == "MOVE").then_some(503));
    let r = upload(&b, new_in("series", SIGNED[0]), tmp.path(), b"x").await;
    assert!(r.unwrap_err().passes());
    assert_eq!(dotfiles(&s.lib), Vec::<String>::new());
}

/// The questions are few, on every kind of server, and one about signs is asked once, when a
/// name with them comes.
#[tokio::test]
async fn the_probe_sends_few_requests() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    let tmp = tempfile::tempdir().unwrap();
    for decodes in [false, true] {
        s.flags.decodes_first.store(decodes, SeqCst);
        take_log(&s);
        let b = s.connect().await;
        let log = take_log(&s);
        assert!(log.len() <= 27, "{}: {log:?}", log.len());
        for (i, name) in ["#1.cbz", "#2.cbz", ";1.cbz", ";2.cbz", "3.cbz"]
            .into_iter()
            .enumerate()
        {
            upload(&b, new_in("series", name), tmp.path(), b"x")
                .await
                .unwrap();
            let log = take_log(&s);
            let asked = log.iter().filter(|l| l.contains("/.bunko-probe-")).count();
            let want = if i % 2 == 0 && i < 4 { 6 } else { 0 };
            assert_eq!(asked, want, "decodes first {decodes}, {name}: {log:?}");
        }
        s.out_of_band(|lib| {
            for e in std::fs::read_dir(lib.join("series")).unwrap().flatten() {
                if !e.file_name().to_string_lossy().starts_with("vol") {
                    std::fs::remove_file(e.path()).unwrap();
                }
            }
        });
    }
}

/// A server, or the proxy in front of it, that takes only so many requests at once: Bunko
/// waits and goes on where it was.
#[tokio::test]
async fn a_server_with_a_request_limit_is_connected() {
    let s = Server::start().await;
    s.flags.decodes_first.store(true, SeqCst);
    let can = s.connect().await.probe();
    let bucket = Mutex::new((std::time::Instant::now(), 15.0));
    answer(&s, move |_, _| {
        let mut bucket = bucket.lock();
        let (at, left) = *bucket;
        let now = std::time::Instant::now();
        let left = f64::min(left + 10.0 * (now - at).as_secs_f64(), 15.0);
        let full = left < 1.0;
        *bucket = (now, if full { left } else { left - 1.0 });
        full.then_some(503)
    });
    let b = WebDavBackend::connect(s.hasty()).await.unwrap();
    assert_eq!(b.probe(), can);
}

/// A server that cannot MOVE takes the file under its own name, on the same conditions.
#[tokio::test]
async fn a_server_that_cannot_move_still_takes_files() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    let tmp = tempfile::tempdir().unwrap();
    for ignores in [false, true] {
        if ignores {
            *s.flags.answer.lock() = None;
            s.flags.ignore_overwrite.store(true, SeqCst);
        } else {
            answer(&s, |m, _| (m == "MOVE").then_some(405));
        }
        let b = s.connect().await;
        assert!(!b.probe().moves && b.caps().cas_create && b.caps().cas_overwrite);
        take_log(&s);
        let n = send(&b, "series/new.cbz", tmp.path(), b"one")
            .await
            .unwrap();
        assert_eq!(
            upload(&b, new_in("series", "new.cbz"), tmp.path(), b"x")
                .await
                .err(),
            Some(BErr::PreconditionFailed)
        );
        let n2 = send(&b, "series/new.cbz", tmp.path(), b"two!")
            .await
            .unwrap();
        assert_ne!(n.cver, n2.cver);
        let stale = UploadTarget::Replace {
            pid: &n.pid,
            if_cver: Some(&n.cver),
        };
        assert_eq!(
            upload(&b, stale, tmp.path(), b"x").await.err(),
            Some(BErr::PreconditionFailed)
        );
        assert_eq!(read_all(&b, "series/new.cbz").await, b"two!");
        assert_eq!(sent(&take_log(&s), "MOVE"), 0);
        assert_eq!(dotfiles(&s.lib.join("series")), Vec::<String>::new());
        s.out_of_band(|lib| std::fs::remove_file(lib.join("series/new.cbz")).unwrap());
    }
}

/// The lease marker is compared and written in one request: two Bunkos never both get it.
#[tokio::test]
async fn the_lease_marker_is_one_conditional_put() {
    let s = Server::start().await;
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    *s.flags.in_place.lock() = Some(Arc::new(|_, _| true));
    take_log(&s);
    let name = bunko_remote::status::MARKER_NAME;
    // The test server takes the file and does not show it.
    let r = upload(&b, new_in("", name), tmp.path(), b"1").await;
    assert!(matches!(r, Err(BErr::Transient(_))), "{r:?}");
    let other = UploadTarget::Replace {
        pid: name,
        if_cver: Some("another version"),
    };
    for to in [new_in("", name), other] {
        let r = upload(&b, to, tmp.path(), b"2").await;
        assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{to:?}");
    }
    assert_eq!(std::fs::read(s.lib.join(name)).unwrap(), b"1");
    let log = take_log(&s);
    let puts = format!("PUT {ROOT}{name}");
    assert_eq!((sent(&log, &puts), sent(&log, "MOVE")), (3, 0), "{log:?}");
}

/// Temporary files of uploads that ended with their Bunko: never listed, and gone once they
/// are a day old by the server's clock. No other name is touched.
#[tokio::test]
async fn left_temporary_files_go_after_a_day() {
    const DAY: Duration = Duration::from_secs(24 * 3600);
    let ours = [
        "series/.bunko-0123456789abcdef-17.tmp",
        "Other/a/.bunko-fedcba9876543210-18a_b-c.tmp",
        "series/.vol 1.cbz.bunko-17.tmp",
    ];
    let others = [
        "series/.bunko-0123456789abcdef.tmp",
        "series/.bunko-0123456789ABCDEF-1.tmp",
        "series/.bunko-0123456789abcde-1.tmp",
        "series/.bunko-0123456789abcdef-a b.tmp",
        "series/.bunko-0123456789abcdef-1.tmp.cbz",
        "series/.bunko-case-0123456789abcdef.tmp",
        "series/bunko-0123456789abcdef-1.tmp",
        "series/vol1.cbz.bunko-1.tmp",
        "series/.notes.tmp",
    ];
    let folder = "series/.bunko-0123456789abcdef-19.tmp";
    // Listed at once, folder by folder, and only where something changed.
    for (depth, propagate) in [
        ("infinity", false),
        ("1", false),
        ("1", true),
        ("shallow", false),
    ] {
        let s = Server::start().await;
        s.flags.refuse_infinity.store(depth == "1", SeqCst);
        s.flags.shallow.store(depth == "shallow", SeqCst);
        s.flags.propagate.store(propagate, SeqCst);
        let what = format!("depth {depth}, propagate {propagate}");
        s.out_of_band(|lib| {
            for f in ours.iter().chain(&others) {
                std::fs::write(lib.join(f), b"half").unwrap();
            }
            std::fs::create_dir(lib.join(folder)).unwrap();
        });
        let left = |of: &[&str]| of.iter().filter(|f| s.lib.join(f).exists()).count();
        let b = s.connect().await;
        assert!(!listed(&b).await.keys().any(|p| ours.contains(&p.as_str())));
        let mut cursor = b.start_cursor().await.unwrap();
        for (ahead, stay) in [
            (Duration::ZERO, 3),
            (DAY - Duration::from_secs(60), 3),
            (DAY + Duration::from_secs(60), 0),
        ] {
            *s.flags.ahead.lock() = ahead;
            // Another start of Bunko: it looks at once, and then every hour.
            let b = s.connect().await;
            for _ in 0..2 {
                let (items, next) = page(b.changes(&cursor).await.unwrap());
                let (new, gone) = split(&items);
                assert!(!ours.iter().any(|f| new.contains(*f) || gone.contains(*f)));
                cursor = next;
            }
            assert_eq!(left(&ours), stay, "{what}, {ahead:?}");
        }
        assert_eq!(left(&others), others.len(), "{what}");
        assert!(s.lib.join(folder).is_dir(), "{what}");
    }
}

/// None goes while an upload runs, or when it is another file by now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_temporary_file_in_use_stays() {
    let s = Server::start().await;
    let left = s.lib.join("series/.bunko-0123456789abcdef-17.tmp");
    s.out_of_band(|_| std::fs::write(&left, b"half").unwrap());
    *s.flags.ahead.lock() = Duration::from_secs(25 * 3600);
    let b = s.connect().await;
    let cursor = b.start_cursor().await.unwrap();
    let (at, hold) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(())));
    let held = hold.lock();
    write_in_place(&s, {
        let (at, hold) = (at.clone(), hold.clone());
        move |_, _| {
            at.store(true, SeqCst);
            bunko_core::mem::block_in_place(|| drop(hold.lock()));
            true
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let (b, there) = (&b, &left);
    let (r, cursor) = tokio::join!(
        send(b, "series/new.cbz", tmp.path(), b"whole"),
        async move {
            while !at.load(SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (_, cursor) = page(b.changes(&cursor).await.unwrap());
            assert!(there.exists());
            drop(held);
            cursor
        }
    );
    r.unwrap();
    // The next look is not an hour away: this one could not be taken.
    page(b.changes(&cursor).await.unwrap());
    assert!(!left.exists());
    assert_eq!(
        std::fs::read(s.lib.join("series/new.cbz")).unwrap(),
        b"whole"
    );
}

/// What a broken upload could not remove goes with the next look for changes. One of another
/// Bunko stays until it is old, and so does one whose upload goes on.
#[tokio::test]
async fn what_a_broken_upload_left_goes_with_the_next_look() {
    let s = Server::start().await;
    let theirs = ".bunko-0123456789abcdef-17.tmp";
    s.out_of_band(|lib| std::fs::write(lib.join("series").join(theirs), b"half").unwrap());
    let b = s.connect().await;
    let cursor = b.start_cursor().await.unwrap();
    let tmp = tempfile::tempdir().unwrap();
    answer(&s, |m, _| (m == "DELETE").then_some(503));
    for rel in ["series/vol1.cbz", "series/new.cbz"] {
        write_in_place(&s, |_, size| size < 80_000);
        send(&b, rel, tmp.path(), &big(1, 90_000))
            .await
            .unwrap_err();
    }
    let left = || dotfiles(&s.lib.join("series"));
    assert_eq!(left().len(), 3, "{:?}", left());
    let (_, cursor) = page(b.changes(&cursor).await.unwrap());
    assert_eq!(left().len(), 3, "{:?}", left());
    *s.flags.answer.lock() = None;
    page(b.changes(&cursor).await.unwrap());
    assert_eq!(left(), [theirs]);
}

/// Everything below `dir`: the bytes of each file, `None` for a folder.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        if path.is_dir() {
            out.append(&mut tree(&path));
            out.insert(path, None);
        } else {
            let bytes = std::fs::read(&path).unwrap();
            out.insert(path, Some(bytes));
        }
    }
    out
}

/// A server can read the name in a `Destination` in another way than the one in an address.
/// A file it would not move to its name goes there in one PUT, with a condition or after a
/// look at what is there; every other file goes the usual way, and nothing else changes.
#[tokio::test]
async fn a_name_a_move_does_not_keep_is_written_in_one_put() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    s.flags.decodes_first.store(true, SeqCst);
    // No file on Windows has a `?` in its name.
    let mark = if cfg!(windows) { "" } else { "?" };
    let odd = format!("Nani{mark}");
    s.out_of_band(|lib| {
        for (dir, file) in [
            ("Nani", "v01.cbz"),
            ("Nani", "series.json"),
            (&odd, "v01.cbz"),
            ("Steins", "v01.cbz"),
            ("Steins;Gate", "Steins"),
            ("Steins;Gate", "Steins;Gate 01.cbz"),
        ] {
            std::fs::create_dir_all(lib.join(dir)).unwrap();
            std::fs::write(lib.join(dir).join(file), format!("{dir} {file}")).unwrap();
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let mut want = tree(&s.lib);
    let files = [
        (&*odd, "v01.cbz", !cfg!(windows)),
        (&odd, "v02.cbz", !cfg!(windows)),
        ("Steins;Gate", "Steins;Gate 01.cbz", true),
        ("Steins;Gate", "Steins;Gate 02.cbz", true),
        ("Steins;Gate", "extra.cbz", false),
        ("Steins", "v01.cbz", false),
        ("Steins", "#1 a+b 100%41.cbz", false),
    ];
    let (cas, plain) = (s.connect().await, without_cas(&s).await);
    for (b, name) in [(&cas, "cas"), (&plain, "no cas")] {
        for (dir, file, direct) in files {
            let what = format!("{name}, {dir}/{file}");
            let pid = format!("{dir}/{file}");
            let old = b.stat(&pid).await.unwrap();
            let to = match &old {
                Some(n) => UploadTarget::Replace {
                    pid: &pid,
                    if_cver: Some(&n.cver),
                },
                None => new_in(dir, file),
            };
            take_log(&s);
            let r = upload(b, to, tmp.path(), what.as_bytes()).await;
            let staged = format!("MOVE {ROOT}{}/.bunko-", dir.replace(';', "%3B"));
            let moves = sent(&take_log(&s), &staged.replace('?', "%3F"));
            assert_eq!(r.expect(&what).pid, pid);
            want.insert(s.lib.join(&pid), Some(what.clone().into_bytes()));
            assert_eq!(tree(&s.lib), want, "{what}");
            assert_eq!(moves, usize::from(!direct), "{what}");
        }
        // The condition holds there as well.
        for to in [
            new_in("Steins;Gate", "Steins;Gate 01.cbz"),
            UploadTarget::Replace {
                pid: "Steins;Gate/Steins;Gate 01.cbz",
                if_cver: Some("another version"),
            },
        ] {
            let r = upload(b, to, tmp.path(), b"x").await;
            assert_eq!(r.err(), Some(BErr::PreconditionFailed), "{name}");
        }
        // A name in such a folder can be one the server does keep.
        for (pid, parent, new) in [
            ("Steins;Gate/extra.cbz", "Steins;Gate", "more.cbz"),
            ("Steins;Gate/more.cbz", "series", "extra.cbz"),
            ("series/extra.cbz", "Steins;Gate", "extra.cbz"),
        ] {
            let bytes = want.remove(&s.lib.join(pid)).unwrap();
            let r = b.update(pid, Some(parent), Some(new), None).await;
            want.insert(s.lib.join(r.expect(pid).pid), bytes);
            assert_eq!(tree(&s.lib), want, "{name}, {pid}");
        }
        // No file or folder is moved or copied to a name that it does not keep.
        let refused = Some(BErr::InvalidName);
        let r = b.update("series/vol1.cbz", None, Some("a;b.cbz"), None);
        assert_eq!(r.await.err(), refused, "{name}");
        let r = b.update_folder("series", None, Some("a;b"));
        assert_eq!(r.await.err(), refused, "{name}");
        let r = b.copy("series/vol1.cbz", "series", "a;b.cbz");
        assert_eq!(r.await.err(), refused, "{name}");
        assert_eq!(tree(&s.lib), want, "{name}");
    }
}

/// What a server does with one sign says nothing about another: one that takes no control
/// character moves a volume and a series to a name with a `?` or a `;` like to any other.
#[tokio::test]
async fn a_refused_sign_does_not_stand_for_another() {
    let s = Server::start().await;
    write_in_place(&s, |_, _| true);
    answer(&s, |m, p| {
        (matches!(m, "MKCOL" | "PUT") && p.contains("%09")).then_some(400)
    });
    let b = s.connect().await;
    let tmp = tempfile::tempdir().unwrap();
    signed_names_are_moved(&s, &b, tmp.path(), "no tab").await;
    // No file on Windows has a `?` in its name.
    let signs = if cfg!(windows) { ";" } else { ";?" };
    for (sign, coded) in signs.chars().zip(["%3B", "%3F"]) {
        let (dir, file) = (format!("Is{sign}it"), format!("v{sign}1.cbz"));
        let pid = format!("{dir}/{file}");
        b.update_folder("series", None, Some(&dir)).await.unwrap();
        b.update(&format!("{dir}/vol1.cbz"), None, Some(&file), None)
            .await
            .unwrap();
        take_log(&s);
        send(&b, &pid, tmp.path(), pid.as_bytes()).await.unwrap();
        let log = take_log(&s);
        let staged = format!("MOVE {ROOT}Is{coded}it/.bunko-");
        assert_eq!(sent(&log, &staged), 1, "{log:?}");
        assert_eq!(std::fs::read(s.lib.join(&pid)).unwrap(), pid.as_bytes());
        b.update(&pid, None, Some("vol1.cbz"), None).await.unwrap();
        b.update_folder(&dir, None, Some("series")).await.unwrap();
    }
}

/// A server that reads a sign in another way does so in the path of the library folder too, and
/// a MOVE would lead out of the library. With one there Bunko tries none: a file gets its name
/// in one PUT with a condition, and what is beside the library stays as it is. A server that
/// keeps the sign renames as anywhere else.
#[tokio::test]
async fn nothing_leaves_a_library_folder_with_a_sign_in_its_path() {
    let s = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let folder = match cfg!(windows) {
        true => "Manga;/mokuro-reader",
        false => "Manga?/mokuro-reader",
    };
    let cfg = || WebDavConfig {
        folder: format!("mokuro-reader/{folder}"),
        ..s.cfg()
    };
    write_in_place(&s, |_, _| true);
    s.flags.decodes_first.store(true, SeqCst);
    for neighbour in [true, false] {
        s.out_of_band(|lib| {
            std::fs::create_dir_all(lib.join(folder).join("series")).unwrap();
            if neighbour {
                std::fs::write(lib.join("Manga"), b"theirs").unwrap();
            }
        });
        let mut want = tree(&s.lib);
        take_log(&s);
        let b = WebDavBackend::connect(cfg()).await.unwrap();
        assert!(!b.probe().moves && b.caps().cas_create && b.caps().cas_overwrite);
        assert_eq!(tree(&s.lib), want);
        for name in ["v01.cbz", "a;b.cbz"] {
            let pid = format!("series/{name}");
            for bytes in [&b"new"[..], b"replaced"] {
                send(&b, &pid, tmp.path(), bytes).await.unwrap();
                want.insert(s.lib.join(folder).join(&pid), Some(bytes.to_vec()));
                assert_eq!(tree(&s.lib), want);
            }
        }
        assert_eq!(sent(&take_log(&s), "MOVE"), 0);
        s.out_of_band(|lib| {
            std::fs::remove_dir_all(lib.join(folder)).unwrap();
            std::fs::remove_file(lib.join("Manga")).ok();
        });
    }
    s.flags.decodes_first.store(false, SeqCst);
    s.out_of_band(|lib| std::fs::create_dir_all(lib.join(folder).join("series")).unwrap());
    let b = WebDavBackend::connect(cfg()).await.unwrap();
    send(&b, "series/v01.cbz", tmp.path(), b"new")
        .await
        .unwrap();
    let to = b.update("series/v01.cbz", None, Some("a;b.cbz"), None);
    assert_eq!(to.await.unwrap().pid, "series/a;b.cbz");
    let there = s.lib.join(folder).join("series/a;b.cbz");
    assert_eq!(std::fs::read(there).unwrap(), b"new");
}

/// A tag that only loses its weak mark while the new bytes are on their way is the same
/// version still.
#[tokio::test]
async fn a_file_whose_tag_loses_its_weak_mark_is_replaced() {
    let s = Server::start().await;
    *s.flags.weak.lock() = Some(true);
    let b = s.connect().await;
    assert!(!b.caps().cas_overwrite);
    let flags = s.flags.clone();
    write_in_place(&s, move |_, _| {
        *flags.weak.lock() = Some(false);
        true
    });
    let tmp = tempfile::tempdir().unwrap();
    send(&b, "series/vol1.cbz", tmp.path(), b"new")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(s.lib.join("series/vol1.cbz")).unwrap(),
        b"new"
    );
}

/// The OCR result and the cover the next tests send.
const RESULTS: [(&str, usize); 2] = [("series/new.mokuro", 300_000), ("series/new.webp", 90_000)];

impl StoreRig {
    fn write_big_results(&self) {
        use bunko_store::{Durability, Mode, Origin};
        for ((rel, len), origin) in RESULTS.into_iter().zip([
            Origin::Ocr {
                claim: "v1".to_string(),
            },
            Origin::Thumbs,
        ]) {
            let data = big(1, len);
            self.write_bytes(rel, &data, Mode::CreateNew, origin, Durability::Deferred)
                .unwrap();
        }
    }

    fn big_results_landed(&self, what: &str) {
        assert!(
            self.store().wait_outbox_idle(Duration::from_secs(30)),
            "{what}: {:?}",
            self.store().outbox()
        );
        for (rel, len) in RESULTS {
            assert!(
                std::fs::read(self.s.lib.join(rel)).unwrap() == big(1, len),
                "{what}: {rel}"
            );
            assert!(
                bunko_store::fs::read(self.root.join(rel)).unwrap() == big(1, len),
                "{what}: {rel}"
            );
        }
        let conflicts = self.store().conflicts();
        assert!(conflicts.is_empty(), "{what}: {conflicts:?}");
        assert_eq!(dotfiles(&self.s.lib.join("series")), Vec::<String>::new());
    }
}

/// Bunko's own results come again by themselves, whole, after any break and after a new start:
/// also on a server that cannot MOVE, where a part of one has the file's own name.
#[test]
fn a_result_lands_whole_after_any_break() {
    for moves in [true, false] {
        for (i, at) in [1, 80_000, u64::MAX].into_iter().enumerate() {
            for stopped in [false, true] {
                let what = format!("moves {moves}, at {at}, stopped {stopped}");
                let mut r = StoreRig::start(7_900 + i as u64);
                r.open = None;
                let away = Arc::new(AtomicBool::new(false));
                answer(&r.s, {
                    let away = away.clone();
                    move |m, _| {
                        let cannot = (!moves && m == "MOVE").then_some(501);
                        away.load(SeqCst).then_some(DROPPED).or(cannot)
                    }
                });
                r.restart(7_910 + i as u64);
                // Each file breaks off once, and the server is away after the first if Bunko is
                // to stop.
                let broken = Mutex::new(BTreeSet::new());
                let gone = away.clone();
                write_in_place(&r.s, move |rel, size| {
                    if rel.contains("probe") || size < at.min(90_000) {
                        return true;
                    }
                    let mut broken = broken.lock();
                    let first = broken.is_empty();
                    if !broken.insert(rel.to_string()) {
                        return true;
                    }
                    gone.store(first && stopped, SeqCst);
                    false
                });
                r.write_big_results();
                if stopped {
                    r.wait("the break", || away.load(SeqCst));
                    r.open = None;
                    away.store(false, SeqCst);
                    r.restart(7_920 + i as u64);
                }
                r.big_results_landed(&what);
            }
        }
    }
}

/// On a server that cannot MOVE, a file of somebody else's under the name stays, whether it
/// is shorter than Bunko's or not.
#[test]
fn a_foreign_file_under_the_name_of_a_result_stays() {
    use bunko_store::{Durability, Mode, Origin};
    for (i, foreign) in [big(2, 50_000), big(2, 300_000), big(2, 300_001)]
        .into_iter()
        .enumerate()
    {
        let mut r = StoreRig::start(7_930 + i as u64);
        r.open = None;
        answer(&r.s, |m, _| (m == "MOVE").then_some(501));
        r.restart(7_940 + i as u64);
        let (rel, len) = RESULTS[0];
        let (file, theirs) = (r.s.lib.join(rel), foreign.clone());
        write_in_place(&r.s, move |rel, _| {
            if rel.contains("probe") {
                return true;
            }
            std::fs::write(&file, &theirs).unwrap();
            false
        });
        let ocr = Origin::Ocr {
            claim: "v1".to_string(),
        };
        let data = big(1, len);
        r.write_bytes(rel, &data, Mode::CreateNew, ocr, Durability::Deferred)
            .unwrap();
        r.wait("the conflict", || !r.store().conflicts().is_empty());
        assert!(std::fs::read(r.s.lib.join(rel)).unwrap() == foreign);
        let conflicts = r.store().conflicts();
        assert!(conflicts[0].2.contains("discarded"), "{conflicts:?}");
    }
}

/// A large result got its place, and Bunko stopped before it heard so: it knows its file by
/// the bytes and sends nothing again.
#[test]
fn a_large_result_is_known_again() {
    use bunko_store::{Durability, Mode, Origin};
    let mut r = StoreRig::start(7_950);
    let (rel, data) = ("series/new.mokuro", big(1, 5 << 20));
    let away = Arc::new(AtomicBool::new(false));
    answer(&r.s, {
        let (away, to, dav) = (away.clone(), r.s.lib.join(rel), r.s.dav.clone());
        let lib = r.s.lib.clone();
        move |m, path| {
            if m == "MOVE" && !away.swap(true, SeqCst) {
                std::fs::rename(lib.join(path.strip_prefix(ROOT).unwrap()), &to).unwrap();
                dav.propfind_cache().invalidate();
            }
            away.load(SeqCst).then_some(DROPPED)
        }
    });
    let ocr = Origin::Ocr {
        claim: "v1".to_string(),
    };
    r.write_bytes(rel, &data, Mode::CreateNew, ocr, Durability::Deferred)
        .unwrap();
    r.wait("the move", || away.load(SeqCst));
    r.open = None;
    *r.s.flags.answer.lock() = None;
    take_log(&r.s);
    r.restart(7_951);
    assert!(r.store().wait_outbox_idle(Duration::from_secs(30)));
    let log = take_log(&r.s);
    assert_eq!(sent(&log, "PUT /mokuro-reader/series/"), 0, "{log:?}");
    let conflicts = r.store().conflicts();
    assert!(conflicts.is_empty(), "{conflicts:?}");
    let file = r.root.join(rel);
    assert!(bunko_store::fs::metadata(&file).unwrap().own());
    assert!(bunko_store::fs::read(&file).unwrap() == data);
}

/// A volume that a person replaces: the old one is served, whole, until the new one is there.
#[test]
fn the_old_volume_is_served_until_the_new_one_is_whole() {
    use bunko_store::{Durability, Mode, Origin, fs};
    let r = StoreRig::start(7_960);
    let rel = "series/vol1.cbz";
    let (old, new) = (b"volume one bytes", big(3, 300_000));
    let replace = || {
        let (mode, dav) = (Mode::Replace { base: None }, Origin::Dav { user: None });
        r.write_bytes(rel, &new, mode, dav, Durability::Sync)
    };
    write_in_place(&r.s, |rel, size| rel.contains("probe") || size < 80_000);
    replace().unwrap_err();
    r.s.out_of_band(|lib| std::fs::write(lib.join("series/mark"), b"1").unwrap());
    r.store().feed().poll_now();
    r.wait("a listing", || fs::exists(r.root.join("series/mark")));
    assert_eq!(std::fs::read(r.s.lib.join(rel)).unwrap(), old);
    assert_eq!(fs::read(r.root.join(rel)).unwrap(), old);
    write_in_place(&r.s, |_, _| true);
    replace().unwrap();
    assert!(std::fs::read(r.s.lib.join(rel)).unwrap() == new);
    assert!(fs::read(r.root.join(rel)).unwrap() == new);
    // The feed brings it as Bunko's own.
    r.store().feed().poll_now();
    r.wait("the echo", || r.store().outbox().is_empty());
    assert!(r.store().conflicts().is_empty());
    assert_eq!(dotfiles(&r.s.lib.join("series")), Vec::<String>::new());
}

/// Bunko stopped in the middle of a person's upload: its next start removes what is there of
/// it under the temporary name.
#[test]
fn the_next_start_removes_the_part_of_an_interrupted_upload() {
    use bunko_store::{Durability, Mode, Origin};
    let mut r = StoreRig::start(7_970);
    for (i, (rel, mode)) in [
        ("series/new.cbz", Mode::CreateNew),
        ("series/vol1.cbz", Mode::Replace { base: None }),
    ]
    .into_iter()
    .enumerate()
    {
        r.store()
            .set_failpoint(Some(Arc::new(|at: &str| at == "UPLOADING")));
        let before = std::fs::read(r.s.lib.join(rel)).ok();
        let dav = Origin::Dav { user: None };
        r.write_bytes(rel, b"whole", mode, dav, Durability::Sync)
            .unwrap_err();
        let op = r.store().outbox().pop().unwrap();
        let file = hex::encode(&Sha256::digest(rel)[..8]);
        let tmp = r.s.lib.join(format!("series/.bunko-{file}-{}.tmp", op.id));
        r.s.out_of_band(|_| std::fs::write(&tmp, b"who").unwrap());
        r.restart(7_971 + i as u64);
        r.wait("the look at the upload", || r.store().outbox().is_empty());
        assert!(!tmp.exists(), "{rel}");
        assert_eq!(std::fs::read(r.s.lib.join(rel)).ok(), before, "{rel}");
    }
}

/// A server can remove the old file and then take its time to copy the new one into place: a
/// start of Bunko in the middle of that leaves alone what it copies from.
#[test]
fn a_start_leaves_what_the_server_still_copies_from() {
    use bunko_store::{Durability, Mode, Origin};
    for (i, (rel, mode, there)) in [
        ("series/vol1.cbz", Mode::Replace { base: None }, None),
        ("series/vol1.cbz", Mode::Replace { base: None }, Some("who")),
        ("series/new.cbz", Mode::CreateNew, Some("who")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = StoreRig::start(7_973 + 2 * i as u64);
        r.store()
            .set_failpoint(Some(Arc::new(|at: &str| at == "UPLOADING")));
        let dav = Origin::Dav { user: None };
        r.write_bytes(rel, b"whole", mode, dav, Durability::Sync)
            .unwrap_err();
        let op = r.store().outbox().pop().unwrap();
        let hash = hex::encode(&Sha256::digest(rel)[..8]);
        let tmp = r.s.lib.join(format!("series/.bunko-{hash}-{}.tmp", op.id));
        r.s.out_of_band(|lib| {
            std::fs::write(&tmp, b"whole").unwrap();
            match there {
                Some(part) => std::fs::write(lib.join(rel), part).unwrap(),
                None => std::fs::remove_file(lib.join(rel)).unwrap(),
            }
        });
        r.restart(7_974 + 2 * i as u64);
        r.wait("the look at the upload", || r.store().outbox().is_empty());
        let left = std::fs::read(&tmp).ok();
        assert_eq!(left.as_deref(), Some(&b"whole"[..]), "{rel}, {there:?}");
    }
}

/// On a server that has neither a MOVE to the name of a result nor conditions, the result
/// arrives all the same.
#[test]
fn a_result_is_stored_whatever_its_name_is() {
    use bunko_store::{Durability, Mode, Origin};
    let mut r = StoreRig::start(7_990);
    r.open = None;
    r.s.flags.decodes_first.store(true, SeqCst);
    let plain = r.rt.block_on(without_cas(&r.s));
    r.open_on(7_991, plain);
    assert!(r.store().wait_steady(Duration::from_secs(30)));
    let rel = "series/Steins;Gate 1.mokuro";
    for (i, broken) in [false, true].into_iter().enumerate() {
        let once = AtomicBool::new(broken);
        write_in_place(&r.s, move |rel, _| {
            rel.contains("probe") || !once.swap(false, SeqCst)
        });
        let data = big(i as u8, 90_000);
        let ocr = Origin::Ocr {
            claim: "v1".to_string(),
        };
        let mode = Mode::Replace { base: None };
        r.write_bytes(rel, &data, mode, ocr, Durability::Deferred)
            .unwrap();
        assert!(r.store().wait_outbox_idle(Duration::from_secs(30)));
        let there = std::fs::read(r.s.lib.join(rel)).ok();
        assert!(there == Some(data), "{:?}", r.store().outbox());
        assert!(r.store().conflicts().is_empty());
    }
    assert!(!r.s.lib.join("series/Steins").exists());
}

/// On a server without conditional requests too, a person's upload does not go over a file
/// that somebody else put there meanwhile.
#[test]
fn a_volume_that_changed_meanwhile_is_not_replaced() {
    use bunko_store::{Durability, Mode, Origin};
    let mut r = StoreRig::start(7_980);
    r.open = None;
    let plain = r.rt.block_on(without_cas(&r.s));
    r.open_on(7_981, plain);
    assert!(r.store().wait_steady(Duration::from_secs(30)));
    let file = r.s.lib.join("series/vol1.cbz");
    let at = file.clone();
    write_in_place(&r.s, move |rel, _| {
        if !rel.contains("probe") {
            std::fs::write(&at, b"theirs, and newer").unwrap();
        }
        true
    });
    let (mode, dav) = (Mode::Replace { base: None }, Origin::Dav { user: None });
    let r2 = r.write_bytes("series/vol1.cbz", b"mine", mode, dav, Durability::Sync);
    r2.unwrap_err();
    assert_eq!(std::fs::read(&file).unwrap(), b"theirs, and newer");
    assert_eq!(dotfiles(&r.s.lib.join("series")), Vec::<String>::new());
}
