//! OPTIONS, PROPFIND, GET and HEAD.

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use axum::body::Body;
use http::header::{
    ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    HeaderValue, LAST_MODIFIED, VARY,
};
use http::{Method, Response, StatusCode};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use super::{Req, XML_BODY_LIMIT, blocking, eval_if, lookup, read_body};
use crate::conditional::{self, RangeOutcome};
use crate::paths::Target;
use crate::propfind::{self, Mode, PropCtx};
use crate::resource::{FileKind, Resource, Stat, content_type};
use crate::response::{self, DavError, DavResult, Resp};
use crate::xml::{MULTISTATUS_CLOSE, MULTISTATUS_OPEN};
use crate::{DavInfo, DavTarget, Inner, Served, paths};
use bunko_core::{Perm, Role, has_perm};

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

pub(crate) async fn propfind(inner: &Arc<Inner>, req: &Req, body: Body) -> DavResult<Resp> {
    let raw_depth = req.header("depth");
    let depth = match raw_depth {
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
    let norm = paths::normalize(&req.path);
    let gzip = req
        .header("accept-encoding")
        .is_some_and(|v| v.contains("gzip"));

    // Depth: 1 on a non-virtual collection: combine `lookup` + `walk` into ONE blocking
    // hop, and avoid the ~320 KiB SyncDeflate + inflate roundtrip for normal-sized folders
    // (<= 256 KiB of XML); huge folders still spill into `cache.live()`.
    if depth == Some(1)
        && !matches!(
            paths::classify(&norm),
            Target::Root | Target::ReaderRoot | Target::Inbox | Target::Other
        )
    {
        let body = read_body(body, XML_BODY_LIMIT).await?;
        let mode =
            propfind::parse_mode(&body).ok_or_else(|| DavError::status(StatusCode::BAD_REQUEST))?;
        let inner2 = inner.clone();
        let req2 = req.clone();
        let norm2 = norm.clone();
        enum Depth1 {
            NotFound,
            IfErr(DavError),
            InlineFile(Vec<u8>),
            InlineCollection {
                bytes: Vec<u8>,
                raw_len: u64,
                gzip: bool,
            },
            Large(Resource),
        }
        const INLINE_CAP: usize = 256 * 1024;
        let mode2 = mode.clone();
        let out = blocking(move || -> Depth1 {
            let verified = req2.path_case_verified && paths::normalize(&req2.path) == norm2;
            let Some(res) = inner2.roots.lookup_checked(&norm2, req2.caller(), verified) else {
                return Depth1::NotFound;
            };
            if let Err(e) = eval_if(&inner2, &req2, &res) {
                return Depth1::IfErr(e);
            }
            let ctx = PropCtx {
                caller: req2.caller(),
                locks: Some(&inner2.locks),
                dead: Some(&inner2.dead),
                hidden_personal: None,
            };
            if !res.is_collection() {
                let mut xml = String::with_capacity(512);
                xml.push_str(MULTISTATUS_OPEN);
                propfind::write_response(&mut xml, &res, &mode2, &ctx);
                xml.push_str(MULTISTATUS_CLOSE);
                return Depth1::InlineFile(xml.into_bytes());
            }
            let mut xml = String::with_capacity(4 * 1024);
            xml.push_str(MULTISTATUS_OPEN);
            let mut overflow = false;
            propfind::walk(&inner2.roots, &res, Some(1), &mode2, &ctx, &mut |chunk| {
                if !overflow {
                    if xml.len() + chunk.len() > INLINE_CAP {
                        overflow = true;
                        xml = String::new();
                    } else {
                        xml.push_str(chunk);
                    }
                }
            });
            if overflow {
                return Depth1::Large(res);
            }
            xml.push_str(MULTISTATUS_CLOSE);
            let raw_len = xml.len() as u64;
            if gzip {
                let mut enc =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                if enc.write_all(xml.as_bytes()).is_ok()
                    && let Ok(gz) = enc.finish()
                {
                    return Depth1::InlineCollection {
                        bytes: gz,
                        raw_len,
                        gzip: true,
                    };
                }
            }
            Depth1::InlineCollection {
                bytes: xml.into_bytes(),
                raw_len,
                gzip: false,
            }
        })
        .await?;
        match out {
            Depth1::NotFound => return Err(DavError::new(StatusCode::NOT_FOUND, &req.path)),
            Depth1::IfErr(e) => return Err(e),
            Depth1::InlineFile(bytes) => {
                return Ok(response::bytes_response(
                    StatusCode::MULTI_STATUS,
                    "application/xml; charset=utf-8",
                    bytes,
                ));
            }
            Depth1::InlineCollection {
                bytes,
                raw_len,
                gzip: is_gz,
            } => {
                let mut resp = response::bytes_response(
                    StatusCode::MULTI_STATUS,
                    "application/xml; charset=utf-8",
                    bytes,
                );
                if is_gz {
                    resp.headers_mut()
                        .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                }
                resp.headers_mut()
                    .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
                resp.extensions_mut().insert(crate::ListingInfo {
                    raw_len,
                    gzip: is_gz,
                });
                return Ok(resp);
            }
            Depth1::Large(res) => {
                let inner2 = inner.clone();
                let dctx = req.ctx.clone();
                let hit = inner
                    .cache
                    .live(move |feed| {
                        let ctx = PropCtx {
                            caller: dctx.caller(),
                            locks: Some(&inner2.locks),
                            dead: Some(&inner2.dead),
                            hidden_personal: None,
                        };
                        propfind::walk(&inner2.roots, &res, depth, &mode, &ctx, feed);
                    })
                    .await
                    .ok_or_else(|| DavError::status(crate::SERVER_ERROR))?;
                return Ok(crate::cache::respond(hit, "", gzip));
            }
        }
    }

    let res = lookup(inner, &req.path, req)
        .await?
        .ok_or_else(|| DavError::new(StatusCode::NOT_FOUND, &req.path))?;
    eval_if(inner, req, &res)?;
    let body = read_body(body, XML_BODY_LIMIT).await?;

    // Depth: infinity, in any spelling or implied by a missing header (RFC 4918 9.1), is
    // answered from the shared cache, allprop. Walking it live per request let a burst of
    // header-less PROPFINDs each build a whole-library listing (one per request, in RAM).
    // A file (one response, whatever the depth) is still answered live: caching each
    // file would only evict the listings worth keeping.
    if depth.is_none()
        && res.is_collection()
        && !matches!(paths::classify(&norm), paths::Target::Progress(_))
    {
        if let Some(hit) = inner.cache.get(&norm).await {
            let tail = injected_tail(inner, req, &norm, &res, &hit).await?;
            return Ok(crate::cache::respond(hit, &tail, gzip));
        }
        return Err(DavError::new(StatusCode::NOT_FOUND, &req.path));
    }

    let mode =
        propfind::parse_mode(&body).ok_or_else(|| DavError::status(StatusCode::BAD_REQUEST))?;
    // Depth: 0 (or any file): zero I/O, render directly on the async task without a
    // blocking hop or a 64 KiB buffer.
    if depth == Some(0) || !res.is_collection() {
        let ctx = PropCtx {
            caller: req.caller(),
            locks: Some(&inner.locks),
            dead: Some(&inner.dead),
            hidden_personal: None,
        };
        let mut xml = String::with_capacity(512);
        xml.push_str(MULTISTATUS_OPEN);
        propfind::write_response(&mut xml, &res, &mode, &ctx);
        xml.push_str(MULTISTATUS_CLOSE);
        return Ok(response::bytes_response(
            StatusCode::MULTI_STATUS,
            "application/xml; charset=utf-8",
            xml.into_bytes(),
        ));
    }
    let inner2 = inner.clone();
    let dctx = req.ctx.clone();
    if depth == Some(1) && res.is_collection() {
        // A virtual root's Depth: 1 members: generated compressed in one of the cache's
        // bounded generation slots and streamed out.
        let hit = inner
            .cache
            .live(move |feed| {
                let ctx = PropCtx {
                    caller: dctx.caller(),
                    locks: Some(&inner2.locks),
                    dead: Some(&inner2.dead),
                    hidden_personal: None,
                };
                propfind::walk(&inner2.roots, &res, depth, &mode, &ctx, feed);
            })
            .await
            .ok_or_else(|| DavError::status(crate::SERVER_ERROR))?;
        return Ok(crate::cache::respond(hit, "", gzip));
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

/// Combined per-user progress + personal-overlay tail appended to a cached Depth: infinity
/// listing in at most ONE blocking hop (zero blocking hops when anonymous, or when the
/// cloud-root owner queries a subfolder).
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
    let need_progress = matches!(
        paths::classify(norm),
        paths::Target::Root | paths::Target::ReaderRoot
    );
    if caller.owns_cloud_root {
        let owner_tail = hit.owner_tail();
        if !need_progress {
            return Ok(owner_tail.to_string());
        }
        let owner_tail = owner_tail.to_string();
        let inner = inner.clone();
        let dctx = req.ctx.clone();
        return blocking(move || {
            let mut out = String::new();
            let ctx = PropCtx {
                caller: dctx.caller(),
                locks: None,
                dead: None,
                hidden_personal: None,
            };
            if let Some(c) = ctx.caller {
                write_progress_root(&inner.roots, c, &ctx, &mut out);
            }
            out.push_str(&owner_tail);
            out
        })
        .await;
    }
    let folder_rel = match res.phys() {
        Some(phys) => inner.roots.library_rel(phys),
        // `/` and `/mokuro-reader` list the whole library.
        None => Some(String::new()),
    };
    if !need_progress && folder_rel.is_none() {
        return Ok(String::new());
    }
    let inner = inner.clone();
    let dctx = req.ctx.clone();
    blocking(move || {
        let mut out = String::new();
        let ctx = PropCtx {
            caller: dctx.caller(),
            locks: None,
            dead: None,
            hidden_personal: None,
        };
        if let Some(c) = ctx.caller {
            if need_progress {
                write_progress_root(&inner.roots, c, &ctx, &mut out);
            }
            if let Some(rel) = folder_rel {
                for overlay in inner.roots.overlays_under(c, &rel) {
                    propfind::write_response(&mut out, &overlay, &Mode::AllProp, &ctx);
                }
            }
        }
        out
    })
    .await
}

fn write_progress_root(
    roots: &crate::resource::Roots,
    caller: crate::Caller<'_>,
    ctx: &PropCtx<'_>,
    out: &mut String,
) {
    let (files, history) = roots.progress_root_resources(caller);
    for res in &files {
        propfind::write_response(out, res, &Mode::AllProp, ctx);
    }
    if let Some(hist) = history {
        propfind::walk(roots, &hist, None, &Mode::AllProp, ctx, &mut |chunk| {
            out.push_str(chunk)
        });
    }
}

/// A GET's failed open or first read: a gone (or locally unreadable) file is a 404, a
/// file changed behind the index a 503 retry ([`DavError::from_read_io`], never 412).
fn read_error(e: std::io::Error) -> DavError {
    match bunko_store::classify(&e) {
        bunko_store::ErrorClass::NotFound | bunko_store::ErrorClass::Other => {
            DavError::new(StatusCode::NOT_FOUND, e.to_string())
        }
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
    // Fast path for local files: combine `lookup` + `std::fs::File::open` + `fstat`
    // (and inline read for small GETs <= 64 KiB) into ONE single blocking hop instead of
    // 4-5 sequential `spawn_blocking` roundtrips.
    const SMALL_FILE_INLINE: u64 = 64 * 1024;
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
        let verified = req2.path_case_verified && paths::normalize(&req2.path) == norm2;
        let res = inner2
            .roots
            .lookup_checked(&norm2, req2.caller(), verified)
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
        if len <= SMALL_FILE_INLINE {
            let mut buf = vec![0u8; len as usize];
            let mut read = 0usize;
            while read < buf.len() {
                match std_file.read(&mut buf[read..]) {
                    Ok(0) => break,
                    Ok(n) => read += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(read_error(e)),
                }
            }
            buf.truncate(read);
            *resp.body_mut() = Body::from(buf);
            return Ok(Prepared::LocalDone(resp));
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
            let stream = ReaderStream::with_capacity(file.take(len), 64 * 1024);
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
            if start > 0 {
                file.seek(SeekFrom::Start(start)).await?;
            }
            let stream = ReaderStream::with_capacity(file.take(len), 64 * 1024);
            *resp.body_mut() = Body::from_stream(stream);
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
