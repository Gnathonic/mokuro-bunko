//! Method dispatch and what the methods share.

pub(crate) mod lock;
pub(crate) mod put;
pub(crate) mod read;
mod remove;
pub(crate) mod write;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Limited};

use crate::conditional::{self, IfHeader};
use crate::hooks::AuditEvent;
use crate::propfind::resource_key;
use crate::resource::{FileKind, Resource};
use crate::response::{self, DavError, DavResult, Resp};
use crate::{Caller, DavContext, DavInfo, DavTarget, Inner, paths};

/// Request bodies DAV parses as XML are read whole up to this size.
pub(crate) const XML_BODY_LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Req {
    pub method: Method,
    /// The request path, percent-decoded (not normalised), in the listed spelling.
    pub path: String,
    /// `path` as the client spelled it, when that was otherwise.
    pub sent: Option<String>,
    pub headers: HeaderMap,
    pub uri: Uri,
    pub ctx: DavContext,
    pub if_header: Option<IfHeader>,
    /// What it keeps while it waits for its write locks ([`write::answer`]).
    pub turn: Arc<parking_lot::Mutex<write::Turn>>,
}

impl Req {
    pub fn username(&self) -> Option<&str> {
        self.ctx.username.as_deref()
    }

    /// Who per-user paths resolve for.
    pub fn caller(&self) -> Option<Caller<'_>> {
        self.ctx.caller()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        crate::header_str(&self.headers, name)
    }

    /// `Content-Length` as WSGI saw it (absent or unparsable = 0).
    pub fn content_length(&self) -> u64 {
        self.header("content-length")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    }

    pub fn if_tokens(&self) -> &[String] {
        self.if_header
            .as_ref()
            .map(|h| h.tokens.as_slice())
            .unwrap_or(&[])
    }
}

/// Answer one DAV request, with a [`DavInfo`] on every response (the server's request
/// accounting reads it, design analytics.md §4.2). A method that resolved the path
/// itself may have set a finer one ([`read::get`]); it is kept. Every request notes
/// [`bunko_store::Activity::Bridge`] on the library's store.
pub(crate) async fn dispatch(inner: Arc<Inner>, req: Request<Body>, ctx: DavContext) -> Resp {
    // A reader is using the library through the bridge: a cloud library's change feed
    // polls at its active cadence for a while (0.8 design §5.3). A shared read of the
    // mount table and an atomic store.
    bunko_store::note_activity(&inner.roots.library, bunko_store::Activity::Bridge);
    let info = request_info(&req);
    let mut resp = dispatch_method(inner, req, ctx).await;
    if resp.extensions().get::<DavInfo>().is_none() {
        resp.extensions_mut().insert(info);
    }
    resp
}

/// What the request addresses, from its path alone (no I/O).
fn request_info(req: &Request<Body>) -> DavInfo {
    let Some(path) = paths::decode_request_path(req.uri().path()) else {
        return DavInfo {
            target: DavTarget::Other,
            rel: None,
            depth: None,
        };
    };
    let (target, rel) = crate::analytics::dav_target_of(&path);
    let depth = (req.method().as_str() == "PROPFIND")
        .then(|| crate::analytics::propfind_depth(crate::header_str(req.headers(), "depth")))
        .flatten();
    DavInfo { target, rel, depth }
}

