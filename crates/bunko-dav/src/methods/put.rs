//! PUT: staged, verified, atomically published, answered with a verdict (spec §8.3.4,
//! §8.8, §9).

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use http::{Response, StatusCode};
use http_body_util::BodyExt;

/// Longest silence tolerated in the middle of an upload body.
const BODY_STALL: std::time::Duration = std::time::Duration::from_secs(120);

use super::{
    Effects, Req, audit, audit_target_of, check_dav_locks, eval_if, forget_ocr_records, is_cbz,
    lookup, write_lock_conflict,
};
use crate::personal::{self, LayerRefusal, MAX_LAYER_BYTES};
use crate::propfind::resource_key;
use crate::resource::{FileKind, Resource, Stat};
use crate::response::{self, DavError, Resp};
use crate::upload::{self, Rejection, Staging, Stored};
use crate::{Inner, paths};
use bunko_core::Role;
use bunko_core::reader_tree::{self, HistoryShape};
use bunko_core::sidecar_names::{LayerClass, Suffix, layer_class, split_layer, suffix_of};

enum PutError {
    /// The writer's own verdict (truncated, corrupted-in-transit, archive-*, disk-full,
    /// server-error).
    Rejected(Rejection),
    /// A protocol answer (405, 409, 412, 423, ...).
    Dav(DavError),
}

impl From<DavError> for PutError {
    fn from(e: DavError) -> Self {
        PutError::Dav(e)
    }
}

impl From<Rejection> for PutError {
    fn from(r: Rejection) -> Self {
        PutError::Rejected(r)
    }
}

pub(crate) async fn put(inner: &Arc<Inner>, req: &Req, body: Body) -> Resp {
    let verdict = crate::put_gives_verdict(&req.path);
    let result = put_inner(inner, req, body).await;
    match &result {
        Err(PutError::Rejected(rej)) if rej.status >= 500 || rej.cause.is_some() => {
            super::log_server_error(req, rej.status, &rej.log_text())
        }
        Err(PutError::Dav(e)) if e.status.is_server_error() || e.cause.is_some() => {
            super::log_server_error(req, e.status.as_u16(), &e.log_text())
        }
        _ => {}
    }
    let role = req.ctx.role;
    let mut resp = match result {
        Ok(resp) => resp,
        Err(PutError::Rejected(rej)) if verdict => failure_response_for(rej, role),
        Err(PutError::Rejected(rej)) => {
            let (rej, own) = rej.said_to(role);
            let mut resp = response::status_page(
                StatusCode::from_u16(rej.status).unwrap_or(crate::SERVER_ERROR),
                &rej.detail,
            );
            set_retry_after(&mut resp, rej.retry_after);
            if own {
                response::set_no_store(&mut resp);
            }
            resp
        }
        Err(PutError::Dav(e)) if verdict => {
            let (status, reason, detail, retry) = upload::failure_for_status(e.status.as_u16());
            let rej = Rejection {
                status,
                reason,
                detail,
                retry,
                retry_after: e.retry_after,
                cause: e.cause,
            };
            failure_response_for(rej, role)
        }
        Err(PutError::Dav(e)) => e.into_response_for(role),
    };
    if suffix_of(&req.path) == Some(Suffix::Cbz) {
        response::set_header(&mut resp, "x-mokuro-put", "verified");
    }
    resp
}

/// [`failure_response`] as `role` reads it ([`Rejection::said_to`]).
fn failure_response_for(rej: Rejection, role: Role) -> Resp {
    let (rej, own) = rej.said_to(role);
    let mut resp = failure_response(&rej);
    if own {
        response::set_no_store(&mut resp);
    }
    resp
}

pub(crate) fn failure_response(rej: &Rejection) -> Resp {
    let body = upload::failure_json(rej.reason, &rej.detail, rej.retry).into_bytes();
    let len = body.len();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::from_u16(rej.status).unwrap_or(crate::SERVER_ERROR);
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from(len));
    set_retry_after(&mut resp, rej.retry_after);
    resp
}

fn set_retry_after(resp: &mut Resp, secs: Option<u64>) {
    if let Some(secs) = secs {
        resp.headers_mut()
            .insert(http::header::RETRY_AFTER, HeaderValue::from(secs));
    }
}

