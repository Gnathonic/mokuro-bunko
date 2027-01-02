//! Security and cache headers added to every response (0.5.2 `security_headers.py`).
//! Headers an inner handler already set are left alone.

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use http::{HeaderValue, Method, header};

const ALWAYS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "no-referrer"),
    ("x-xss-protection", "1; mode=block"),
    ("x-robots-tag", "noindex, nofollow"),
];

fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

fn is_no_cache_path(path: &str) -> bool {
    ends_with_ignore_ascii_case(path, ".mokuro")
        || ends_with_ignore_ascii_case(path, ".mokuro.gz")
        || ends_with_ignore_ascii_case(path, ".cbz")
}

pub async fn security_headers(req: Request, next: Next) -> Response {
    let no_cache_path =
        matches!(*req.method(), Method::GET | Method::HEAD) && is_no_cache_path(req.uri().path());
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    for (name, value) in ALWAYS {
        if !headers.contains_key(*name) {
            headers.insert(*name, HeaderValue::from_static(value));
        }
    }
    if !headers.contains_key(header::CACHE_CONTROL) {
        let media = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            .unwrap_or("");
        let value = if media.eq_ignore_ascii_case("application/json") {
            Some("no-store")
        } else if media.len() >= 6 && media.as_bytes()[..6].eq_ignore_ascii_case(b"image/") {
            Some("private, max-age=86400")
        } else if no_cache_path {
            Some("no-cache")
        } else {
            None
        };
        if let Some(v) = value {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(v));
        }
    }
    resp
}

/// `MOKURO_DEBUG` (any value but empty/0/false): one line per request on stderr,
/// `[REQUEST] <METHOD> <path> -> <status> (<seconds>s)` (0.5.2 `request_log.py`). The
/// time excludes body streaming, as in 0.5.2.
pub fn request_log_enabled() -> bool {
    // Decided once, as 0.5.2 did at construction.
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MOKURO_DEBUG")
            .is_ok_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false"))
    })
}

pub async fn request_log(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let started = std::time::Instant::now();
    let resp = next.run(req).await;
    eprintln!(
        "[REQUEST] {method} {path} -> {} ({:.3}s)",
        resp.status().as_u16(),
        started.elapsed().as_secs_f64()
    );
    resp
}

/// Refuse request paths whose percent-decoded form has a `..` segment, a NUL byte,
/// invalid UTF-8 or, on Windows, a `\` (400, [`bunko_dav::is_clean_path`]), and give a path
/// below the reader root its one form ([`bunko_dav::one_form`]). Authorisation, WebDAV and all
/// between them then see the same path for the same file, however a client writes it.
///
/// The same covers the `Destination` of a MOVE/COPY: it names a second path the
/// request writes to (a `..` there let `COPY x` with `Destination: d/../x` resolve onto
/// its own source and delete it).
pub async fn path_guard(req: Request, next: Next) -> Response {
    let dest_ok = req
        .headers()
        .get("destination")
        .is_none_or(|v| v.to_str().is_ok_and(destination_is_clean));
    let clean = path_is_clean(req.uri().path()) && dest_ok;
    let (mut parts, body) = req.into_parts();
    if !clean || !bunko_dav::one_form(&mut parts) {
        let mut resp = Response::new(axum::body::Body::from("Bad Request: invalid path"));
        *resp.status_mut() = http::StatusCode::BAD_REQUEST;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return resp;
    }
    next.run(Request::from_parts(parts, body)).await
}

/// [`path_is_clean`] for the path of a `Destination` header value.
pub fn destination_is_clean(raw: &str) -> bool {
    bunko_dav::destination_path(raw).is_some()
}

pub fn path_is_clean(raw: &str) -> bool {
    percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .is_ok_and(|decoded| bunko_dav::is_clean_path(&decoded))
}

#[cfg(test)]
mod tests {
    use super::path_is_clean;

    #[test]
    fn dotdot_and_garbage_refused() {
        assert!(path_is_clean("/mokuro-reader/Series%20A/Vol%201.cbz"));
        assert!(path_is_clean("/mokuro-reader/a..b/c.cbz"));
        assert!(!path_is_clean("/mokuro-reader/x/../Vol.cbz"));
        assert!(!path_is_clean("/mokuro-reader/x/%2e%2e/Vol.cbz"));
        assert!(!path_is_clean("/mokuro-reader/x/%2E%2E%2fVol.cbz"));
        assert!(!path_is_clean("/mokuro-reader/x/..%5cVol.cbz"));
        assert!(!path_is_clean("/a%00b"));
        assert!(!path_is_clean("/a%ff"));
        // Windows separates folders at a `\` too; elsewhere it is part of a name.
        for path in [
            "/mokuro-reader/S/.%5C/series.json",
            "/mokuro-reader/S/.\\/series.json",
            "/mokuro-reader/S/a%5cb.cbz",
        ] {
            assert_eq!(path_is_clean(path), !cfg!(windows), "{path}");
        }
    }

    /// Regression (review finding): MOVE/COPY destinations with `..` reached WebDAV.
    #[test]
    fn destinations_get_the_same_rule() {
        use super::destination_is_clean;
        assert!(destination_is_clean("/mokuro-reader/A/x.cbz"));
        assert!(destination_is_clean(
            "http://h:8080/mokuro-reader/A/x%20y.cbz?a=..#.."
        ));
        assert!(destination_is_clean("http://h"));
        assert!(!destination_is_clean("/mokuro-reader/A/B/../x.cbz"));
        assert!(!destination_is_clean(
            "http://h/mokuro-reader/A/B/%2e%2e/x.cbz"
        ));
        assert!(!destination_is_clean(
            "https://h/mokuro-reader/A/..%5cx.cbz"
        ));
        assert!(!destination_is_clean("/mokuro-reader/A/x%00.cbz"));
        assert!(!destination_is_clean("/mokuro-reader/A/x%ff.cbz"));
    }