async fn dispatch_method(inner: Arc<Inner>, req: Request<Body>, ctx: DavContext) -> Resp {
    let (mut parts, body) = req.into_parts();
    let Some(path) = paths::decode_request_path(parts.uri.path()) else {
        return response::status_page(
            StatusCode::BAD_REQUEST,
            "The request path is not valid UTF-8.",
        );
    };
    let if_header = IfHeader::parse(&parts.headers);
    let r = Req {
        method: parts.method,
        path,
        sent: parts
            .extensions
            .remove::<crate::path_case::AsSent>()
            .map(|sent| sent.0),
        headers: parts.headers,
        uri: parts.uri,
        ctx,
        if_header,
        turn: Arc::default(),
    };
    if let Some(resp) = refusal(&inner, &r).await {
        return resp;
    }
    let result = match r.method.as_str() {
        "OPTIONS" => read::options(&inner, &r).await,
        "PROPFIND" => read::propfind(&inner, &r, body).await,
        "GET" | "HEAD" => read::get(&inner, &r).await,
        "PUT" => return put::put(&inner, &r, body).await,
        "DELETE" | "MKCOL" | "COPY" | "MOVE" => write::answer(&inner, &r).await,
        "LOCK" => lock::lock(&inner, &r, body).await,
        "UNLOCK" => lock::unlock(&inner, &r).await,
        "PROPPATCH" => lock::proppatch(&inner, &r, body).await,
        _ => {
            // 0.5.2 sent no `Allow` (spec 14.11); listing what the path accepts is harmless.
            let mut resp = response::status_page(StatusCode::METHOD_NOT_ALLOWED, "");
            response::set_header(
                &mut resp,
                "allow",
                "OPTIONS, HEAD, GET, PROPFIND, PUT, DELETE, COPY, MOVE, MKCOL, PROPPATCH, LOCK, UNLOCK",
            );
            return resp;
        }
    };
    match result {
        Ok(resp) => {
            if resp.status().is_server_error() {
                log_server_error(&r, resp.status().as_u16(), "");
            }
            resp
        }
        Err(e) => {
            if e.status.is_server_error() || e.cause.is_some() {
                log_server_error(&r, e.status.as_u16(), &e.log_text());
            }
            e.into_response_for(r.ctx.role)
        }
    }
}

/// The refusals that come before any method.
async fn refusal(inner: &Arc<Inner>, r: &Req) -> Option<Resp> {
    if let Some(resp) = per_user_spelled_otherwise(inner, r).await {
        return Some(resp);
    }
    if let Some(resp) = frozen_refusal(inner, r).await {
        return Some(resp);
    }
    name_refusal(inner, r).await
}

/// A 5xx answer is the server's (or the library storage's) failure, so it is logged:
/// the method, the path and the cause (store and provider errors carry no
/// credentials; the request's own headers are never logged). So is any other answer to
/// an error of the library storage, whose own message only an admin's answer has. A 503 is a wait
/// the client is told to sit out and a 4xx an answer to it (WARN); anything else is a
/// fault (ERROR).
pub(crate) fn log_server_error(req: &Req, status: u16, cause: &str) {
    let user = req.username().unwrap_or("-");
    let cause = if cause.is_empty() {
        "(no detail)"
    } else {
        cause
    };
    if status < 500 || status == 503 {
        tracing::warn!(
            "[WEBDAV] {} {} answered {status} (user {user}): {cause}",
            req.method,
            req.path
        );
    } else {
        tracing::error!(
            "[WEBDAV] {} {} failed with {status} (user {user}): {cause}",
            req.method,
            req.path
        );
    }
}

/// Run filesystem work off the async workers.
/// WebDAV work on the blocking pool. It answers a client, so a remote store treats it
/// as interactive: a provider pause fails fast with a retry-after error (503) instead
/// of holding the request (spec §3.1).
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> DavResult<T> {
    bunko_core::mem::spawn_blocking(move || bunko_store::interactive(f))
        .await
        .map_err(|_| DavError::new(crate::SERVER_ERROR, "internal error"))
}

/// Read a (small) request body whole.
pub(crate) async fn read_body(body: Body, limit: usize) -> DavResult<Bytes> {
    match Limited::new(body, limit).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => Err(DavError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body too large",
        )),
        Err(_) => Err(DavError::new(
            StatusCode::BAD_REQUEST,
            "could not read the request body",
        )),
    }
}

/// Resolve `path` for the requesting account. Blocking work, off the async workers,
/// except virtual roots (`/` and `/mokuro-reader`) and unmapped targets which need no I/O.
pub(crate) async fn lookup(
    inner: &Arc<Inner>,
    path: &str,
    req: &Req,
) -> DavResult<Option<Resource>> {
    let norm = paths::normalize(path);
    match paths::classify(&norm) {
        paths::Target::Root | paths::Target::ReaderRoot => {
            return Ok(Some(Resource::Virtual { path: norm }));
        }
        paths::Target::Inbox | paths::Target::Other => return Ok(None),
        _ => {}
    }
    let inner = inner.clone();
    let ctx = req.ctx.clone();
    blocking(move || inner.roots.lookup(&norm, ctx.caller())).await
}

