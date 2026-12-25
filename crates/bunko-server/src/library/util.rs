//! Response and path helpers shared by the catalog routes and the PUT handler, written
//! to 0.5.2's byte shapes (`json.dumps` default spacing + ASCII escaping, gzip ≥ 512
//! bytes, `text/plain` errors).

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use axum::response::Response;
use bunko_db::pyfmt::{self, JsonStyle};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde_json::Value;

/// Bodies below this stay identity-encoded (`_GZIP_MIN_BYTES`).
pub const GZIP_MIN_BYTES: usize = 512;

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"))
}

/// Whether `Accept-Encoding` takes gzip (RFC 9110 §12.5.3): `gzip`, or its alias
/// `x-gzip`, listed with a weight above 0; or, when neither is listed, `*` with a weight
/// above 0. Codings are case-insensitive; a weight that does not parse refuses its
/// coding; no header takes identity only. For the embedded UI assets. The catalog's JSON
/// keeps 0.5.2's test, [`accepts_gzip`] (`"gzip" in header.lower()`).
pub(crate) fn accepts_gzip_coding(headers: &HeaderMap) -> bool {
    let mut gzip: Option<bool> = None;
    let mut star: Option<bool> = None;
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or("").trim();
            let mut accepted = true;
            for param in parts {
                if let Some((key, v)) = param.split_once('=')
                    && key.trim().eq_ignore_ascii_case("q")
                {
                    accepted = weight(v.trim()).is_some_and(|q| q > 0.0);
                }
            }
            let slot =
                if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                    &mut gzip
                } else if coding == "*" {
                    &mut star
                } else {
                    continue;
                };
            *slot = Some(slot.unwrap_or(false) || accepted);
        }
    }
    gzip.or(star).unwrap_or(false)
}

/// An RFC 9110 weight: `0` or `1`, with up to three decimals (`1` only as `1.000`).
fn weight(v: &str) -> Option<f32> {
    let (int, frac) = v.split_once('.').unwrap_or((v, ""));
    let valid = frac.len() <= 3
        && frac.bytes().all(|b| b.is_ascii_digit())
        && (int == "0" || (int == "1" && frac.bytes().all(|b| b == b'0')));
    valid.then(|| v.parse().ok()).flatten()
}

/// `gzip.compress(body, compresslevel=6)`.
fn gzip(body: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(body.len() / 4 + 64),
        flate2::Compression::new(6),
    );
    encoder.write_all(body).ok()?;
    encoder.finish().ok()
}

/// One bounded pre-compressed JSON payload, keyed by its exact uncompressed bytes.
pub(crate) struct CachedGzip {
    raw: bytes::Bytes,
    gz: bytes::Bytes,
}

/// Cap on the total retained bytes (`raw.len() + gz.len()`, with no spare vector
/// capacity) kept in a [`CachedGzip`] entry (16 MiB).
const MAX_CACHED_GZIP_BYTES: usize = 16 * 1024 * 1024;

