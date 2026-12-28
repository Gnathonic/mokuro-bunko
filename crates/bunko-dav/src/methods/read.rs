//! OPTIONS, PROPFIND, GET and HEAD.

use std::io::{Seek, SeekFrom};
use std::sync::Arc;

use axum::body::Body;
use http::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderValue, LAST_MODIFIED,
};
use http::{Method, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::{Req, XML_BODY_LIMIT, blocking, eval_if, lookup, read_body};
use crate::conditional::{self, RangeOutcome};
use crate::paths::Target;
use crate::propfind::{self, Mode, PropCtx};
use crate::resource::{FileKind, Resource, Roots, Stat, content_type};
use crate::response::{self, DavError, DavResult, Resp};
use crate::xml::{MULTISTATUS_CLOSE, MULTISTATUS_OPEN};
use crate::{DavInfo, DavTarget, Inner, Served, paths};
use bunko_core::{Perm, Role, has_perm, reader_tree};

const ALLOW_COLLECTION: &str =
    "OPTIONS, HEAD, GET, PROPFIND, DELETE, COPY, MOVE, PROPPATCH, LOCK, UNLOCK";
const ALLOW_COLLECTION_WRITE: &str =
    "OPTIONS, HEAD, GET, PROPFIND, PUT, MKCOL, DELETE, COPY, MOVE, PROPPATCH, LOCK, UNLOCK";
const ALLOW_COLLECTION_PUT: &str =
    "OPTIONS, HEAD, GET, PROPFIND, PUT, DELETE, COPY, MOVE, PROPPATCH, LOCK, UNLOCK";
const ALLOW_FILE: &str =
    "OPTIONS, HEAD, GET, PROPFIND, PUT, DELETE, COPY, MOVE, PROPPATCH, LOCK, UNLOCK";
const ALLOW_UNMAPPED: &str = "OPTIONS, PUT, MKCOL";

/// Would a GET of this file be offloaded to nginx (spec §8.10)? Only where the file is
/// on this disk (`caps().local_paths`): nginx cannot read a remote store.
fn accel_path(inner: &Inner, req: &Req, res: &Resource) -> Option<String> {
    if !req.ctx.nginx_accel {
        return None;
    }
    match res {
        Resource::File {
            phys,
            kind: FileKind::Library,
            ..
        } if bunko_store::store_for(phys).is_none_or(|s| s.caps().local_paths) => {
            let rel = inner.roots.library_rel(phys)?;
            Some(format!("/internal-library/{}", paths::quote_path(&rel)))
        }
        _ => None,
    }
}

/// The Allow of a collection for this account (plan X9). Advisory only: `authorize()`
/// still decides every request. It exists so a client that reads Allow (the reader's
/// generic WebDAV check) does not take a writable account for a read-only one.
/// - AddFiles: `PUT, MKCOL` on every collection at or under `/mokuro-reader`.
/// - WriteProgress alone: `PUT, MKCOL` on the reader root and its own `history/**`;
///   `PUT` on library collections, where its personal corrections go (D27).
/// - Anyone else, and `/`, `/inbox`: the base list.
fn collection_allow(path: &str, role: Role) -> &'static str {
    let adds_files = has_perm(role, Perm::AddFiles);
    let writes_own = has_perm(role, Perm::WriteProgress);
    match paths::classify(path) {
        Target::ReaderRoot | Target::Progress(_) | Target::Library(_) if adds_files => {
            ALLOW_COLLECTION_WRITE
        }
        Target::ReaderRoot | Target::Progress(_) if writes_own => ALLOW_COLLECTION_WRITE,
        Target::Library(_) if writes_own => ALLOW_COLLECTION_PUT,
        _ => ALLOW_COLLECTION,
    }
}

pub(crate) async fn options(inner: &Arc<Inner>, req: &Req) -> DavResult<Resp> {
    let mut resp = response::empty(StatusCode::OK);
    response::set_header(&mut resp, "content-type", "text/html; charset=utf-8");
    response::set_header(&mut resp, "dav", "1,2");
    response::set_header(&mut resp, "ms-author-via", "DAV");
    if req.path == "*" {
        return Ok(resp);
    }
    let res = lookup(inner, &req.path, req).await?;
    match &res {
        Some(r) if r.is_collection() => {
            let allow = collection_allow(&req.path, req.ctx.role);
            response::set_header(&mut resp, "allow", allow);
        }
        Some(r) => {
            response::set_header(&mut resp, "allow", ALLOW_FILE);
            if accel_path(inner, req, r).is_none() {
                response::set_header(&mut resp, "accept-ranges", "bytes");
            }
        }
        None => {
            let parent = match paths::uri_parent(&req.path) {
                Some(p) => lookup(inner, &p, req).await?,
                None => None,
            };
            if parent.is_some_and(|p| p.is_collection()) {
                response::set_header(&mut resp, "allow", ALLOW_UNMAPPED);
            } else {
                resp = response::status_page(StatusCode::NOT_FOUND, &req.path);
            }
        }
    }
    if crate::is_dav_path(&req.path) {
        response::set_header(&mut resp, "x-mokuro-put", "verified");
    }
    Ok(resp)
}