/// [`lookup`] of what is to go ([`crate::resource::Roots::lookup_entry`]).
pub(crate) async fn lookup_entry(
    inner: &Arc<Inner>,
    path: &str,
    req: &Req,
) -> DavResult<Option<Resource>> {
    let (inner, ctx, path) = (inner.clone(), req.ctx.clone(), path.to_string());
    blocking(move || inner.roots.lookup_entry(&path, ctx.caller())).await
}

/// A write auth admitted only as the caller's own correction
/// ([`DavContext::personal_only`]) must find one where it writes: refused (409) when
/// the path now resolves to anything else.
pub(crate) fn personal_grant_holds(req: &Req, kind: Option<FileKind>) -> DavResult<()> {
    if req.ctx.personal_only && kind != Some(FileKind::Personal) {
        return Err(folder_changed());
    }
    Ok(())
}

pub(crate) fn folder_changed() -> DavError {
    DavError::new(
        StatusCode::CONFLICT,
        "The folder changed while this request was checked; try again.",
    )
}

/// A write auth admitted by a series owner rule ([`DavContext::ownership_recheck`]) is
/// decided again where it lands: refused (403, the fresh refusal) when it no longer
/// would be, or 503 with `Retry-After` when that cannot be decided now. Blocking.
pub(crate) fn ownership_holds(req: &Req) -> DavResult<()> {
    match &req.ctx.ownership_recheck {
        Some(recheck) => recheck().map_err(|refusal| match refusal.retry_after {
            Some(secs) => DavError {
                retry_after: Some(secs),
                ..DavError::new(StatusCode::SERVICE_UNAVAILABLE, refusal.message)
            },
            None => DavError::new(StatusCode::FORBIDDEN, refusal.message),
        }),
        None => Ok(()),
    }
}

/// HTTP conditionals and the DAV `If:` header against an existing resource (WsgiDAV
/// `_evaluate_if_headers`).
pub(crate) fn eval_if(inner: &Inner, req: &Req, res: &Resource) -> DavResult<()> {
    let etag = res.etag();
    conditional::evaluate_http(
        &req.headers,
        &req.method,
        etag.as_deref(),
        res.last_modified(),
    )?;
    if let Some(ifh) = &req.if_header {
        let key = resource_key(res, req.username());
        let tokens = inner.locks.indirect_tokens(&key, req.ctx.principal());
        if !ifh.test(res.path(), etag.as_deref(), &tokens) {
            return Err(DavError::new(
                StatusCode::PRECONDITION_FAILED,
                "'If' header condition failed.",
            ));
        }
    }
    Ok(())
}

/// May this request modify `key` given the DAV locks (WsgiDAV `_check_write_permission`)?
pub(crate) fn check_dav_locks(
    inner: &Inner,
    req: &Req,
    key: &str,
    infinite: bool,
) -> DavResult<()> {
    inner
        .locks
        .check_write(key, infinite, req.if_tokens(), req.ctx.principal())
        .map_err(DavError::locked_by)
}

/// `/` or `/mokuro-reader` (any trailing-slash form): never moved, copied, deleted,
/// locked or PROPPATCHed (spec 14.3 FIX).
pub(crate) fn is_virtual_root(path: &str) -> bool {
    matches!(
        paths::classify(path),
        paths::Target::Root | paths::Target::ReaderRoot
    )
}

/// The audit target of a file (0.5.2 `MokuroFileResource._audit`).
pub(crate) fn file_audit_target(inner: &Inner, vpath: &str, phys: &Path) -> (&'static str, String) {
    if let Some(rel) = inner.roots.library_rel(phys) {
        return ("library", format!("/{}/{rel}", paths::READER_ROOT));
    }
    let norm = paths::normalize(vpath);
    let ty = if is_progress_path(&norm) {
        "progress"
    } else {
        "webdav"
    };
    (ty, norm)
}

/// The audit target of a personal correction (D27): the account's own file, at the
/// path it asked for, whether it is an overlay or the cloud-root owner's physical file.
pub(crate) fn personal_audit_target(vpath: &str) -> (&'static str, String) {
    ("personal", paths::normalize(vpath))
}

/// The audit target of a file of `kind`.
pub(crate) fn audit_target_of(
    inner: &Inner,
    kind: Option<FileKind>,
    vpath: &str,
    phys: &Path,
) -> (&'static str, String) {
    match kind {
        Some(FileKind::Personal) => personal_audit_target(vpath),
        _ => file_audit_target(inner, vpath, phys),
    }
}