/// Shared response assembly for [`json_bytes`] and [`json_bytes_cached_gzip`]: identical
/// status, `Content-Type: application/json`, `Content-Length`, and gzip-only
/// `Content-Encoding` + `Vary: Accept-Encoding`.
fn build_json_response(
    code: u16,
    body: bytes::Bytes,
    encoded: bool,
    extra: &[(&'static str, &'static str)],
) -> Response {
    let length = body.len();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status(code);
    let h = resp.headers_mut();
    if encoded {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        h.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    for (name, value) in extra {
        h.insert(*name, HeaderValue::from_static(value));
    }
    resp
}

/// [`json_bytes`] with an optional single-entry gzip cache keyed by exact uncompressed
/// bytes. When `cache` is `Some` and the caller negotiates gzip for a payload at least
/// [`GZIP_MIN_BYTES`] whose retained key + compressed bytes together fit within
/// [`MAX_CACHED_GZIP_BYTES`], reuses the cached level-6 gzip output on an exact byte
/// match instead of compressing again. Pass `cache = None` for degraded or fallback
/// payloads so they never populate or reuse the cache.
pub(crate) fn json_bytes_cached_gzip(
    code: u16,
    body: Vec<u8>,
    gzip_from: Option<&HeaderMap>,
    extra: &[(&'static str, &'static str)],
    cache: Option<&parking_lot::Mutex<Option<CachedGzip>>>,
) -> Response {
    json_bytes_cached_gzip_with_cap(code, body, gzip_from, extra, cache, MAX_CACHED_GZIP_BYTES)
}

fn json_bytes_cached_gzip_with_cap(
    code: u16,
    body: Vec<u8>,
    gzip_from: Option<&HeaderMap>,
    extra: &[(&'static str, &'static str)],
    cache: Option<&parking_lot::Mutex<Option<CachedGzip>>>,
    max_retained_bytes: usize,
) -> Response {
    let Some(headers) = gzip_from else {
        return build_json_response(code, bytes::Bytes::from(body), false, extra);
    };
    if body.len() < GZIP_MIN_BYTES || !accepts_gzip(headers) {
        return build_json_response(code, bytes::Bytes::from(body), false, extra);
    }
    if let Some(slot) = cache {
        if body.len() <= max_retained_bytes {
            if let Some(hit) = slot
                .lock()
                .as_ref()
                .filter(|c| c.raw.as_ref() == body.as_slice())
                .map(|c| c.gz.clone())
            {
                return build_json_response(code, hit, true, extra);
            }
            return match gzip(&body) {
                Some(compressed) => {
                    if body.len().saturating_add(compressed.len()) <= max_retained_bytes {
                        // Drop spare vector capacity before retaining both allocations.
                        let gz = bytes::Bytes::from(compressed.into_boxed_slice());
                        let raw = bytes::Bytes::from(body.into_boxed_slice());
                        *slot.lock() = Some(CachedGzip {
                            raw,
                            gz: gz.clone(),
                        });
                        build_json_response(code, gz, true, extra)
                    } else {
                        *slot.lock() = None;
                        build_json_response(code, bytes::Bytes::from(compressed), true, extra)
                    }
                }
                None => build_json_response(code, bytes::Bytes::from(body), false, extra),
            };
        }
        *slot.lock() = None;
    }
    match gzip(&body) {
        Some(compressed) => build_json_response(code, bytes::Bytes::from(compressed), true, extra),
        None => build_json_response(code, bytes::Bytes::from(body), false, extra),
    }
}

/// `_json_response` with an already-serialised body. `gzip_from` = the request headers
/// when the endpoint may gzip (0.5.2: `/library` and `/manifest` only).
pub fn json_bytes(
    code: u16,
    body: Vec<u8>,
    gzip_from: Option<&HeaderMap>,
    extra: &[(&'static str, &'static str)],
) -> Response {
    json_bytes_cached_gzip(code, body, gzip_from, extra, None)
}

/// `json.dumps(value)` (Python defaults) as a response.
pub fn json(code: u16, value: &Value) -> Response {
    json_bytes(
        code,
        pyfmt::dumps(value, JsonStyle::DEFAULT_ASCII).into_bytes(),
        None,
        &[],
    )
}

/// `{"error": message}`.
pub fn json_error(code: u16, message: &str) -> Response {
    json(code, &serde_json::json!({ "error": message }))
}

/// `_error_response`: `text/plain` (no charset), as the catalog sends it.
pub fn text(code: u16, message: &str) -> Response {
    text_with(code, message, "text/plain", &[])
}

pub fn text_with(
    code: u16,
    message: &str,
    content_type: &'static str,
    extra: &[(&'static str, &'static str)],
) -> Response {
    let mut resp = Response::new(Body::from(message.to_owned()));
    *resp.status_mut() = status(code);
    let h = resp.headers_mut();
    for (name, value) in extra {
        h.insert(*name, HeaderValue::from_static(value));
    }
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(message.len()));
    resp
}