/// Whether a single-resource PROPFIND can be rendered directly on the async worker without
/// touching `LockManager`, `DeadProps`, or large named property lists.
fn can_inline_single_propfind(mode: &Mode) -> bool {
    match mode {
        Mode::AllProp | Mode::PropName => true,
        Mode::Named(list) => {
            list.len() <= 16
                && list.iter().all(|el| {
                    el.ns.as_deref() == Some(crate::xml::DAV_NS) && el.local != "lockdiscovery"
                })
        }
    }
}

fn render_single_propfind(
    inner: &Inner,
    dctx: &crate::DavContext,
    res: &Resource,
    mode: &Mode,
) -> String {
    let ctx = PropCtx {
        caller: dctx.caller(),
        locks: Some(&inner.locks),
        dead: Some(&inner.dead),
        hidden_personal: None,
    };
    let mut out = String::with_capacity(MULTISTATUS_OPEN.len() + MULTISTATUS_CLOSE.len() + 768);
    out.push_str(MULTISTATUS_OPEN);
    propfind::write_response(&mut out, res, mode, &ctx);
    out.push_str(MULTISTATUS_CLOSE);
    out
}

pub(crate) async fn propfind(inner: &Arc<Inner>, req: &Req, body: Body) -> DavResult<Resp> {
    let depth = match req.header("depth") {
        None => None,
        Some(d) if d.eq_ignore_ascii_case("infinity") => None,
        Some("0") => Some(0),
        Some("1") => Some(1),
        Some(other) => {
            return Err(DavError::new(
                StatusCode::BAD_REQUEST,
                format!("Invalid Depth header: '{}'.", other.to_ascii_lowercase()),
            ));
        }
    };
    let res = match lookup(inner, &req.path, req).await? {
        Some(res) => res,
        None => {
            // So asks Mokuro Reader before it deletes a series, uploads into one or renames
            // into one. "Not there" would be the end of the delete, told as done, and an
            // error the end of the upload. A folder it is, then: the DELETE answers with the
            // error, and a PUT makes the folder. An account that may do neither is not told
            // that the series ever was.
            let asked = req.clone();
            let hidden = depth == Some(0)
                && has_perm(req.ctx.role, Perm::AddFiles)
                && blocking(move || super::remove::series_is_hidden(&asked, &asked.path)).await?;
            if !hidden {
                return Err(DavError::new(StatusCode::NOT_FOUND, &req.path));
            }
            Resource::Virtual {
                path: req.path.clone(),
            }
        }
    };
    eval_if(inner, req, &res)?;
    let body = read_body(body, XML_BODY_LIMIT).await?;

    // Depth: infinity, in any spelling or implied by a missing header (RFC 4918 9.1), is
    // answered from the shared cache, allprop. Walking it live per request let a burst of
    // header-less PROPFINDs each build a whole-library listing (one per request, in RAM).
    // A file (one response, whatever the depth) is still answered live: caching each
    // file would only evict the listings worth keeping.
    let norm = paths::normalize(&req.path);
    let gzip = req
        .header("accept-encoding")
        .is_some_and(|v| v.contains("gzip"));
    if depth.is_none()
        && res.is_collection()
        && !matches!(paths::classify(&norm), paths::Target::Progress(_))
    {
        if let Some(hit) = inner.cache.get(&norm).await {
            let tail = injected_tail(inner, req, &norm, &res, &hit).await?;
            return Ok(crate::cache::respond(hit, tail, gzip));
        }
        return Err(DavError::new(StatusCode::NOT_FOUND, &req.path));
    }

    let mode =
        propfind::parse_mode(&body).ok_or_else(|| DavError::status(StatusCode::BAD_REQUEST))?;
    if depth == Some(0) || !res.is_collection() {
        let xml = if can_inline_single_propfind(&mode) {
            render_single_propfind(inner, &req.ctx, &res, &mode)
        } else {
            let inner2 = inner.clone();
            let dctx = req.ctx.clone();
            blocking(move || render_single_propfind(&inner2, &dctx, &res, &mode)).await?
        };
        return Ok(response::bytes_response(
            StatusCode::MULTI_STATUS,
            "application/xml; charset=utf-8",
            xml.into_bytes(),
        ));
    }
    let inner2 = inner.clone();
    let dctx = req.ctx.clone();
    if depth == Some(1) && res.is_collection() {
        // A folder's members: built in one of the cache's bounded generation slots and
        // never cached. Identity responses up to 256 KiB stay raw without deflate +
        // reinflation; larger folders spill into the streaming compressor in the same walk.
        return inner
            .cache
            .live_respond(gzip, move |feed| {
                let ctx = PropCtx {
                    caller: dctx.caller(),
                    locks: Some(&inner2.locks),
                    dead: Some(&inner2.dead),
                    hidden_personal: None,
                };
                propfind::walk(&inner2.roots, &res, depth, &mode, &ctx, feed);
            })
            .await
            .ok_or_else(|| DavError::status(crate::SERVER_ERROR));
    }
    let xml = blocking(move || {
        let ctx = PropCtx {
            caller: dctx.caller(),
            locks: Some(&inner2.locks),
            dead: Some(&inner2.dead),
            hidden_personal: None,
        };
        let mut out = String::from(MULTISTATUS_OPEN);
        propfind::walk(&inner2.roots, &res, depth, &mode, &ctx, &mut |chunk| {
            out.push_str(chunk)
        });
        out.push_str(MULTISTATUS_CLOSE);
        out
    })
    .await?;
    Ok(response::bytes_response(
        StatusCode::MULTI_STATUS,
        "application/xml; charset=utf-8",
        xml.into_bytes(),
    ))
}

