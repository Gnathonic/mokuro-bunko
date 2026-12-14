//! The web UIs, embedded at build time (0.5.2 served each module's `web/` directory).

use std::collections::HashMap;
use std::io::Write;
use std::sync::OnceLock;

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
pub use embedded::WebAssets;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use parking_lot::RwLock;

// unmounted: the derive's impl reads the web UI from disk in debug builds, not the
// library (a module, since the impl is generated beside the struct).
#[allow(clippy::disallowed_methods)]
mod embedded {
    use rust_embed::RustEmbed;

    #[derive(RustEmbed)]
    #[folder = "../../web/"]
    pub struct WebAssets;
}

/// Only pre-compress non-HTML text assets: HTML responses may be rewritten by `base_href`
/// middleware downstream, so HTML stays uncompressed here.
fn is_gzip_compressible(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("js")
        || ext.eq_ignore_ascii_case("css")
        || ext.eq_ignore_ascii_case("svg")
        || ext.eq_ignore_ascii_case("json")
}

/// Compile-time strong ETag for an embedded asset (first 16 bytes of SHA-256).
pub fn asset_etag(f: &rust_embed::EmbeddedFile) -> String {
    let hash = f.metadata.sha256_hash();
    let mut out = String::with_capacity(34);
    out.push('"');
    for b in &hash[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out.push('"');
    out
}

/// Lazily cached gzipped bytes for embedded static assets (only in release builds where
/// `f.data` is `Cow::Borrowed`, so debug edits on disk are never stale).
fn gzipped_asset(key: &str, raw: &[u8], borrowed: bool) -> Option<Bytes> {
    if raw.len() < 512 {
        return None;
    }
    static CACHE: OnceLock<RwLock<HashMap<String, Bytes>>> = OnceLock::new();
    if borrowed {
        let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
        if let Some(hit) = cache.read().get(key) {
            return Some(hit.clone());
        }
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(raw).ok()?;
        let gz = Bytes::from(enc.finish().ok()?);
        cache.write().insert(key.to_string(), gz.clone());
        return Some(gz);
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(raw).ok()?;
    Some(Bytes::from(enc.finish().ok()?))
}

/// `If-None-Match` names `etag` (RFC 9110 §13.1.2): the field, all its lines combined,
/// is `*` (unquoted, the whole value), or one of its entity tags equals `etag` under
/// weak comparison.
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let parts: Vec<&str> = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    parts == ["*"]
        || parts
            .iter()
            .any(|tag| tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

pub fn content_type(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    if ext.eq_ignore_ascii_case("html") {
        "text/html; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("js") {
        "application/javascript; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("css") {
        "text/css; charset=utf-8"
    } else if ext.eq_ignore_ascii_case("json") {
        "application/json"
    } else if ext.eq_ignore_ascii_case("png") {
        "image/png"
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        "image/jpeg"
    } else if ext.eq_ignore_ascii_case("webp") {
        "image/webp"
    } else if ext.eq_ignore_ascii_case("ico") {
        "image/x-icon"
    } else if ext.eq_ignore_ascii_case("svg") {
        "image/svg+xml"
    } else if ext.eq_ignore_ascii_case("woff2") {
        "font/woff2"
    } else if ext.eq_ignore_ascii_case("woff") {
        "font/woff"
    } else if ext.eq_ignore_ascii_case("txt") {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// `module/file` from the embedded tree, or None. Rejects traversal outright.
pub fn asset(module: &str, file: &str) -> Option<rust_embed::EmbeddedFile> {
    if file.is_empty() || file.contains("..") || file.starts_with('/') || file.contains('\\') {
        return None;
    }
    WebAssets::get(&format!("{module}/{file}"))
}

/// Serve an embedded asset with ETag/304 and lazy gzip compression for non-HTML text assets.
pub fn serve_for(
    module: &str,
    file: &str,
    cache_control: Option<&'static str>,
    req_headers: Option<&HeaderMap>,
) -> Option<Response> {
    let f = asset(module, file)?;
    let accepts_gzip = req_headers.is_some_and(crate::library::util::accepts_gzip_coding);
    let compressible = is_gzip_compressible(file);
    let borrowed = matches!(f.data, std::borrow::Cow::Borrowed(_));
    let key = format!("{module}/{file}");
    let gz = if accepts_gzip && compressible {
        gzipped_asset(&key, &f.data, borrowed)
    } else {
        None
    };
    // A strong ETag names one representation: the gzip body has its own.
    let etag = {
        let plain = asset_etag(&f);
        if gz.is_some() {
            format!("\"{}-gz\"", plain.trim_matches('"'))
        } else {
            plain
        }
    };
    let finish = |h: &mut HeaderMap| {
        if let Ok(v) = HeaderValue::from_str(&etag) {
            h.insert(header::ETAG, v);
        }
        if compressible {
            h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
        if let Some(cc) = cache_control {
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
        }
    };
    if let Some(req_h) = req_headers
        && etag_matches(req_h, &etag)
    {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        finish(resp.headers_mut());
        return Some(resp);
    }
    let is_gz = gz.is_some();
    let body = match gz {
        Some(gz) => Body::from(gz),
        None => match f.data {
            std::borrow::Cow::Borrowed(b) => Body::from(b),
            std::borrow::Cow::Owned(v) => Body::from(v),
        },
    };
    let mut resp = Response::new(body);
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(file)),
    );
    if is_gz {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    finish(h);
    Some(resp)
}

/// Serve an embedded asset with the given Cache-Control (None = no header).
pub fn serve(module: &str, file: &str, cache_control: Option<&'static str>) -> Option<Response> {
    serve_for(module, file, cache_control, None)
}

pub fn not_found_text() -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/plain")],
        "Not Found",
    )
        .into_response()
}

pub const ROBOTS_TXT: &str = "User-agent: *\nDisallow: /\n";

pub async fn robots() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        ROBOTS_TXT,
    )
        .into_response()
}

/// `GET /_static/<file>`. Shared scripts and styles revalidate (`no-cache`, cheap 304s via
/// the ETag) so a new build replaces the UI; everything else caches for an hour.
pub async fn shared_static(
    headers: HeaderMap,
    axum::extract::Path(file): axum::extract::Path<String>,
) -> Response {
    let cache = if file.ends_with(".js") || file.ends_with(".css") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    serve_for("_static", &file, Some(cache), Some(&headers)).unwrap_or_else(not_found_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(accept: Option<&str>, if_none_match: Option<&str>) -> Response {
        get_lines(accept, if_none_match.as_slice())
    }

    /// One `If-None-Match` header line per entry.
    fn get_lines(accept: Option<&str>, if_none_match: &[&str]) -> Response {
        let mut h = HeaderMap::new();
        if let Some(a) = accept {
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(a).unwrap());
        }
        for t in if_none_match {
            h.append(header::IF_NONE_MATCH, HeaderValue::from_str(t).unwrap());
        }
        serve_for("catalog", "catalog.js", Some("no-cache"), Some(&h)).unwrap()
    }

    fn etag(r: &Response) -> String {
        r.headers()[header::ETAG].to_str().unwrap().to_string()
    }

    /// Gzip is sent only where `Accept-Encoding` takes it: a weight of 0, a coding that
    /// only contains the word, a bad weight or a refused `*` get identity.
    #[test]
    fn gzip_is_sent_only_where_accept_encoding_takes_it() {
        let gz = |accept: &str| {
            get(Some(accept), None)
                .headers()
                .get(header::CONTENT_ENCODING)
                .is_some()
        };
        for yes in [
            "gzip",
            "GZIP",
            "x-gzip",
            "br, gzip;q=0.5",
            "gzip;Q=0.001",
            "*",
            "br, *;q=0.5",
            "gzip;q=1.000",
        ] {
            assert!(gz(yes), "{yes}");
        }
        for no in [
            "gzip;q=0",
            "gzip; q=0.000",
            "xgzip",
            "gzipx",
            "br",
            "identity",
            "",
            "*;q=0",
            "gzip;q=0, *",
            "gzip;q=1.5",
            "gzip;q=abc",
            "gzip;q=0.0001",
        ] {
            assert!(!gz(no), "{no}");
        }
    }

    /// `If-None-Match: *` is the unquoted field; a quoted `"*"` is an entity tag like
    /// any other. Tags compare quoted, weakly.
    #[test]
    fn only_an_unquoted_star_matches_any_tag() {
        let tag = etag(&get(None, None));
        let status = |inm: &str| get(None, Some(inm)).status();
        assert_eq!(status("*"), StatusCode::NOT_MODIFIED);
        assert_eq!(status(" * "), StatusCode::NOT_MODIFIED);
        assert_eq!(status("\"*\""), StatusCode::OK);
        assert_eq!(status("\"a\", \"*\""), StatusCode::OK);
        assert_eq!(status(&format!("W/{tag}")), StatusCode::NOT_MODIFIED);
        assert_eq!(status(&format!("\"x\", {tag}")), StatusCode::NOT_MODIFIED);
        assert_eq!(status(tag.trim_matches('"')), StatusCode::OK);
        assert_eq!(status("\"a\", *"), StatusCode::OK);
        // Header lines combine into one field: `"other", *` is not the wildcard, and
        // empty list elements do not count.
        let lines = |inm: &[&str]| get_lines(None, inm).status();
        assert_eq!(lines(&["\"other\"", "*"]), StatusCode::OK);
        assert_eq!(lines(&["*", "*"]), StatusCode::OK);
        assert_eq!(lines(&["", "*"]), StatusCode::NOT_MODIFIED);
        assert_eq!(lines(&["\"other\"", &tag]), StatusCode::NOT_MODIFIED);
    }

    /// The gzip and the identity body of one asset are two representations with two
    /// strong ETags, and each revalidates only itself.
    #[test]
    fn gzip_and_identity_have_their_own_etags() {
        let gz = get(Some("gzip, br"), None);
        let plain = get(None, None);
        assert_eq!(gz.headers()[header::CONTENT_ENCODING], "gzip");
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert_ne!(etag(&gz), etag(&plain));
        for r in [&gz, &plain] {
            assert_eq!(r.headers()[header::VARY], "Accept-Encoding");
        }
        assert_eq!(get(None, Some(&etag(&gz))).status(), StatusCode::OK);
        assert_eq!(
            get(Some("gzip"), Some(&etag(&plain))).status(),
            StatusCode::OK
        );
        let not_modified = get(Some("gzip"), Some(&etag(&gz)));
        assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(etag(&not_modified), etag(&gz));
        assert_eq!(
            get(None, Some(&etag(&plain))).status(),
            StatusCode::NOT_MODIFIED
        );
    }
}
