//! CORS (0.5.2 `middleware/cors.py`). A preflight is an `OPTIONS` carrying `Origin` and
//! `Access-Control-Request-Method`; it is answered here with 204 and never reaches the app.
//! Any other `OPTIONS` is an ordinary request, `Origin` or not: 0.5.2 answered every
//! `OPTIONS` with `Origin` here, so a browser's own `OPTIONS` (the reader's write-permission
//! check and its `X-Mokuro-Put` probe, sent after their preflight) never saw WebDAV's
//! `Allow` and `DAV`.

use crate::core::Core;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http::{HeaderMap, HeaderValue, Method, StatusCode};

pub const EXPOSE_HEADERS: &str = "Allow, Content-Length, Content-Type, DAV, ETag, Last-Modified, Location, Lock-Token, \
Retry-After, WWW-Authenticate, X-Mokuro-Manifest, X-Mokuro-Recheck-After, X-Mokuro-Upload, X-Mokuro-Size, X-Mokuro-Put, \
X-Mokuro-Digest-Verified";
pub const ALLOW_METHODS: &str =
    "GET, HEAD, POST, PUT, DELETE, OPTIONS, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK";
pub const ALLOW_HEADERS: &str = "Authorization, Content-Digest, Content-Type, Content-Length, Depth, Destination, If, \
If-Match, If-None-Match, If-Modified-Since, If-Unmodified-Since, Lock-Token, Overwrite, Range, Timeout, X-Requested-With";

/// Paths served by WebDAV, which advertise `X-Mokuro-Put: verified` on preflight.
pub fn is_dav_path(path: &str) -> bool {
    matches!(path, "" | "/" | "/mokuro-reader" | "/inbox")
        || path.starts_with("/mokuro-reader/")
        || path.starts_with("/inbox/")
}

pub async fn cors(State(state): State<Core>, req: Request, next: Next) -> Response {
    // Fast path: without `Origin`, a request is neither a CORS preflight nor receives
    // CORS response headers, so skip taking the config read lock.
    let Some(origin_val) = req.headers().get(http::header::ORIGIN) else {
        return next.run(req).await;
    };
    let origin_str = origin_val.to_str().ok();
    let (enabled, allowed, credentials) = {
        let cfg = state.config.read();
        if !cfg.cors.enabled {
            (false, None, false)
        } else {
            let allowed = origin_str
                .filter(|o| cfg.cors.is_origin_allowed(o))
                .map(str::to_string);
            (true, allowed, cfg.cors.allow_credentials)
        }
    };
    if !enabled {
        return next.run(req).await;
    }
    let preflight = req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(http::header::ACCESS_CONTROL_REQUEST_METHOD);
    if preflight {
        let dav = is_dav_path(req.uri().path());
        let private = req
            .headers()
            .get("access-control-request-private-network")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let mut resp = Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap_or_default();
        let h = resp.headers_mut();
        if let Some(origin) = &allowed {
            put_origin(h, origin, credentials);
            h.insert(
                "access-control-allow-methods",
                HeaderValue::from_static(ALLOW_METHODS),
            );
            h.insert(
                "access-control-allow-headers",
                HeaderValue::from_static(ALLOW_HEADERS),
            );
            h.insert("access-control-max-age", HeaderValue::from_static("3600"));
            if private {
                h.insert(
                    "access-control-allow-private-network",
                    HeaderValue::from_static("true"),
                );
            }
            if dav {
                h.insert(
                    "access-control-expose-headers",
                    HeaderValue::from_static(EXPOSE_HEADERS),
                );
            }
        }
        if dav {
            h.insert("x-mokuro-put", HeaderValue::from_static("verified"));
        }
        return resp;
    }
    let mut resp = next.run(req).await;
    if let Some(origin) = &allowed {
        let h = resp.headers_mut();
        put_origin(h, origin, credentials);
        h.insert(
            "access-control-expose-headers",
            HeaderValue::from_static(EXPOSE_HEADERS),
        );
    }
    resp
}

fn put_origin(h: &mut HeaderMap, origin: &str, credentials: bool) {
    if let Ok(v) = HeaderValue::from_str(origin) {
        h.insert("access-control-allow-origin", v);
    }
    if credentials {
        h.insert(
            "access-control-allow-credentials",
            HeaderValue::from_static("true"),
        );
    }
    h.append(http::header::VARY, HeaderValue::from_static("Origin"));
}