/// A path of the caller's own tree (root files, `history/**`).
pub(crate) fn is_progress_path(vpath: &str) -> bool {
    matches!(paths::classify(vpath), paths::Target::Progress(_))
}

/// The audit target of a folder (0.5.2 `MokuroFolderResource._audit`).
pub(crate) fn folder_audit_target(
    inner: &Inner,
    vpath: &str,
    phys: Option<&Path>,
) -> (&'static str, String) {
    match phys
        .and_then(|p| inner.roots.library_rel(p))
        .filter(|r| !r.is_empty())
    {
        Some(rel) => ("library_folder", format!("/{}/{rel}", paths::READER_ROOT)),
        None if is_progress_path(vpath) => ("progress", paths::normalize(vpath)),
        None => ("webdav_folder", paths::normalize(vpath)),
    }
}

pub(crate) fn audit(
    req: &Req,
    action: &'static str,
    target: (&'static str, String),
    details: Option<serde_json::Value>,
) {
    req.ctx.hooks.audit(AuditEvent {
        action,
        actor: req.ctx.username.clone(),
        target_type: target.0,
        target_path: target.1,
        details,
    });
}

/// Audit a 423 from the per-path write locks and build the error.
pub(crate) fn write_lock_conflict(
    req: &Req,
    target: (&'static str, String),
    operation: &str,
    destination: Option<&str>,
) -> DavError {
    let mut details = serde_json::json!({ "operation": operation });
    if let Some(d) = destination {
        details["destination"] = serde_json::Value::String(d.to_string());
    }
    audit(req, "lock_conflict", target, Some(details));
    DavError::new(
        StatusCode::LOCKED,
        "Resource is locked by another write operation",
    )
}

/// The cloud-root owner's per-user entries carry their canonical names in the cloud
/// folder (`history/`, `goals.json`), shared with a reader that reads it directly. While
/// that folder lists the name only in another spelling (`History/`, `Goals.json`, from
/// 0.7 or a cloud app), that entry is the name: Bunko never writes the canonical
/// spelling beside it. A write there (or a COPY/MOVE onto it) is refused with 409 until
/// it is renamed (doctor names it). Reads find nothing there. Every other account's
/// tree is `users/<u>/` and never meets this.
async fn per_user_spelled_otherwise(inner: &Arc<Inner>, r: &Req) -> Option<Resp> {
    if !matches!(
        r.method.as_str(),
        "PUT" | "DELETE" | "MKCOL" | "COPY" | "MOVE" | "PROPPATCH" | "LOCK"
    ) {
        return None;
    }
    let caller = r.caller()?;
    if !caller.owns_cloud_root {
        return None;
    }
    let mut targets = vec![r.path.clone()];
    if matches!(r.method.as_str(), "COPY" | "MOVE")
        && let Ok(dest) = write::destination_path(r)
    {
        targets.push(dest);
    }
    let names: Vec<&'static str> = targets
        .iter()
        .filter_map(|p| match paths::classify(p) {
            paths::Target::Progress(rel) => bunko_core::reader_tree::canonical_per_user_rel(&rel),
            _ => None,
        })
        .filter_map(|rel| {
            let first = rel.split('/').next().unwrap_or("").to_string();
            bunko_core::reader_tree::PER_USER_FILES
                .iter()
                .chain(bunko_core::reader_tree::PER_USER_DIRS.iter())
                .find(|n| **n == first)
                .copied()
        })
        .collect();
    if names.is_empty() {
        return None;
    }
    let library = inner.roots.library.clone();
    let listed = blocking(move || -> Option<(String, String)> {
        let entries: Vec<String> = bunko_store::fs::read_dir(&library)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.iter().find_map(|canonical| {
            if entries.iter().any(|n| n == canonical) {
                return None;
            }
            entries
                .iter()
                .find(|n| crate::fold_name(n) == crate::fold_name(canonical))
                .map(|n| (n.clone(), canonical.to_string()))
        })
    })
    .await
    .ok()
    .flatten()?;
    let (listed, canonical) = listed;
    Some(response::status_page(
        StatusCode::CONFLICT,
        &format!(
            "The cloud folder holds {listed:?} where your {canonical:?} belongs, and Bunko \
             keeps one spelling per name: rename it to {canonical:?} (doctor and the \
             startup log name it), then try again."
        ),
    ))
}

/// The freeze (design 0.8 D5, [`bunko_core::fold_groups`]): a folder that lists two or
/// more spellings of one name (only a case-sensitive store can, made outside Bunko or
/// by a release before 0.5.3) holds a case-variant group, and until an admin merges it
/// no write touches it. A PUT, DELETE, MKCOL, COPY, MOVE, PROPPATCH or LOCK whose
/// target, COPY or MOVE source, or destination is a member of a group (the reachable
/// winner included), a file rule 2 gives or would give to an archive of one (or below
/// a member folder), answers 409 naming the group; so does a DELETE, COPY or MOVE of a
/// folder that holds one, or a COPY or MOVE onto such a folder. Reads still reach the
/// winner. Decided once, here, from the folder listings: the same on every host, for
/// every method.
async fn frozen_refusal(inner: &Arc<Inner>, r: &Req) -> Option<Resp> {
    let method = r.method.as_str();
    if !matches!(
        method,
        "PUT" | "DELETE" | "MKCOL" | "COPY" | "MOVE" | "PROPPATCH" | "LOCK"
    ) {
        return None;
    }
    let whole = matches!(method, "DELETE" | "COPY" | "MOVE");
    let mut targets: Vec<String> = Vec::new();
    if let paths::Target::Library(rel) = paths::classify(&r.path) {
        targets.push(rel);
    }
    if matches!(method, "COPY" | "MOVE")
        && let Ok(dest) = write::destination_path(r)
        && let paths::Target::Library(rel) = paths::classify(&dest)
    {
        targets.push(rel);
    }
    if targets.is_empty() {
        return None;
    }
    let library = inner.roots.library.clone();
    let roots = inner.roots.clone();
    let refusal = blocking(move || -> Option<String> {
        for rel in targets {
            // The marker file is there for no request: only its folder can be frozen.
            let (rel, whole) = match rel.trim_end_matches('/') {
                r if bunko_core::names::is_marker_name(paths::uri_name(r)) => {
                    let folder = r.rsplit_once('/').map_or("", |(folder, _)| folder);
                    (folder.to_string(), false)
                }
                _ => (rel, whole),
            };
            // As spelled (`.` segments stay in their folder, `..` is held), and where
            // the handler will write: the physical path the request resolves to
            // (symlinks followed, `\` a separator on Windows), library-relative.
            if let Some(frozen) = crate::path_case::frozen(&library, &rel) {
                return Some(frozen.describe());
            }
            let Some(resolved_rel) = roots
                .library_member(&library, &rel)
                .and_then(|phys| roots.library_rel(&phys))
            else {
                continue;
            };
            if resolved_rel != rel
                && let Some(frozen) = crate::path_case::frozen(&library, &resolved_rel)
            {
                return Some(frozen.describe());
            }
            if whole
                && crate::path_case::reachable_as_spelled(&library, &resolved_rel, true)
                && let Some((dir, group)) =
                    crate::path_case::frozen_inside(&library.join(&resolved_rel))
            {
                let folder = paths::relative_posix(&dir, &library).unwrap_or_default();
                return Some(bunko_core::fold_groups::Frozen::Group { folder, group }.describe());
            }
        }
        None
    })
    .await
    .ok()
    .flatten()?;
    Some(response::status_page(StatusCode::CONFLICT, &refusal))
}

/// The one name refusal of sidecar names rule 2, stateless hygiene: a PUT, MKCOL,
/// PROPPATCH or LOCK of a NEW name, or a COPY or MOVE onto one, whose volume-file suffix
/// only its fold shows ([`bunko_core::names::hides_suffix`]: `V.cb\u{200B}z`,
/// `V.mo\u{212A}uro`, `V.cbz\u{200B}`) answers 409 for every account (a PUT's verdict
/// `unsupported-name`). Such a name is one entry with `V.cbz` or `V.mokuro` on every
/// host and in rule 2, but a reader that does not fold (Mokuro Reader 1.10.0 matches
/// `.cbz` on the lowercase) would miss the volume file entirely, so Bunko creates none.
///
/// Not a listing question: the name alone decides, except that a name already listed in
/// some spelling one with it (in the library folder, or in the caller's own overlay
/// folder for a correction) is never refused: the write lands on that entry
/// ([`crate::path_case`] maps it onto the listed spelling), and no second spelling is
/// made. A MOVE's own source in that folder does not count: it leaves. Reads, DELETE
/// and a MOVE away are never refused: they are how such a name is cleared up.
async fn name_refusal(inner: &Arc<Inner>, r: &Req) -> Option<Resp> {
    let target = match r.method.as_str() {
        "PUT" | "MKCOL" | "PROPPATCH" | "LOCK" => r.path.clone(),
        "COPY" | "MOVE" => write::destination_path(r).ok()?,
        _ => return None,
    };
    let paths::Target::Library(rel) = paths::classify(&target) else {
        return None;
    };
    let rel = rel.trim_end_matches('/').to_string();
    let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
    if !bunko_core::names::hides_suffix(name) {
        return None;
    }
    let (dir, name) = (dir.trim_matches('/').to_string(), name.to_string());
    // A MOVE's source: it leaves the folder, so it is no listed spelling of the name.
    let source = match paths::classify(&r.path) {
        paths::Target::Library(src) if r.method == "MOVE" => Some(src),
        _ => None,
    };
    let caller = r
        .caller()
        .filter(|c| !c.owns_cloud_root)
        .map(|c| c.username.to_string());
    let roots = inner.roots.clone();
    let quoted = format!("{name:?}");
    let listed = blocking(move || -> bool {
        let library = roots.library.clone();
        let resolve = |dir: &str| crate::path_case::resolve_existing(&library, dir, true);
        let resolved = resolve(&dir);
        let source_here = source.as_deref().and_then(|src| {
            let src = src.trim_end_matches('/');
            let (src_dir, src_name) = src.rsplit_once('/').unwrap_or(("", src));
            (resolve(src_dir.trim_matches('/')) == resolved).then(|| src_name.to_string())
        });
        let folded = crate::fold_name(&name);
        let one_with = |entries: Vec<String>| {
            entries
                .iter()
                .filter(|n| Some(n.as_str()) != source_here.as_deref())
                .any(|n| crate::fold_name(n) == folded)
        };
        let parent = if resolved.is_empty() {
            Some(library.clone())
        } else {
            roots.library_member(&library, &resolved)
        };
        if parent.is_some_and(|parent| one_with(entry_names(&parent))) {
            return true;
        }
        // A correction is the caller's own overlay file (D27).
        caller.is_some_and(|username| {
            crate::personal::personal_name(&name).is_some()
                && crate::personal::overlay_path(&library, &roots.users, &username, &resolved)
                    .is_some_and(|overlay| one_with(entry_names(&overlay)))
        })
    })
    .await
    .unwrap_or(false);
    if listed {
        return None;
    }
    let detail = format!(
        "{quoted} ends in a volume file suffix (.cbz, .mokuro, .mokuro.gz, .webp, \
         .nocover) only once its invisible or compatibility characters are folded away: \
         readers that do not fold names would never see it as a volume file, so Bunko \
         creates no such name. Choose another name."
    );
    if r.method == "PUT" && crate::put_gives_verdict(&r.path) {
        return Some(put::failure_response(&crate::upload::Rejection::new(
            409,
            "unsupported-name",
            detail,
            false,
        )));
    }
    Some(response::status_page(StatusCode::CONFLICT, &detail))
}

/// Every entry name of the folder `dir`, files and folders (staging files left out).
/// Blocking.
fn entry_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = bunko_store::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !paths::is_staging_name(n))
        .collect()
}