/// See [`crate::put_refusal_verdict`].
pub(crate) fn refusal_verdict(path: &str, mut resp: Resp) -> Resp {
    let cbz = suffix_of(path) == Some(Suffix::Cbz);
    if crate::put_gives_verdict(path) && !resp.status().is_success() {
        let (status, reason, mut detail, retry) =
            upload::failure_for_status(resp.status().as_u16());
        if let (403 | 507, Some(why)) = (status, resp.extensions().get::<crate::RefusalDetail>()) {
            detail = why.0.to_string();
        }
        let body = upload::failure_json(reason, &detail, retry).into_bytes();
        let len = body.len();
        let mut headers = std::mem::take(resp.headers_mut());
        headers.remove(CONTENT_TYPE);
        headers.remove(CONTENT_LENGTH);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
        let mut out = Response::new(Body::from(body));
        *out.status_mut() = StatusCode::from_u16(status).unwrap_or(crate::SERVER_ERROR);
        *out.headers_mut() = headers;
        resp = out;
    }
    if cbz {
        response::set_header(&mut resp, "x-mokuro-put", "verified");
    }
    resp
}

/// `Content-Length` as the expected body size (`None`: absent, blank, unparsable).
fn expected_size(req: &Req) -> Option<u64> {
    req.header("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok())
}

async fn put_inner(inner: &Arc<Inner>, req: &Req, body: Body) -> Result<Resp, PutError> {
    if req.headers.contains_key("content-encoding") {
        return Err(DavError::new(
            StatusCode::NOT_IMPLEMENTED,
            "Content-Encoding header is not supported.",
        )
        .into());
    }
    if req.headers.contains_key("content-range") {
        return Err(DavError::new(
            StatusCode::BAD_REQUEST,
            "Content-Range header is not supported.",
        )
        .into());
    }
    // In the caller's history only `history/<device>/<file>` takes a file.
    let history = match paths::classify(&req.path) {
        paths::Target::Progress(rel) => reader_tree::history_shape_of_rel(&rel),
        _ => None,
    };
    if history.is_some_and(|shape| shape != HistoryShape::File) {
        return Err(Rejection::new(403, "forbidden", "Not a reading-history path.", false).into());
    }
    // A correction or curated layer (D27) must name a listed volume and be a plain
    // `.mokuro` with an edit's body, checked before anything is staged.
    let layer_rule = match paths::classify(&req.path) {
        paths::Target::Library(rel) => {
            let sent = paths::uri_name(req.sent.as_deref().unwrap_or(&req.path)).to_string();
            let (inner2, ctx) = (inner.clone(), req.ctx.clone());
            super::blocking(move || inner2.roots.layer_put_rule(&rel, &sent, ctx.caller())).await?
        }
        _ => None,
    };
    let checked_layer = match layer_rule {
        None => false,
        Some(Ok(())) => true,
        Some(Err(LayerRefusal::Gzip)) => {
            return Err(Rejection::new(
                403,
                "forbidden",
                "Corrections are saved as plain .mokuro files.",
                false,
            )
            .into());
        }
        Some(Err(LayerRefusal::NoVolume)) => {
            return Err(Rejection::new(
                409,
                "no-volume",
                "No volume for these corrections: a .cbz of that name must be beside them, \
                 and the name must end in .mokuro.",
                false,
            )
            .into());
        }
        Some(Err(LayerRefusal::Respell { listed, to })) => {
            // The curated layer is everyone's, and an account that may publish it need not
            // be one that may rename files; a correction is the caller's own.
            let curated =
                split_layer(&to).is_some_and(|(_, id, _)| layer_class(&id) == LayerClass::Curated);
            let settle = if curated {
                format!(
                    "An editor or admin can rename that file to {to:?}; they can be saved \
                     again after that."
                )
            } else {
                format!("Rename that file to {to:?}, then save them again.")
            };
            return Err(Rejection::new(
                409,
                "case-variant",
                format!(
                    "The folder lists this file as {listed:?}, a name Mokuro Reader up to 1.12 \
                     does not show with the volume: nobody using it would see these \
                     corrections. {settle}"
                ),
                false,
            )
            .into());
        }
    };
    if checked_layer && expected_size(req).is_some_and(|n| n > MAX_LAYER_BYTES) {
        return Err(layer_too_large().into());
    }
    let user = req.username();
    let res = lookup(inner, &req.path, req).await?;
    if res.as_ref().is_some_and(Resource::is_collection) {
        return Err(
            DavError::new(StatusCode::METHOD_NOT_ALLOWED, "Cannot PUT to a collection").into(),
        );
    }
    let parent = match paths::uri_parent(&req.path) {
        Some(p) => match lookup(inner, &p, req).await? {
            None => super::write::series_for_put(inner, req, &p).await?,
            found => found,
        },
        None => None,
    };
    let Some(parent) = parent.filter(Resource::is_collection) else {
        return Err(DavError::new(StatusCode::CONFLICT, "PUT parent must be a collection").into());
    };

    let (dest, kind) = match &res {
        Some(existing) => {
            eval_if(inner, req, existing)?;
            check_dav_locks(inner, req, &resource_key(existing, user), false)?;
            let phys = existing
                .phys()
                .map(Path::to_path_buf)
                .ok_or_else(|| DavError::status(StatusCode::METHOD_NOT_ALLOWED))?;
            (phys, existing.kind())
        }
        None => {
            // RFC 9110: If-Match fails when there is no current representation.
            if req.headers.contains_key("if-match") {
                return Err(DavError::new(
                    StatusCode::PRECONDITION_FAILED,
                    "If-Match header condition failed",
                )
                .into());
            }
            check_dav_locks(inner, req, &resource_key(&parent, user), false)?;
            let name = paths::uri_name(&req.path).to_string();
            let inner2 = inner.clone();
            let (parent2, ctx2) = (parent.clone(), req.ctx.clone());
            let (phys, kind) =
                super::blocking(move || inner2.roots.member_path(&parent2, &name, ctx2.caller()))
                    .await?
                    .ok_or_else(|| DavError::new(StatusCode::FORBIDDEN, "Forbidden"))?;
            // A lock-null resource (LOCK before the first PUT) is locked by its own URL.
            let pseudo = Resource::File {
                path: paths::normalize(&req.path),
                phys: phys.clone(),
                stat: Stat {
                    size: 0,
                    mtime_secs: 0,
                    mtime_nanos: 0,
                    ctime_secs: 0,
                    is_dir: false,
                },
                kind,
            };
            check_dav_locks(inner, req, &resource_key(&pseudo, user), false)?;
            (phys, Some(kind))
        }
    };
    super::personal_grant_holds(req, kind)?;
    let personal = kind == Some(FileKind::Personal);

    let guard = match inner.write_locks.try_lock(&dest) {
        None => {
            let (inner2, dest2) = (inner.clone(), dest.clone());
            super::blocking(move || super::write::lock_in_new_series(&inner2, &dest2)).await?
        }
        guard => guard,
    };
    let Some(_guard) = guard else {
        return Err(write_lock_conflict(
            req,
            audit_target_of(inner, kind, &req.path, &dest),
            "write",
            None,
        )
        .into());
    };
    // A name that is not there as spelled, in a library folder that lists it in another
    // spelling: one created since PathCase resolved this request (a racing upload that
    // held this folded lock before it; a case-variant group is refused before, by the
    // freeze). That entry is this name: Bunko never creates a second spelling of it.
    // Refused, so a retry resolves to it and is judged as a write to that existing file.
    // Decided from the folder listing under the lock, so every host answers alike.
    if res.is_none() && dest.starts_with(&inner.roots.library) {
        let (dest2, library) = (dest.clone(), inner.roots.library.clone());
        let users = inner.roots.users.clone();
        let user = req.username().map(str::to_string);
        let library_file = kind == Some(FileKind::Library);
        let appeared = super::blocking(move || {
            let (Some(parent), Some(name)) =
                (dest2.parent(), dest2.file_name().and_then(|n| n.to_str()))
            else {
                return false;
            };
            crate::path_case::spelled_otherwise(parent, name, parent == library)
                // The caller's own correction of that name, listed beside the library
                // in its view.
                || (library_file
                    && crate::personal::overlay_spells_otherwise(
                        &library,
                        &users,
                        user.as_deref(),
                        &dest2,
                    ))
        })
        .await?;
        if appeared {
            return Err(Rejection::new(
                409,
                "case-variant",
                "Another spelling of this name is listed here (just created, or one of your \
                 own corrections); Bunko keeps one spelling per name: send the request \
                 again to reach it.",
                true,
            )
            .into());
        }
    }
    // One history writer per account from the measure to the publish, so the room
    // left is never handed to two files at once.
    let history_base = history
        .and_then(|_| req.ctx.caller())
        .and_then(|caller| inner.roots.user_base(caller));
    let _history_writer = match history_base {
        Some(base) => Some(inner.history_writers.lock(base).await),
        None => None,
    };
    let expected = expected_size(req);
    // Fresh post-lock existence observation and store writable check before staging or
    // polling the body. History keeps its cap check ahead of writable; non-history skips
    // the no-op writable dispatch when no remote store is mounted, or fuses both into one
    // interactive blocking job when a remote store is mounted (isolating only a metadata
    // panic so writable still runs as on trunk). Any remote mount arriving while awaiting
    // local metadata is observed immediately after the stat before staging begins.
    let (before, caps) = if history.is_some() {
        let before = bunko_store::afs::metadata(&dest).await.ok();
        let replaced = before.as_ref().map_or(0, |m| m.len());
        let caps = history_caps(inner, req, expected, replaced).await?;
        if bunko_store::mount::has_remote() {
            let dest2 = dest.clone();
            super::blocking(move || bunko_store::fs::writable(&dest2))
                .await?
                .map_err(|e| Rejection::from_io(&e, "accepting the upload"))?;
        }
        (before, Some(caps))
    } else if !bunko_store::mount::has_remote() {
        #[cfg(not(test))]
        let before = bunko_store::afs::metadata(&dest).await.ok();
        #[cfg(test)]
        let before = tests::await_local_post_lock_stat(&dest).await;
        if bunko_store::mount::has_remote() {
            let dest2 = dest.clone();
            super::blocking(move || bunko_store::fs::writable(&dest2))
                .await?
                .map_err(|e| Rejection::from_io(&e, "accepting the upload"))?;
        }
        (before, None)
    } else {
        let dest2 = dest.clone();
        let (before, writable) = super::blocking(move || {
            let before = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if bunko_store::mount::is_remote(&dest2) {
                    bunko_store::fs::metadata(&dest2).ok()
                } else {
                    #[allow(clippy::disallowed_methods)]
                    std::fs::metadata(&dest2).ok().map(bunko_store::Meta::Std)
                }
            }))
            .ok()
            .flatten();
            let writable = bunko_store::fs::writable(&dest2);
            (before, writable)
        })
        .await?;
        writable.map_err(|e| Rejection::from_io(&e, "accepting the upload"))?;
        (before, None)
    };
    let existed_before = before.is_some();
    // A stated length is checked against the store's free-space floor before the
    // body is read (without one, the publish checks once the bytes are in). With no
    // remote store mounted there is nothing to ask, so no blocking hop either.
    if let Some(len) = expected
        && bunko_store::mount::has_remote()
    {
        let dest2 = dest.clone();
        super::blocking(move || bunko_store::fs::room_for(&dest2, len))
            .await?
            .map_err(|e| Rejection::from_io(&e, "accepting the upload"))?;
    }
    let digest = upload::parse_content_digest(req.header("content-digest"));
    let mut staging = if kind == Some(FileKind::Library) {
        Staging::create_in_existing(&dest, expected, digest).await?
    } else {
        Staging::create(&dest, expected, digest).await?
    };
    // Admitted by a series owner rule: asked again under this path's write lock, once
    // the body is in, so an archive that landed meanwhile and governs it refuses it.
    if let Some(recheck) = req.ctx.ownership_recheck.clone() {
        staging.recheck_before_publish(Box::new(move || recheck()));
    }
    // The client's precondition travels with the publish (spec §10 PUT): a remote
    // store checks it against the provider's version, so a change made in the cloud
    // since the client's If-Match (or a file created since its If-None-Match: *) is a
    // 412, not a lost update. A local store's rename ignores it.
    if req.header("if-none-match").is_some_and(|v| v.trim() == "*") {
        staging.set_mode(bunko_store::Mode::CreateNew);
    } else if req.headers.contains_key("if-match") {
        staging.set_mode(bunko_store::Mode::Replace {
            base: before.as_ref().and_then(|m| m.version().cloned()),
        });
    }
    // A history file or a correction is the account's own bytes, never a library OCR
    // file to re-seal.
    if history.is_none() && !personal && suffix_of(&paths::file_name(&dest)) == Some(Suffix::Mokuro)
    {
        let (hooks, dest) = (req.ctx.hooks.clone(), dest.clone());
        staging.before_publish(Box::new(move |staged| {
            hooks.ocr_sidecar_staged(&dest, staged)
        }));
    }
    if existed_before && is_ocr_sidecar(&dest) {
        // A client re-sending an OCR file unchanged (a backup, a re-upload) edits nothing:
        // the file, its provenance and its history stay as they were.
        staging.keep_if_identical();
    }
    // A layer is small and checked whole before it is published.
    let mut layer_body: Option<Vec<u8>> = checked_layer.then(Vec::new);
    let mut body = body;
    loop {
        // A client that stops sending for two minutes is gone: drop the upload rather
        // than hold the connection, the staging file and the path lock forever.
        let next = match tokio::time::timeout(BODY_STALL, body.frame()).await {
            Ok(next) => next.map(|r| r.map_err(|_| ())),
            Err(_) => Some(Err(())),
        };
        match next {
            None => break,
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    staging.write(&data).await?;
                    if let Some(caps) = &caps {
                        caps.check(staging.written())?;
                    }
                    if let Some(buf) = layer_body.as_mut() {
                        if staging.written() > MAX_LAYER_BYTES {
                            return Err(layer_too_large().into());
                        }
                        buf.extend_from_slice(&data);
                    }
                }
            }
            Some(Err(_)) => {
                // The client went away mid-body: nothing is published.
                let got = staging.written();
                let detail = match expected {
                    Some(m) => format!("Received {got} of {m} bytes; the upload was cut short."),
                    None => format!("Received {got} bytes; the upload was cut short."),
                };
                return Err(Rejection {
                    status: 422,
                    reason: "truncated",
                    detail,
                    retry: true,
                    retry_after: None,
                    cause: None,
                }
                .into());
            }
        }
    }
    if let Some(buf) = layer_body {
        let ok = super::blocking(move || personal::is_layer_body(&buf)).await?;
        if !ok {
            return Err(Rejection::new(
                422,
                "not-a-layer",
                "A correction layer is a JSON object with a \"pages\" array and no \"ocr_engine\".",
                false,
            )
            .into());
        }
    }
    // Asked while the file is not there yet: once it is, its name is a listed volume's.
    let out_of_sight = kind == Some(FileKind::Library) && !existed_before && is_cbz(&dest) && {
        let rel = inner.roots.library_rel(&dest).unwrap_or_default();
        let hooks = req.ctx.hooks.clone();
        super::blocking(move || hooks.is_volume_out_of_sight(&rel)).await?
    };
    let stored: Stored = staging.commit(&inner.damage, req.username()).await?;

    // Committed: the rest reports it and never fails the request. Decide the ETag
    // backend after `after_commit` runs: if still local, compute the post-hook ETag in
    // the same blocking job with independent failure boundaries; if covered by a remote
    // mount (including one installed by the hook), fall through to `afs::metadata`; and
    // if the follow-up job panics, recover only `afs::metadata` without re-running hooks.
    enum PostHookEtag {
        Local(Option<String>),
        NeedsRemoteStat,
    }
    let (inner2, req2, dest2) = (inner.clone(), req.clone(), dest.clone());
    let unchanged = stored.unchanged;
    let (follow_up, etag) = match super::blocking(move || {
        let follow = after_commit(
            &inner2,
            &req2,
            &dest2,
            kind,
            existed_before,
            unchanged,
            out_of_sight,
        );
        let etag = if !bunko_store::mount::is_remote(&dest2) {
            #[allow(clippy::disallowed_methods)]
            let local = std::fs::metadata(&dest2)
                .map(|m| Stat::from_meta(&bunko_store::Meta::Std(m)).file_etag())
                .ok();
            PostHookEtag::Local(local)
        } else {
            PostHookEtag::NeedsRemoteStat
        };
        (follow, etag)
    })
    .await
    {
        Ok((follow, PostHookEtag::Local(etag))) => (follow, etag),
        Ok((follow, PostHookEtag::NeedsRemoteStat)) => {
            let etag = bunko_store::afs::metadata(&dest)
                .await
                .map(|m| Stat::from_meta(&m).file_etag())
                .ok();
            (follow, etag)
        }
        Err(_) => {
            let etag = bunko_store::afs::metadata(&dest)
                .await
                .map(|m| Stat::from_meta(&m).file_etag())
                .ok();
            (None, etag)
        }
    };
    let mut resp = if existed_before {
        response::empty(StatusCode::NO_CONTENT)
    } else {
        response::status_page(StatusCode::CREATED, "")
    };
    if let Some(etag) = etag {
        response::set_header(&mut resp, "etag", &format!("\"{etag}\""));
    }
    if crate::put_gives_verdict(&req.path) {
        response::set_header(&mut resp, "x-mokuro-upload", stored.verdict);
        response::set_header(&mut resp, "x-mokuro-size", &stored.size.to_string());
        if let Some(algo) = stored.digest_verified {
            response::set_header(&mut resp, "x-mokuro-digest-verified", algo);
        }
    }
    if let Some(f) = follow_up {
        response::set_header(&mut resp, "x-mokuro-manifest", &f.manifest);
        response::set_header(
            &mut resp,
            "x-mokuro-recheck-after",
            &f.recheck_after.to_string(),
        );
    }
    Ok(resp)
}