/// `urllib.parse.unquote`: percent-decoding, invalid UTF-8 replaced.
pub fn unquote(text: &str) -> String {
    percent_encoding::percent_decode_str(text)
        .decode_utf8_lossy()
        .into_owned()
}

/// `urllib.parse.parse_qs(query).get(name, [""])[0]`: `+` is a space, blank values
/// are dropped (so `name=` reads as missing), pairs without `=` are ignored.
pub fn query_param(query: Option<&str>, name: &str) -> String {
    for pair in query.unwrap_or("").split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        if unquote(&key.replace('+', " ")) == name {
            return unquote(&value.replace('+', " "));
        }
    }
    String::new()
}

/// `Path.resolve()` (non-strict): `..`/`.` folded lexically, then the longest
/// existing prefix canonicalised (symlinks followed), the rest appended. `None` for a
/// path the OS cannot represent (a NUL byte: Python's `ValueError`).
pub fn resolve(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return None;
    }
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::CurDir => {}
            other => lexical.push(other.as_os_str()),
        }
    }
    let mut existing = lexical.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(real) = bunko_store::fs::canonicalize(&existing) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Some(out);
        }
        match (
            existing.file_name().map(|n| n.to_os_string()),
            existing.parent().map(Path::to_path_buf),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return Some(lexical),
        }
    }
}