/// 0.5.2 `_forget_ocr_records`.
pub(crate) fn forget_ocr_records(req: &Req, rel: Option<&str>, archive_too: bool) {
    use bunko_core::sidecar_names::{Suffix, suffix_of};
    let Some(rel) = rel else { return };
    match suffix_of(rel) {
        Some(Suffix::Cbz) if archive_too => req.ctx.hooks.forget_ocr_sidecars_of_volume(rel),
        Some(Suffix::Mokuro | Suffix::MokuroGz) => req.ctx.hooks.forget_ocr_sidecar(rel),
        _ => {}
    }
}

/// 0.5.2 `_remember_primary_uuid`: tell the server a volume's primary sidecar is leaving.
pub(crate) fn primary_leaving(inner: &Inner, req: &Req, phys: &Path) {
    let Some(rel) = inner.roots.library_rel(phys) else {
        return;
    };
    let name = paths::file_name(phys);
    if crate::sidecars::primary_sidecar_stem(&name).is_none() {
        return;
    }
    // The primary of a listed archive (rule 2 over the folder's listing: `v.mokuro` is
    // `V.CBZ`'s), never a constructed archive name opened on the host.
    let Some(dir) = phys.parent() else { return };
    let Ok(entries) = bunko_store::fs::read_dir(dir) else {
        return;
    };
    let names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let folder = bunko_core::sidecar_names::Folder::new(&names);
    if let Some(archive) = names
        .iter()
        .filter(|n| bunko_core::sidecar_names::cbz_stem(n).is_some())
        .find(|archive| folder.primary_of(archive) == Some(name.as_str()))
    {
        let cbz = dir.join(archive);
        req.ctx.hooks.primary_sidecar_leaving(&rel, phys, &cbz);
    }
}