/// Append the caller's own root files (canonical order) and recursive `history/` to `out`
/// (spec §10.1 item 4), keeping canonical per-file [`Roots::lookup`] calls so mutable
/// account directories cannot combine file metadata from different membership snapshots.
fn append_progress(roots: &Roots, ctx: &PropCtx<'_>, out: &mut String) {
    for name in paths::PER_USER_FILES {
        let path = format!("/{}/{name}", paths::READER_ROOT);
        if let Some(res) = roots.lookup(&path, ctx.caller) {
            propfind::write_response(out, &res, &Mode::AllProp, ctx);
        }
    }
    let history = format!("/{}/{}", paths::READER_ROOT, reader_tree::HISTORY_DIR);
    if let Some(res) = roots.lookup(&history, ctx.caller)
        && res.is_collection()
    {
        propfind::walk(roots, &res, None, &Mode::AllProp, ctx, &mut |chunk| {
            out.push_str(chunk)
        });
    }
}

/// Append the caller's own correction overlays (D27) below `folder_rel` to `out`.
fn append_overlays(
    roots: &Roots,
    caller: reader_tree::Caller<'_>,
    folder_rel: &str,
    ctx: &PropCtx<'_>,
    out: &mut String,
) {
    for res in roots.overlays_under(caller, folder_rel) {
        propfind::write_response(out, &res, &Mode::AllProp, ctx);
    }
}

/// The caller's own tree and corrections (D27), appended to a shared `Depth: infinity`
/// listing in one blocking job and one string. Anonymous callers and no-work paths do not
/// dispatch; the cloud-root owner on a subfolder returns only the saved owner tail.
async fn injected_tail(
    inner: &Arc<Inner>,
    req: &Req,
    norm: &str,
    res: &Resource,
    hit: &crate::cache::Hit,
) -> DavResult<String> {
    let Some(caller) = req.caller() else {
        return Ok(String::new());
    };
    let want_progress = matches!(
        paths::classify(norm),
        paths::Target::Root | paths::Target::ReaderRoot
    );
    let owner_tail = caller.owns_cloud_root;
    let overlay_rel = if owner_tail {
        None
    } else {
        match res.phys() {
            Some(phys) => inner.roots.library_rel(phys),
            // `/` and `/mokuro-reader` list the whole library.
            None => Some(String::new()),
        }
    };
    if !want_progress && overlay_rel.is_none() {
        return Ok(if owner_tail {
            hit.owner_tail().to_string()
        } else {
            String::new()
        });
    }
    let inner = inner.clone();
    let dctx = req.ctx.clone();
    let mut out = blocking(move || {
        let mut out = String::new();
        let ctx = PropCtx {
            caller: dctx.caller(),
            locks: None,
            dead: None,
            hidden_personal: None,
        };
        if want_progress {
            append_progress(&inner.roots, &ctx, &mut out);
        }
        if let (Some(caller), Some(folder_rel)) = (ctx.caller, overlay_rel.as_deref()) {
            append_overlays(&inner.roots, caller, folder_rel, &ctx, &mut out);
        }
        out
    })
    .await?;
    if owner_tail {
        out.push_str(hit.owner_tail());
    }
    Ok(out)
}