    /// The path and the `Destination` as everything behind the guard sees them, or its refusal.
    async fn seen(path: &str, destination: &str) -> Result<(String, String), http::StatusCode> {
        use tower::ServiceExt;
        let behind = |req: super::Request| async move {
            format!(
                "{}\n{}",
                req.uri(),
                req.headers()["destination"].to_str().unwrap()
            )
        };
        let app = axum::Router::new()
            .fallback(behind)
            .layer(axum::middleware::from_fn(super::path_guard));
        let req = http::Request::builder()
            .uri(path)
            .header("destination", destination)
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        let (path, destination) = body.split_once('\n').ok_or(status)?;
        Ok((path.to_string(), destination.to_string()))
    }

    /// Everything decides by, and acts on, one form of a library path: the request's own and the
    /// one in its `Destination`.
    #[tokio::test]
    async fn a_library_path_has_one_form() {
        let file = "/mokuro-reader/S%20%232/100%25%3F.cbz";
        let folder = "/mokuro-reader/S/";
        for (sent, form) in [
            ("//mokuro-reader/S%20%232/100%25%3F.cbz", file),
            ("///mokuro-reader/S%20%232/100%25%3F.cbz", file),
            ("/./mokuro-reader/S%20%232/100%25%3F.cbz", file),
            ("/%2F%6Dokuro-reader/S%20%232/100%25%3F.cbz", file),
            ("/mokuro-reader//S%20%232/100%25%3F.cbz", file),
            ("/mokuro-reader/%2FS%20%232/100%25%3F.cbz", file),
            ("/mokuro-reader/./S%20%232/100%25%3F.cbz", file),
            ("/mokuro-reader/%2E/S%20%232/100%25%3F.cbz", file),
            ("/mokuro-reader/S%20%232//./100%25%3F.cbz", file),
            // A folder's closing slash stays, and is one.
            ("/mokuro-reader/S//", folder),
            ("/mokuro-reader/S/.", folder),
            ("/mokuro-reader/S/./", folder),
            ("//mokuro-reader/S/%2E", folder),
            ("/mokuro-reader//", "/mokuro-reader/"),
            ("/mokuro-reader/.", "/mokuro-reader/"),
            ("//mokuro-reader/%2E/", "/mokuro-reader/"),
            ("//mokuro-reader", "/mokuro-reader"),
            ("/mokuro-reader//goals.json", "/mokuro-reader/goals.json"),
        ] {
            let got = seen(sent, sent).await;
            assert_eq!(got, Ok((form.into(), form.into())), "{sent}");
            let whole = |path: &str| format!("http://library.example.com:8080{path}?x=//a/./b");
            let got = seen(&whole(sent), &whole(sent)).await;
            assert_eq!(got, Ok((whole(form), whole(form))), "{sent}");
        }
        // One that has the form, and a path of something else, is handed on as it was sent.
        for path in [
            file,
            folder,
            "/mokuro-reader",
            "/mokuro-reader/",
            "/mokuro-reader/S%2fa+b(1).cbz",
            "/mokuro-reader/.hidden/a..b.cbz",
            "/",
            "//",
            "/catalog//x/./y",
            "/Mokuro-Reader//S",
            "/mokuro-readers//S",
        ] {
            assert_eq!(seen(path, path).await, Ok((path.into(), path.into())));
        }
        // One that is too long in that form is refused.
        let long = format!("/mokuro-reader//{}", "(".repeat(40_000));
        assert_eq!(seen(&long, "/x").await, Err(http::StatusCode::BAD_REQUEST));
    }
}

/// 0.5.2 `test_security_headers.py`: volume files are revalidated every time.
#[cfg(test)]
mod cache_control_tests {
    use super::security_headers;
    use axum::Router;
    use axum::body::Body;
    use axum::response::IntoResponse;
    use http::{Request, header};
    use tower::ServiceExt;

    async fn cache_control(method: &str, path: &str, content_type: &'static str) -> Vec<String> {
        let app = Router::new()
            .fallback(move || async move {
                ([(header::CONTENT_TYPE, content_type)], "x").into_response()
            })
            .layer(axum::middleware::from_fn(security_headers));
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        resp.headers()
            .get_all(header::CACHE_CONTROL)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    /// A re-OCR rewrites `.mokuro` in place: a heuristically fresh cached copy would hand
    /// a reader the old OCR, so volume files must revalidate (the ETag keeps that a 304).
    #[tokio::test]
    async fn volume_files_are_revalidated_every_time() {
        for (path, content_type) in [
            (
                "/mokuro-reader/S/Vol%201.mokuro",
                "application/octet-stream",
            ),
            (
                "/mokuro-reader/S/Vol%201.hayai-nova.mokuro.gz",
                "application/gzip",
            ),
            ("/mokuro-reader/S/Vol%201.CBZ", "application/zip"),
        ] {
            for method in ["GET", "HEAD"] {
                assert_eq!(
                    cache_control(method, path, content_type).await,
                    ["no-cache"],
                    "{method} {path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn other_downloads_keep_no_forced_cache_control() {
        let got = cache_control(
            "GET",
            "/mokuro-reader/S/notes.txt",
            "application/octet-stream",
        )
        .await;
        assert!(got.is_empty(), "{got:?}");
    }

    #[tokio::test]
    async fn a_preflight_or_put_answer_about_a_volume_file_is_left_alone() {
        for method in ["OPTIONS", "PUT"] {
            let got = cache_control(method, "/mokuro-reader/S/Vol%201.cbz", "text/plain").await;
            assert!(got.is_empty(), "{method}: {got:?}");
        }
    }
}