fn layer_too_large() -> Rejection {
    Rejection::new(
        413,
        "too-large",
        format!("A correction layer is limited to {MAX_LAYER_BYTES} bytes."),
        false,
    )
}

/// The limits a reading-history PUT is held to: the file cap, and the room left in the
/// account's tree (its total minus the file being replaced).
struct HistoryCaps {
    max_file: u64,
    room: u64,
    max_total: u64,
}

impl HistoryCaps {
    fn check(&self, size: u64) -> Result<(), Rejection> {
        if size > self.max_file {
            return Err(Rejection::new(
                413,
                "too-large",
                format!(
                    "A reading-history file is limited to {} bytes.",
                    self.max_file
                ),
                false,
            ));
        }
        if size > self.room {
            return Err(Rejection::new(
                507,
                "quota-exceeded",
                format!(
                    "This account's reading history is limited to {} bytes.",
                    self.max_total
                ),
                false,
            ));
        }
        Ok(())
    }
}

/// Measure the caller's history tree and refuse a declared size over a limit before
/// any of the body is read.
async fn history_caps(
    inner: &Arc<Inner>,
    req: &Req,
    expected: Option<u64>,
    replaced: u64,
) -> Result<HistoryCaps, PutError> {
    let limits = inner.roots.history;
    let (inner2, ctx) = (inner.clone(), req.ctx.clone());
    let stored = super::blocking(move || {
        ctx.caller()
            .map_or(0, |caller| inner2.roots.history_bytes(caller))
    })
    .await?;
    let caps = HistoryCaps {
        max_file: limits.max_file_bytes,
        room: limits
            .max_total_bytes
            .saturating_sub(stored.saturating_sub(replaced)),
        max_total: limits.max_total_bytes,
    };
    caps.check(expected.unwrap_or(0))?;
    Ok(caps)
}