pub(crate) fn is_cbz(path: &Path) -> bool {
    bunko_core::sidecar_names::cbz_stem(&paths::file_name(path)).is_some()
}

/// What a committed write changed, reported once the operation is done (0.5.2
/// `UploadMiddleware` ran these after the DAV answer; order: removals, then arrivals).
#[derive(Default)]
pub(crate) struct Effects {
    pub removed: Vec<PathBuf>,
    pub arrived: Vec<PathBuf>,
    /// Virtual paths whose listings changed (PROPFIND cache).
    pub listings: Vec<String>,
    /// Physical library paths that changed.
    pub changed: Vec<PathBuf>,
    /// Library archives and folders that were deleted or moved away, and are forgotten by
    /// these names.
    pub deleted: Vec<String>,
    /// The files whose removal the storage said yes to. It can still list them
    /// ([`bunko_store::fs::is_going`]).
    pub went: HashSet<PathBuf>,
}

impl Effects {
    pub fn note_removed(&mut self, inner: &Inner, phys: &Path) {
        if inner.roots.library_rel(phys).is_some() {
            self.removed.push(phys.to_path_buf());
        }
    }

    pub fn note_arrived(&mut self, inner: &Inner, phys: &Path) {
        if is_cbz(phys) && inner.roots.library_rel(phys).is_some() {
            self.arrived.push(phys.to_path_buf());
        }
    }