/// `is_within_path(path, base)` on resolved paths.
pub fn is_within(path: &Path, base: &Path) -> bool {
    path.starts_with(base)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
mod tests {
    use super::*;

    #[test]
    fn query_parsing() {
        assert_eq!(query_param(Some("name=Dr+Stone"), "name"), "Dr Stone");
        assert_eq!(query_param(Some("name=Dr%20Stone&x=1"), "name"), "Dr Stone");
        assert_eq!(query_param(Some("name=&name=b"), "name"), "b");
        assert_eq!(query_param(Some("name"), "name"), "");
        assert_eq!(query_param(None, "name"), "");
        assert_eq!(
            query_param(Some("series=%E6%97%A5&volume=v%261"), "volume"),
            "v&1"
        );
    }

    #[test]
    fn resolving() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(base.join("a")).unwrap();
        assert_eq!(resolve(&base.join("a/../a/x")).unwrap(), base.join("a/x"));
        assert!(!is_within(&resolve(&base.join("../etc")).unwrap(), &base));
        assert!(resolve(Path::new("/tmp/a\0b")).is_none());
    }

    #[test]
    fn json_shapes() {
        let r = json(200, &serde_json::json!({"a": "日", "b": [1, 2.0]}));
        assert_eq!(r.headers()["content-type"], "application/json");
    }

    /// S22: `json_bytes_cached_gzip` produces byte-identical headers and bodies to
    /// `json_bytes` across 511/512/1023-byte thresholds and mixed-case `Accept-Encoding`,
    /// reuses cached gzip bytes on an exact match, and updates immediately on any change.
    #[tokio::test]
    async fn cached_gzip_matches_json_bytes_across_thresholds_and_updates() {
        use http_body_util::BodyExt as _;

        let cache = parking_lot::Mutex::new(None);
        for len in [511usize, 512, 1023, 4096] {
            let payload = format!(r#"{{"pad":"{}"}}"#, "a".repeat(len - 10)).into_bytes();
            assert_eq!(payload.len(), len);
            for ae in [None, Some("identity"), Some("br, GzIp"), Some("GZIP")] {
                let mut headers = HeaderMap::new();
                if let Some(v) = ae {
                    headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(v).unwrap());
                }
                let expected = json_bytes(200, payload.clone(), Some(&headers), &[]);
                let first =
                    json_bytes_cached_gzip(200, payload.clone(), Some(&headers), &[], Some(&cache));
                let second =
                    json_bytes_cached_gzip(200, payload.clone(), Some(&headers), &[], Some(&cache));

                for (label, got) in [("first", first), ("second", second)] {
                    assert_eq!(got.status(), expected.status(), "{len} {ae:?} {label}");
                    assert_eq!(
                        got.headers(),
                        expected.headers(),
                        "headers mismatch {len} {ae:?} {label}"
                    );
                    let got_bytes = got.into_body().collect().await.unwrap().to_bytes();
                    let exp_bytes = json_bytes(200, payload.clone(), Some(&headers), &[])
                        .into_body()
                        .collect()
                        .await
                        .unwrap()
                        .to_bytes();
                    assert_eq!(got_bytes, exp_bytes, "body mismatch {len} {ae:?} {label}");
                }
            }
        }
        // Mutating a single byte produces fresh compressed bytes immediately.
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("GzIp"));
        let a = format!(r#"{{"pad":"{}"}}"#, "x".repeat(600)).into_bytes();
        let b = format!(r#"{{"pad":"{}y"}}"#, "x".repeat(599)).into_bytes();
        let ra = json_bytes_cached_gzip(200, a, Some(&headers), &[], Some(&cache))
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let rb = json_bytes_cached_gzip(200, b.clone(), Some(&headers), &[], Some(&cache))
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_ne!(ra, rb);
        let exp_b = json_bytes(200, b, Some(&headers), &[])
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(rb, exp_b);
    }

    /// M2 regression test: the gzip cache cap counts BOTH the retained uncompressed key
    /// bytes and the retained compressed payload bytes (after dropping spare vector
    /// capacity), so an entry whose key alone fits under the cap but whose combined
    /// retained bytes exceed the cap is never kept in the cache.
    #[tokio::test]
    async fn cached_gzip_cap_counts_both_key_and_compressed_bytes() {
        use http_body_util::BodyExt as _;

        let cap = 1024usize;
        let cache = parking_lot::Mutex::new(None);
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));

        // 1) Fits within `cap` even when input Vec has large spare capacity.
        let mut small = Vec::with_capacity(65_536);
        small.extend_from_slice(format!(r#"{{"pad":"{}"}}"#, "a".repeat(590)).as_bytes());
        assert_eq!(small.len(), 600);
        let r_small = json_bytes_cached_gzip_with_cap(
            200,
            small.clone(),
            Some(&headers),
            &[],
            Some(&cache),
            cap,
        );
        let small_bytes = r_small.into_body().collect().await.unwrap().to_bytes();
        let exp_small = json_bytes(200, small, Some(&headers), &[])
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(small_bytes, exp_small);
        {
            let guard = cache.lock();
            let entry = guard.as_ref().expect("small entry fits under cap");
            assert!(
                entry.raw.len() + entry.gz.len() <= cap,
                "retained bytes ({} + {}) must stay within cap {cap}",
                entry.raw.len(),
                entry.gz.len()
            );
        }

        // 2) Incompressible payload: raw.len() == 800 <= cap, but raw.len() + gz.len() > cap.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut noise = String::with_capacity(790);
        for _ in 0..790 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            noise.push((b'!' + (state % 90) as u8) as char);
        }
        let noisy_raw = format!(r#"{{"pad":"{noise}"}}"#).into_bytes();
        assert_eq!(noisy_raw.len(), 800);
        let expected_gz = json_bytes(200, noisy_raw.clone(), Some(&headers), &[])
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(
            noisy_raw.len() + expected_gz.len() > cap,
            "fixture must exceed cap once compressed bytes are counted"
        );
        let got_gz =
            json_bytes_cached_gzip_with_cap(200, noisy_raw, Some(&headers), &[], Some(&cache), cap)
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
        assert_eq!(got_gz, expected_gz);
        assert!(
            cache.lock().is_none(),
            "entry exceeding combined raw + compressed cap must not be retained"
        );
    }
}