/// A `.mokuro` / `.mokuro.gz` OCR file.
fn is_ocr_sidecar(path: &Path) -> bool {
    matches!(
        suffix_of(&paths::file_name(path)),
        Some(Suffix::Mokuro | Suffix::MokuroGz)
    )
}

/// 0.5.2 `_on_write_committed` + `UploadMiddleware._archive_arrived`. Blocking.
fn after_commit(
    inner: &Inner,
    req: &Req,
    dest: &Path,
    kind: Option<FileKind>,
    existed_before: bool,
    unchanged: bool,
    out_of_sight: bool,
) -> Option<crate::PutFollowUp> {
    let target = audit_target_of(inner, kind, &req.path, dest);
    if unchanged {
        // Nothing on disk changed: only the request is on record (as an `edit` the
        // generation upgrade does not count as one, `generation-upgrade.md` §3).
        audit(
            req,
            "edit",
            target,
            Some(serde_json::json!({ "existed_before": true, "unchanged": true })),
        );
        return None;
    }
    if kind == Some(FileKind::Personal) {
        // The account's own file: no upload record, no OCR row, no library change.
        audit(
            req,
            if existed_before { "edit" } else { "upload" },
            target,
            Some(serde_json::json!({ "existed_before": existed_before })),
        );
        let mut effects = Effects::default();
        effects.touch_personal(inner, &req.path, dest);
        effects.fire(inner, req);
        return None;
    }
    let rel = inner.roots.library_rel(dest);
    if let (Some(rel), Some(actor), false) = (rel.as_deref(), req.username(), out_of_sight) {
        req.ctx
            .hooks
            .record_volume_upload(rel, actor, existed_before);
    }
    forget_ocr_records(req, rel.as_deref(), false);
    audit(
        req,
        if existed_before { "edit" } else { "upload" },
        target,
        Some(serde_json::json!({ "existed_before": existed_before })),
    );
    let mut effects = Effects::default();
    effects.note_arrived(inner, dest);
    effects.touch(&req.path, Some(dest));
    let arrived = !effects.arrived.is_empty();
    effects.fire(inner, req);
    if !arrived {
        return None;
    }
    let rel = rel?;
    let series = match rel.rfind('/') {
        Some(i) => rel[..i].to_string(),
        None => ".".to_string(),
    };
    let volume = paths::py_stem(&paths::file_name(dest)).to_string();
    if !is_cbz(dest) {
        return None;
    }
    req.ctx.hooks.put_follow_up(dest, &series, &volume)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::future::Future;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;

    use axum::body::Body;
    use bunko_store::{
        Caps, File, LibraryStore, LocalPath, LocalStore, Meta, OpenOptions, Published, ReadDir,
        Version, WatchGuard, WatchSink, WriteIntent,
    };
    use bytes::Bytes;
    use futures_util::Stream;
    use http::Request;
    use parking_lot::Mutex;

    /// An upload's answer that says the store's own message (an admin's) is kept by no
    /// cache.
    #[test]
    fn an_answer_with_the_stores_own_message_is_not_cached() {
        use bunko_core::Role;
        for role in [Role::Uploader, Role::Editor, Role::Admin] {
            let rej = crate::upload::Rejection::from_io(&io::Error::other("own"), "x");
            let resp = super::failure_response_for(rej, role);
            let cache = resp.headers().get("cache-control");
            let kept_out = cache.is_some_and(|v| v == "no-store");
            assert_eq!(kept_out, role == Role::Admin, "{role:?}");
        }
    }

    type StatHook = Box<dyn FnOnce(&Path) + Send>;

    static POST_LOCK_STAT_HOOK: Mutex<Option<StatHook>> = Mutex::new(None);

    pub(super) async fn await_local_post_lock_stat(dest: &Path) -> Option<bunko_store::Meta> {
        let fut = bunko_store::afs::metadata(dest);
        tokio::pin!(fut);
        let mut fired = false;
        std::future::poll_fn(|cx| {
            let res = fut.as_mut().poll(cx);
            if !fired {
                fired = true;
                if let Some(hook) = POST_LOCK_STAT_HOOK.lock().take() {
                    hook(dest);
                }
            }
            res
        })
        .await
        .ok()
    }

    struct DummyRemote(PathBuf);

    impl LibraryStore for DummyRemote {
        fn root(&self) -> &Path {
            &self.0
        }
        fn caps(&self) -> Caps {
            Caps {
                remote: true,
                ..Caps::default()
            }
        }
        fn metadata(&self, _: &Path) -> io::Result<Meta> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn symlink_metadata(&self, _: &Path) -> io::Result<Meta> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn read_dir(&self, _: &Path) -> io::Result<ReadDir> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            Ok(p.into())
        }
        fn read_link(&self, _: &Path) -> io::Result<PathBuf> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn open(&self, _: &Path) -> io::Result<File> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn local_path(&self, _: &Path, _: Option<&Version>) -> io::Result<LocalPath> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn open_with(&self, _: &Path, _: &OpenOptions) -> io::Result<File> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn publish(&self, _: &Path, _: &Path, _: &WriteIntent) -> io::Result<Published> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn copy(&self, _: &Path, _: &Path) -> io::Result<u64> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn remove_file(&self, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn remove_dir(&self, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn create_dir(&self, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
        fn watch(&self, _: WatchSink) -> io::Result<WatchGuard> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    struct RejectingLocalMount {
        inner: LocalStore,
        writable_calls: AtomicUsize,
    }

    impl RejectingLocalMount {
        fn new(root: PathBuf) -> Self {
            Self {
                inner: LocalStore::new(&root),
                writable_calls: AtomicUsize::new(0),
            }
        }
    }

    impl LibraryStore for RejectingLocalMount {
        fn root(&self) -> &Path {
            self.inner.root()
        }
        fn caps(&self) -> Caps {
            self.inner.caps()
        }
        fn metadata(&self, p: &Path) -> io::Result<Meta> {
            self.inner.metadata(p)
        }
        fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
            self.inner.symlink_metadata(p)
        }
        fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
            self.inner.read_dir(p)
        }
        fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
            self.inner.canonicalize(p)
        }
        fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
            self.inner.read_link(p)
        }
        fn open(&self, p: &Path) -> io::Result<File> {
            self.inner.open(p)
        }
        fn local_path(&self, p: &Path, v: Option<&Version>) -> io::Result<LocalPath> {
            self.inner.local_path(p, v)
        }
        fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
            self.inner.open_with(p, o)
        }
        fn publish(&self, s: &Path, d: &Path, w: &WriteIntent) -> io::Result<Published> {
            self.inner.publish(s, d, w)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.inner.rename(from, to)
        }
        fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
            self.inner.copy(from, to)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_file(p)
        }
        fn remove_dir(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_dir(p)
        }
        fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
            self.inner.remove_dir_all(p)
        }
        fn create_dir(&self, p: &Path) -> io::Result<()> {
            self.inner.create_dir(p)
        }
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            self.inner.create_dir_all(p)
        }
        fn watch(&self, sink: WatchSink) -> io::Result<WatchGuard> {
            self.inner.watch(sink)
        }
        fn writable(&self, _p: &Path) -> io::Result<()> {
            self.writable_calls.fetch_add(1, Ordering::SeqCst);
            Err(bunko_store::unavailable_for(
                "local mount refused write",
                Duration::from_secs(7),
            ))
        }
    }

    struct CountingBody {
        polls: Arc<AtomicUsize>,
        data: Option<Bytes>,
    }

    impl Stream for CountingBody {
        type Item = Result<Bytes, io::Error>;
        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(self.data.take().map(Ok))
        }
    }

    /// I1: Deterministic hook at the exact post-lock local `afs::metadata(&dest)` await.
    /// Starting a non-history PUT with a rejecting local mount and no remote mounted,
    /// then mounting an unrelated remote right as the post-lock local stat is polled,
    /// must recheck `has_remote()`, consult the rejecting local mount, answer 503 with
    /// `Retry-After: 7`, never poll the body, and never create the file.
    #[tokio::test]
    async fn put_rejects_when_remote_mount_added_during_post_lock_stat() {
        let _serial = crate::path_case::diff::TEST_MOUNT_LOCK.lock().await;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("storage");
        std::fs::create_dir_all(base.join("library/series")).unwrap();
        let dav =
            crate::Dav::new(&bunko_core::StorageLayout::new(&base), Default::default()).unwrap();

        let canon_base = std::fs::canonicalize(&base).unwrap();
        let local = Arc::new(RejectingLocalMount::new(canon_base));
        let _g_local = bunko_store::mount(local.clone());
        assert!(!bunko_store::mount::has_remote());

        let hook_fired = Arc::new(AtomicBool::new(false));
        let hook_fired2 = Arc::clone(&hook_fired);
        let remote_guard: Arc<Mutex<Option<bunko_store::MountGuard>>> = Arc::new(Mutex::new(None));
        let remote_guard2 = Arc::clone(&remote_guard);
        *POST_LOCK_STAT_HOOK.lock() = Some(Box::new(move |dest| {
            assert!(
                dest.ends_with(Path::new("series").join("race.txt")),
                "hook fired on unexpected path: {}",
                dest.display()
            );
            assert!(!bunko_store::mount::has_remote());
            *remote_guard2.lock() = Some(bunko_store::mount(Arc::new(DummyRemote(PathBuf::from(
                "/unrelated-remote-i1",
            )))));
            hook_fired2.store(true, Ordering::SeqCst);
        }));

        let polls = Arc::new(AtomicUsize::new(0));
        let req = Request::builder()
            .method("PUT")
            .uri("/mokuro-reader/series/race.txt")
            .header("content-length", "5")
            .body(Body::from_stream(CountingBody {
                polls: Arc::clone(&polls),
                data: Some(Bytes::from_static(b"hello")),
            }))
            .unwrap();
        let ctx =
            crate::DavContext::user("admin", bunko_core::Role::Admin, Arc::new(crate::NoHooks));
        let resp = dav.handle(req, ctx).await;

        // Clean up hook and remote mount before asserting.
        let _ = POST_LOCK_STAT_HOOK.lock().take();
        drop(remote_guard.lock().take());

        assert!(
            hook_fired.load(Ordering::SeqCst),
            "post-lock local stat hook must have fired"
        );
        assert_eq!(resp.status().as_u16(), 503);
        assert_eq!(
            resp.headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("7")
        );
        assert_eq!(local.writable_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "body must not be polled when rejecting mount activates during post-lock stat"
        );
        assert!(
            !base.join("library/series/race.txt").exists(),
            "file must not be created"
        );
    }
}