    /// A write changed `vpath`. The caller's own tree is in no shared listing and is no
    /// library change, so a progress or history write evicts nothing (a reader saving
    /// its goals used to drop the whole-library `Depth: infinity` listing).
    pub fn touch(&mut self, vpath: &str, phys: Option<&Path>) {
        if is_progress_path(vpath) {
            return;
        }
        self.listings.push(paths::normalize(vpath));
        if let Some(p) = phys {
            self.changed.push(p.to_path_buf());
        }
    }

    /// A personal correction changed. An overlay is in no shared listing; the cloud-root
    /// owner's physical file is, hidden, in the owner's part of the cached listings
    /// (which therefore go). Neither is a library change.
    pub fn touch_personal(&mut self, inner: &Inner, vpath: &str, phys: &Path) {
        if inner.roots.library_rel(phys).is_some() {
            self.listings.push(paths::normalize(vpath));
        }
    }

    /// What was deleted so far is forgotten by every other spelling, too. Before something
    /// is moved to its name, else when the request is done ([`Self::fire`]).
    pub fn forget_deleted(&mut self, req: &Req) {
        let deleted = std::mem::take(&mut self.deleted);
        if !deleted.is_empty() {
            req.ctx.hooks.forget_other_spellings(&deleted);
        }
    }

    /// Fire the hooks (blocking context) and drop the affected cached listings.
    pub fn fire(mut self, inner: &Inner, req: &Req) {
        self.forget_deleted(req);
        if !self.listings.is_empty() {
            inner.cache.invalidate_paths(&self.listings);
        }
        if !self.removed.is_empty() {
            req.ctx.hooks.archives_removed(&self.removed);
        }
        for cbz in &self.arrived {
            req.ctx.hooks.archive_arrived(cbz);
        }
        let changed: Vec<PathBuf> = self
            .changed
            .into_iter()
            .filter(|p| inner.roots.library_rel(p).is_some())
            .collect();
        if !changed.is_empty() {
            req.ctx.hooks.library_changed(&changed);
        }
    }
}