/// Right-size a local GET/range `ReaderStream` buffer to `min(len, 64 KiB)` so small
/// JSON and cover reads allocate their own size instead of 64 KiB, while keeping reads
/// lazy until the body stream is polled.
fn local_stream_capacity(len: u64) -> usize {
    len.clamp(1, 64 * 1024) as usize
}

/// A GET's failed open or first read: a gone (or locally unreadable) file is a 404, a
/// file changed behind the index a 503 retry ([`DavError::from_read_io`], never 412).
fn read_error(e: std::io::Error) -> DavError {
    match bunko_store::classify(&e) {
        bunko_store::ErrorClass::NotFound | bunko_store::ErrorClass::Other => DavError::of_store(
            StatusCode::NOT_FOUND,
            "the library storage could not read this file",
            &e,
        ),
        _ => DavError::from_read_io(&e),
    }
}

pub(crate) async fn get(inner: &Arc<Inner>, req: &Req) -> DavResult<Resp> {
    let head = req.method == Method::HEAD;
    if req.content_length() != 0 {
        return Err(DavError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "The server does not handle any body content.",
        ));
    }
    if req.header("depth").is_some_and(|d| d != "0") {
        return Err(DavError::new(
            StatusCode::BAD_REQUEST,
            "Only Depth: 0 supported.",
        ));
    }
    // Local files: `lookup`, `File::open` and `fstat` in one blocking hop, not one each.
    let norm = paths::normalize(&req.path);
    match paths::classify(&norm) {
        Target::Root | Target::ReaderRoot => {
            return Err(DavError::new(
                StatusCode::FORBIDDEN,
                "Directory browsing is not enabled.",
            ));
        }
        Target::Inbox | Target::Other => {
            return Err(DavError::new(StatusCode::NOT_FOUND, &req.path));
        }
        _ => {}
    }

    enum Prepared {
        Remote(Resource),
        LocalDone(Resp),
        LocalStream {
            resp: Resp,
            file: std::fs::File,
            len: u64,
        },
    }

    let inner2 = inner.clone();
    let req2 = req.clone();
    let norm2 = norm.clone();
    let prepared = blocking(move || -> DavResult<Prepared> {
        let res = inner2
            .roots
            .lookup(&norm2, req2.caller())
            .ok_or_else(|| DavError::new(StatusCode::NOT_FOUND, &req2.path))?;
        let Resource::File { phys, kind, .. } = &res else {
            return Err(DavError::new(
                StatusCode::FORBIDDEN,
                "Directory browsing is not enabled.",
            ));
        };
        if bunko_store::mount::is_remote(phys) {
            return Ok(Prepared::Remote(res));
        }
        let info = DavInfo {
            target: match kind {
                FileKind::Library => DavTarget::Library,
                FileKind::Progress => DavTarget::Progress,
                FileKind::Personal => DavTarget::Personal,
            },
            rel: crate::analytics::dav_target_of(&req2.path).1,
            depth: None,
        };
        let annotate = |resp: &mut Resp, served: Option<Served>| {
            resp.extensions_mut().insert(info.clone());
            if let Some(served) = served {
                resp.extensions_mut().insert(served);
            }
        };
        // Open first and fstat the opened handle: validators match the exact inode sent.
        #[allow(clippy::disallowed_methods)]
        let mut std_file = std::fs::File::open(phys).map_err(read_error)?;
        let stat = Stat::from_meta(&bunko_store::Meta::Std(std_file.metadata()?));
        let res = match res {
            Resource::File {
                path, phys, kind, ..
            } => Resource::File {
                path,
                phys,
                stat,
                kind,
            },
            other => other,
        };
        let etag = stat.file_etag();
        let last_modified = stat.mtime_int();
        if let Err(e) = eval_if(&inner2, &req2, &res) {
            if e.status == StatusCode::NOT_MODIFIED {
                let mut resp = response::empty(StatusCode::NOT_MODIFIED);
                response::set_header(&mut resp, "etag", &format!("\"{etag}\""));
                response::set_header(&mut resp, "last-modified", &stat.last_modified_http());
                annotate(
                    &mut resp,
                    Some(Served {
                        size: stat.size,
                        len: 0,
                        accel: false,
                    }),
                );
                return Ok(Prepared::LocalDone(resp));
            }
            return Err(e);
        }
        let name = paths::file_name(res.phys().unwrap_or(std::path::Path::new("")));
        let mut resp = Response::new(Body::empty());
        let headers = resp.headers_mut();
        headers.insert(
            LAST_MODIFIED,
            HeaderValue::from_str(&stat.last_modified_http())
                .map_err(|_| DavError::status(crate::SERVER_ERROR))?,
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type(&name)));
        headers.insert(
            ETAG,
            HeaderValue::from_str(&format!("\"{etag}\""))
                .map_err(|_| DavError::status(crate::SERVER_ERROR))?,
        );
        if let Some(accel) = accel_path(&inner2, &req2, &res) {
            let honoured = req2
                .header("if-range")
                .is_none_or(|cond| conditional::if_range_holds(cond, &etag, last_modified));
            let len = match req2.header("range") {
                Some(value) if stat.size > 0 && !head && honoured => {
                    match conditional::parse_range(value, stat.size) {
                        Ok(RangeOutcome::Partial { start, end }) => end - start + 1,
                        Ok(RangeOutcome::Full) => stat.size,
                        Err(e) => {
                            let mut r = DavError::new(StatusCode::RANGE_NOT_SATISFIABLE, "")
                                .into_response();
                            response::set_header(&mut r, "content-range", &e.context);
                            annotate(&mut r, None);
                            return Ok(Prepared::LocalDone(r));
                        }
                    }
                }
                _ if head => 0,
                _ => stat.size,
            };
            let headers = resp.headers_mut();
            headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
            response::set_header(&mut resp, "x-accel-redirect", &accel);
            annotate(
                &mut resp,
                Some(Served {
                    size: stat.size,
                    len,
                    accel: true,
                }),
            );
            return Ok(Prepared::LocalDone(resp));
        }
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        let size = stat.size;
        let mut range = RangeOutcome::Full;
        if let Some(value) = req2.header("range")
            && size > 0
        {
            let honoured = match req2.header("if-range") {
                Some(cond) => conditional::if_range_holds(cond, &etag, last_modified),
                None => true,
            };
            if honoured {
                range = match conditional::parse_range(value, size) {
                    Ok(r) => r,
                    Err(e) => {
                        let mut r =
                            DavError::new(StatusCode::RANGE_NOT_SATISFIABLE, "").into_response();
                        response::set_header(&mut r, "content-range", &e.context);
                        annotate(&mut r, None);
                        return Ok(Prepared::LocalDone(r));
                    }
                };
            }
        }
        let (start, len) = match range {
            RangeOutcome::Full => (0, size),
            RangeOutcome::Partial { start, end } => {
                *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
                let v = format!("bytes {start}-{end}/{size}");
                resp.headers_mut().insert(
                    CONTENT_RANGE,
                    HeaderValue::from_str(&v).map_err(|_| DavError::status(crate::SERVER_ERROR))?,
                );
                (start, end - start + 1)
            }
        };
        resp.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from(len));
        annotate(
            &mut resp,
            Some(Served {
                size,
                len: if head { 0 } else { len },
                accel: false,
            }),
        );
        if head || len == 0 {
            return Ok(Prepared::LocalDone(resp));
        }
        if start > 0 {
            std_file.seek(SeekFrom::Start(start))?;
        }
        Ok(Prepared::LocalStream {
            resp,
            file: std_file,
            len,
        })
    })
    .await??;

    let res = match prepared {
        Prepared::LocalDone(resp) => return Ok(resp),
        Prepared::LocalStream {
            mut resp,
            file,
            len,
        } => {
            let file = tokio::fs::File::from_std(file);
            let stream = ReaderStream::with_capacity(file.take(len), local_stream_capacity(len));
            *resp.body_mut() = Body::from_stream(stream);
            return Ok(resp);
        }
        Prepared::Remote(res) => res,
    };
    let Resource::File { phys, kind, .. } = &res else {
        return Err(DavError::new(
            StatusCode::FORBIDDEN,
            "Directory browsing is not enabled.",
        ));
    };
    // What the path resolved to (a correction layer's name alone does not say whether
    // it is the caller's overlay or a library primary), for the request accounting.
    let info = DavInfo {
        target: match kind {
            FileKind::Library => DavTarget::Library,
            FileKind::Progress => DavTarget::Progress,
            FileKind::Personal => DavTarget::Personal,
        },
        rel: crate::analytics::dav_target_of(&req.path).1,
        depth: None,
    };
    let annotate = |resp: &mut Resp, served: Option<Served>| {
        resp.extensions_mut().insert(info.clone());
        if let Some(served) = served {
            resp.extensions_mut().insert(served);
        }
    };
    // Open first and describe what was opened: the validators match the bytes sent even
    // if an upload renames a new file into place meanwhile.
    // A remote store's file has no local handle: its body streams from the store (spool
    // or pinned ranged reads, spec §10), memory flat, with the same validators.
    let file = bunko_store::afs::File::open(phys)
        .await
        .map_err(read_error)?;
    let stat = Stat::from_meta(&file.metadata().await?);
    let res = match res {
        Resource::File {
            path, phys, kind, ..
        } => Resource::File {
            path,
            phys,
            stat,
            kind,
        },
        other => other,
    };
    let etag = stat.file_etag();
    let last_modified = stat.mtime_int();
    if let Err(e) = eval_if(inner, req, &res) {
        if e.status == StatusCode::NOT_MODIFIED {
            // RFC 9110 15.4.5: a 304 carries the validators (0.5.2 sent none).
            let mut resp = response::empty(StatusCode::NOT_MODIFIED);
            response::set_header(&mut resp, "etag", &format!("\"{etag}\""));
            response::set_header(&mut resp, "last-modified", &stat.last_modified_http());
            let served = Served {
                size: stat.size,
                len: 0,
                accel: false,
            };
            annotate(&mut resp, Some(served));
            return Ok(resp);
        }
        return Err(e);
    }
    let name = paths::file_name(res.phys().unwrap_or(std::path::Path::new("")));
    let mut resp = Response::new(Body::empty());
    let headers = resp.headers_mut();
    headers.insert(
        LAST_MODIFIED,
        HeaderValue::from_str(&stat.last_modified_http())
            .map_err(|_| DavError::status(crate::SERVER_ERROR))?,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type(&name)));
    headers.insert(
        ETAG,
        HeaderValue::from_str(&format!("\"{etag}\""))
            .map_err(|_| DavError::status(crate::SERVER_ERROR))?,
    );

    if let Some(accel) = accel_path(inner, req, &res) {
        // What nginx will send: the range it honours (an `If-Range` that no longer
        // holds gets the whole file), else the whole file. A range past the end is
        // answered 416 here, as without offload: nginx would send no body, and the
        // accounting must not count one.
        let honoured = req
            .header("if-range")
            .is_none_or(|cond| conditional::if_range_holds(cond, &etag, last_modified));
        let len = match req.header("range") {
            Some(value) if stat.size > 0 && !head && honoured => {
                match conditional::parse_range(value, stat.size) {
                    Ok(RangeOutcome::Partial { start, end }) => end - start + 1,
                    Ok(RangeOutcome::Full) => stat.size,
                    Err(e) => {
                        let mut r =
                            DavError::new(StatusCode::RANGE_NOT_SATISFIABLE, "").into_response();
                        response::set_header(&mut r, "content-range", &e.context);
                        annotate(&mut r, None);
                        return Ok(r);
                    }
                }
            }
            _ if head => 0,
            _ => stat.size,
        };
        // nginx serves the bytes (and any Range); Content-Length 0 keeps the upstream
        // connection reusable.
        let headers = resp.headers_mut();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
        response::set_header(&mut resp, "x-accel-redirect", &accel);
        let served = Served {
            size: stat.size,
            len,
            accel: true,
        };
        annotate(&mut resp, Some(served));
        return Ok(resp);
    }
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));

    let size = stat.size;
    let mut range = RangeOutcome::Full;
    if let Some(value) = req.header("range")
        && size > 0
    {
        let honoured = match req.header("if-range") {
            Some(cond) => conditional::if_range_holds(cond, &etag, last_modified),
            None => true,
        };
        if honoured {
            range = match conditional::parse_range(value, size) {
                Ok(r) => r,
                Err(e) => {
                    let mut r =
                        DavError::new(StatusCode::RANGE_NOT_SATISFIABLE, "").into_response();
                    response::set_header(&mut r, "content-range", &e.context);
                    annotate(&mut r, None);
                    return Ok(r);
                }
            };
        }
    }
    let (start, len) = match range {
        RangeOutcome::Full => (0, size),
        RangeOutcome::Partial { start, end } => {
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            let v = format!("bytes {start}-{end}/{size}");
            resp.headers_mut().insert(
                CONTENT_RANGE,
                HeaderValue::from_str(&v).map_err(|_| DavError::status(crate::SERVER_ERROR))?,
            );
            (start, end - start + 1)
        }
    };
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    annotate(
        &mut resp,
        Some(Served {
            size,
            len: if head { 0 } else { len },
            accel: false,
        }),
    );
    if head {
        return Ok(resp);
    }
    match file {
        bunko_store::afs::File::Tokio(mut file) => {
            if len > 0 {
                if start > 0 {
                    file.seek(SeekFrom::Start(start)).await?;
                }
                let stream =
                    ReaderStream::with_capacity(file.take(len), local_stream_capacity(len));
                *resp.body_mut() = Body::from_stream(stream);
            }
        }
        remote => {
            use futures_util::StreamExt;
            let mut stream = remote.into_stream(start, len);
            // A remote file over the blob cache streams from ranged reads, the first of
            // them only once the body is polled: make it before the headers go out, so a
            // file changed behind the index answers 503 (as a small one does at open)
            // instead of a 200 whose body breaks off. Only this chunk (at most
            // `STREAM_CHUNK`) is held; a change DURING the transfer still ends the body.
            let first = match stream.next().await {
                Some(Ok(chunk)) => Some(chunk),
                Some(Err(e)) => return Err(read_error(e)),
                None => None,
            };
            let head = futures_util::stream::iter(first.map(Ok::<_, std::io::Error>));
            *resp.body_mut() = Body::from_stream(head.chain(stream));
        }
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use futures_util::StreamExt;
    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
    use tokio_util::io::ReaderStream;

    use super::{local_stream_capacity, read_error};

    /// A file that cannot be read is answered 404 with a fixed text; the store's own
    /// message, or the operating system's, is the cause.
    #[test]
    fn a_failed_read_answers_with_a_fixed_text() {
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::Other] {
            let own = "the store's own words (E42)";
            let e = read_error(io::Error::new(kind, own));
            assert_eq!(e.status.as_u16(), 404);
            assert_eq!(e.context, "the library storage could not read this file");
            assert_eq!(e.cause.as_deref(), Some(own));
        }
        let gone = || io::Error::from_raw_os_error(2);
        let e = read_error(gone());
        assert_eq!(e.status.as_u16(), 404);
        assert_eq!(e.context, "the library storage could not read this file");
        assert_eq!(e.cause, Some(gone().to_string()));
    }

    /// Fault-injecting `AsyncRead` for S9: counts polls, optionally fails on the first
    /// read, or yields short chunks / early EOF.
    struct FaultReader {
        data: Vec<u8>,
        pos: usize,
        max_chunk: usize,
        fail_first: bool,
        polls: Arc<AtomicUsize>,
    }

    impl AsyncRead for FaultReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let n = self.polls.fetch_add(1, Ordering::SeqCst);
            if self.fail_first && n == 0 {
                return Poll::Ready(Err(io::Error::other("injected read error")));
            }
            let avail = self.data.len().saturating_sub(self.pos);
            let take = avail.min(self.max_chunk).min(buf.remaining());
            if take > 0 {
                buf.put_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
            }
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn local_stream_capacity_preserves_lazy_first_read_error_and_short_reads() {
        assert_eq!(local_stream_capacity(1), 1);
        assert_eq!(local_stream_capacity(1024), 1024);
        assert_eq!(local_stream_capacity(65_536), 65_536);
        assert_eq!(local_stream_capacity(65_537), 65_536);

        for len in [1u64, 65_536, 65_537] {
            // 1. First-read failure: zero reads before polling, error yielded on first poll.
            let polls = Arc::new(AtomicUsize::new(0));
            let reader = FaultReader {
                data: vec![b'x'; len as usize],
                pos: 0,
                max_chunk: usize::MAX,
                fail_first: true,
                polls: Arc::clone(&polls),
            };
            let mut stream =
                ReaderStream::with_capacity(reader.take(len), local_stream_capacity(len));
            assert_eq!(polls.load(Ordering::SeqCst), 0, "no read before poll");
            let first = stream.next().await.expect("first item");
            assert!(first.is_err(), "len={len} must yield stream error");
            assert_eq!(polls.load(Ordering::SeqCst), 1);

            // 2. Short EOF before `len`: matches 64 KiB stream outcome identically.
            let short_data: Vec<u8> = (0..(len as usize / 2)).map(|i| (i % 251) as u8).collect();
            let run = |cap: usize| {
                let data = short_data.clone();
                async move {
                    let reader = FaultReader {
                        data,
                        pos: 0,
                        max_chunk: 13,
                        fail_first: false,
                        polls: Arc::new(AtomicUsize::new(0)),
                    };
                    let mut stream = ReaderStream::with_capacity(reader.take(len), cap);
                    let mut out = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        out.extend_from_slice(&chunk.unwrap());
                    }
                    out
                }
            };
            assert_eq!(
                run(local_stream_capacity(len)).await,
                run(64 * 1024).await,
                "short EOF outcome mismatch at len={len}"
            );

            // 3. Full data with short chunked reads: exact bytes reassembled.
            let full_data: Vec<u8> = (0..len as usize).map(|i| (i % 251) as u8).collect();
            let polls = Arc::new(AtomicUsize::new(0));
            let reader = FaultReader {
                data: full_data.clone(),
                pos: 0,
                max_chunk: 4093,
                fail_first: false,
                polls: Arc::clone(&polls),
            };
            let mut stream =
                ReaderStream::with_capacity(reader.take(len), local_stream_capacity(len));
            assert_eq!(polls.load(Ordering::SeqCst), 0);
            let mut got = Vec::new();
            while let Some(chunk) = stream.next().await {
                got.extend_from_slice(&chunk.unwrap());
            }
            assert_eq!(got, full_data, "full short-read mismatch at len={len}");
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn single_propfind_renderer_matches_propfind_walk() {
        use super::{
            MULTISTATUS_CLOSE, MULTISTATUS_OPEN, PropCtx, propfind, render_single_propfind,
        };
        use crate::propfind::Mode;

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("storage");
        std::fs::create_dir_all(base.join("library/series")).unwrap();
        std::fs::write(base.join("library/series/vol1.cbz"), b"archive-bytes").unwrap();
        let dav =
            crate::Dav::new(&bunko_core::StorageLayout::new(&base), Default::default()).unwrap();
        let inner = &dav.inner;

        let file_res = inner
            .roots
            .lookup("/mokuro-reader/series/vol1.cbz", None)
            .unwrap();
        let key = propfind::resource_key(&file_res, Some("admin"));
        inner
            .locks
            .acquire(
                &key,
                &file_res.href(),
                crate::locks::Scope::Exclusive,
                false,
                String::new(),
                crate::locks::parse_timeout(Some("Infinite")),
                "admin",
            )
            .ok()
            .expect("acquire infinite lock");
        let dead_elem = crate::xml::parse(br#"<x:note xmlns:x="urn:test">hello</x:note>"#).unwrap();
        assert!(
            inner
                .dead
                .set(&key, Some("urn:test"), "note", Some(dead_elem))
        );

        let dctx =
            crate::DavContext::user("admin", bunko_core::Role::Admin, Arc::new(crate::NoHooks));
        let folder_res = inner
            .roots
            .lookup("/mokuro-reader/series", dctx.caller())
            .unwrap();
        let virtual_root = inner.roots.lookup("/", dctx.caller()).unwrap();
        let virtual_reader = inner.roots.lookup("/mokuro-reader", dctx.caller()).unwrap();

        let named_mode = propfind::parse_mode(
            br#"<D:propfind xmlns:D="DAV:" xmlns:x="urn:test"><D:prop><D:resourcetype/><D:getetag/><D:lockdiscovery/><x:note/><x:missing/></D:prop></D:propfind>"#,
        )
        .unwrap();
        let modes = [Mode::AllProp, Mode::PropName, named_mode];

        let now_sec = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
        };
        for (label, res) in [
            ("file", &file_res),
            ("folder", &folder_res),
            ("virtual_root", &virtual_root),
            ("virtual_reader", &virtual_reader),
        ] {
            for mode in &modes {
                let mut attempts = 0usize;
                loop {
                    let t0 = now_sec();
                    let got = render_single_propfind(inner, &dctx, res, mode);
                    let ctx = PropCtx {
                        caller: dctx.caller(),
                        locks: Some(&inner.locks),
                        dead: Some(&inner.dead),
                        hidden_personal: None,
                    };
                    let mut want = String::from(MULTISTATUS_OPEN);
                    propfind::walk(&inner.roots, res, Some(0), mode, &ctx, &mut |chunk| {
                        want.push_str(chunk)
                    });
                    want.push_str(MULTISTATUS_CLOSE);
                    let t1 = now_sec();
                    if t0 == t1 {
                        assert_eq!(got, want, "{label} {mode:?}");
                        break;
                    }
                    attempts += 1;
                    assert!(
                        attempts < 5,
                        "{label} {mode:?}: wall-clock second rolled over on every retry"
                    );
                }
            }
        }
    }
}
