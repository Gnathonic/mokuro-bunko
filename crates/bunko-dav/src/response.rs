//! Response builders: WsgiDAV-style status pages and the DAV error bodies (spec §8.5).

use axum::body::Body;
use http::header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use http::{Response, StatusCode};

use bunko_core::Role;

use crate::xml;

pub type Resp = Response<Body>;

/// A failed (or bodiless) outcome of a DAV method.
#[derive(Debug, Clone)]
pub struct DavError {
    pub status: StatusCode,
    pub context: String,
    /// A DAV precondition body (`no-conflicting-lock` with the conflicting hrefs).
    pub lock_conflict: Option<Vec<String>>,
    /// `Retry-After` seconds (a 503 from the library storage).
    pub retry_after: Option<u64>,
    /// The error's own message (the store's, or the operating system's for a file on this
    /// disk), for the log and for an admin's answer
    /// ([`DavError::into_response_for`]); anyone else's says `context` alone.
    pub cause: Option<String>,
}

impl DavError {
    pub fn new(status: StatusCode, context: impl Into<String>) -> Self {
        Self {
            status,
            context: context.into(),
            lock_conflict: None,
            retry_after: None,
            cause: None,
        }
    }

    pub fn status(status: StatusCode) -> Self {
        Self::new(status, "")
    }

    pub fn locked_by(hrefs: Vec<String>) -> Self {
        Self {
            status: StatusCode::LOCKED,
            context: String::new(),
            lock_conflict: Some(hrefs),
            retry_after: None,
            cause: None,
        }
    }

    /// What the log says of it: the answer's text, and the error's own message.
    pub fn log_text(&self) -> String {
        with_cause(&self.context, self.cause.as_deref())
    }

    /// The answer to a request of `role`. An admin's says the error's own message too (the
    /// folder, the address, the reason) and is not to be kept by a cache on the way.
    pub(crate) fn into_response_for(mut self, role: Role) -> Resp {
        let own = self.cause.is_some() && reads_causes(role);
        if own {
            self.context = self.log_text();
        }
        let mut resp = self.into_response();
        if own {
            set_no_store(&mut resp);
        }
        resp
    }

    pub fn into_response(self) -> Resp {
        if let Some(hrefs) = &self.lock_conflict {
            let mut body = String::from(xml::XML_DECLARATION);
            body.push_str("<D:error xmlns:D=\"DAV:\"><D:no-conflicting-lock>");
            for h in hrefs {
                body.push_str("<D:href>");
                body.push_str(&xml::escape_text(h));
                body.push_str("</D:href>");
            }
            body.push_str("</D:no-conflicting-lock></D:error>");
            return bytes_response(
                self.status,
                "application/xml; charset=utf-8",
                body.into_bytes(),
            );
        }
        let mut resp = status_page(self.status, &self.context);
        if let Some(secs) = self.retry_after {
            resp.headers_mut()
                .insert(http::header::RETRY_AFTER, HeaderValue::from(secs));
        }
        resp
    }
}

/// Whether answers to `role` say an error's own message: an admin's only.
pub(crate) fn reads_causes(role: Role) -> bool {
    role == Role::Admin
}

/// No cache keeps this answer: it says what only its asker may read.
pub(crate) fn set_no_store(resp: &mut Resp) {
    set_header(resp, "cache-control", "no-store");
}

/// `text`, and the error's own message behind it when there is one.
pub(crate) fn with_cause(text: &str, cause: Option<&str>) -> String {
    match cause {
        Some(cause) => format!("{text}: {cause}"),
        None => text.to_string(),
    }
}

pub type DavResult<T> = Result<T, DavError>;

/// `Retry-After` of a 503 whose cause named none.
pub const DEFAULT_RETRY_AFTER: u64 = 30;
/// `Retry-After` while the store waits for a new sign-in.
pub const NEEDS_AUTH_RETRY_AFTER: u64 = 300;
/// `Retry-After` of a DELETE when the storage names no wait. Mokuro Reader sends a request
/// again by itself after up to 30 s; whoever deletes something is to see that it failed.
pub const DELETE_RETRY_AFTER: u64 = 60;

impl From<std::io::Error> for DavError {
    fn from(e: std::io::Error) -> Self {
        DavError::from_io(&e)
    }
}

impl DavError {
    /// A store's errors by class (spec §3.5): a precondition 412, an outage, a quota,
    /// the lease or a lapsed sign-in 503 with `Retry-After` (never 401: the reader would
    /// blame its own login), a full store 507, a refused name 400, a folder that is not
    /// empty, or a file and folder taken for the other, 409. The answer says a fixed text;
    /// the error's own message is the `cause`.
    pub fn from_io(e: &std::io::Error) -> Self {
        use bunko_store::ErrorClass;
        let unavailable = |what: &str, after: Option<std::time::Duration>| DavError {
            retry_after: Some(after.map_or(DEFAULT_RETRY_AFTER, |d| d.as_secs().max(1))),
            ..DavError::of_store(StatusCode::SERVICE_UNAVAILABLE, what, e)
        };
        match bunko_store::classify(e) {
            ErrorClass::Conflict => DavError::of_store(
                StatusCode::PRECONDITION_FAILED,
                "the file changed in the library storage",
                e,
            ),
            ErrorClass::Unavailable { retry_after } => {
                unavailable("the library storage is unavailable", retry_after)
            }
            ErrorClass::TransferQuota { retry_after } => unavailable(
                "the library storage's transfer quota is used up",
                retry_after,
            ),
            ErrorClass::NeedsAuth => DavError {
                retry_after: Some(NEEDS_AUTH_RETRY_AFTER),
                ..DavError::of_store(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the library storage needs a new sign-in on the server",
                    e,
                )
            },
            // The store's message says which Bunko and why (`storage-lease: another
            // Bunko manages this library`, or this one still claiming it, §9.2).
            ErrorClass::LeaseHeld => DavError {
                retry_after: Some(
                    bunko_store::retry_after(e).map_or(DEFAULT_RETRY_AFTER, |d| d.as_secs().max(1)),
                ),
                ..DavError::of_lease(e, "storage-lease: another Bunko manages this library")
            },
            ErrorClass::LeaseClaiming { retry_after } => DavError {
                retry_after: Some(retry_after.map_or(DEFAULT_RETRY_AFTER, |d| d.as_secs().max(1))),
                ..DavError::of_lease(
                    e,
                    "storage-lease-claiming: this Bunko is still claiming the library",
                )
            },
            ErrorClass::StorageFull => DavError::of_store(
                StatusCode::INSUFFICIENT_STORAGE,
                // An operating system's own error is this disk's.
                if bunko_store::is_local_disk_full(e) {
                    bunko_core::no_room::TEXT
                } else if e.get_ref().is_none() {
                    "the server's disk is full"
                } else {
                    "the library storage is full"
                },
                e,
            ),
            ErrorClass::InvalidName => DavError::of_store(
                StatusCode::BAD_REQUEST,
                "the library storage does not take this name",
                e,
            ),
            _ if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                DavError::of_store(StatusCode::CONFLICT, "the folder is not empty", e)
            }
            // It was the other kind when the request came.
            _ if e.kind() == std::io::ErrorKind::IsADirectory => {
                DavError::of_store(StatusCode::CONFLICT, "this is a folder", e)
            }
            _ if e.kind() == std::io::ErrorKind::NotADirectory => {
                DavError::of_store(StatusCode::CONFLICT, "this is a file", e)
            }
            _ if e.kind() == std::io::ErrorKind::PermissionDenied => DavError::of_store(
                StatusCode::FORBIDDEN,
                "the library storage does not allow this",
                e,
            ),
            _ => DavError::of_store(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the library storage could not do this",
                e,
            ),
        }
    }

    /// An answer that says `text`, with the error's own message (the store's, or the
    /// operating system's for a library on this disk) as its `cause`.
    pub(crate) fn of_store(status: StatusCode, text: &str, e: &std::io::Error) -> Self {
        DavError {
            cause: Some(bunko_store::error_message(e)),
            ..DavError::new(status, text)
        }
    }

    /// A lease refusal's own message when it starts with the tag (a fixed text clients
    /// read), else `fallback` with the message as its `cause`.
    fn of_lease(e: &std::io::Error, fallback: &str) -> Self {
        let msg = bunko_store::error_message(e);
        if msg.starts_with("storage-lease") {
            DavError::new(StatusCode::SERVICE_UNAVAILABLE, msg)
        } else {
            DavError::of_store(StatusCode::SERVICE_UNAVAILABLE, fallback, e)
        }
    }
}

impl DavError {
    /// A failed READ of a library file. A store's conflict here is no precondition the
    /// client sent: the cloud's file changed since Bunko last listed it (a read pinned to
    /// the listed version failed; the store lists again at once), so the answer is 503
    /// with `Retry-After: 1`, never 412. Anything else as [`DavError::from_io`].
    pub fn from_read_io(e: &std::io::Error) -> Self {
        match bunko_store::classify(e) {
            bunko_store::ErrorClass::Conflict => DavError {
                retry_after: Some(1),
                ..DavError::of_store(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the file changed in the library storage; Bunko is reading it again",
                    e,
                )
            },
            _ => DavError::from_io(e),
        }
    }
}

/// WsgiDAV's status phrase table (others print `Status`).
pub fn status_text(status: StatusCode) -> String {
    let phrase = match status.as_u16() {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        415 => "Media Type Not Supported",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        424 => "Failed Dependency",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        507 => "Insufficient Storage",
        _ => "Status",
    };
    format!("{} {}", status.as_u16(), phrase)
}

/// A status answer: `204`/`304` bodiless with `Content-Length: 0`, everything else a small
/// HTML page (clients read only the status).
pub fn status_page(status: StatusCode, context: &str) -> Resp {
    if status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED {
        return empty(status);
    }
    let text = status_text(status);
    let detail = if context.is_empty() {
        text.clone()
    } else {
        format!("{text}: {}", xml::escape_text(context))
    };
    let body = format!(
        "<!DOCTYPE HTML PUBLIC \"-//W3C//DTD HTML 4.01//EN\" \"http://www.w3.org/TR/html4/strict.dtd\">\n<html><head>\n  <meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\">\n  <title>{text}</title>\n</head><body>\n  <h1>{text}</h1>\n  <p>{detail}</p>\n<hr/>\n<p>mokuro-bunko</p>\n</body></html>"
    );
    bytes_response(status, "text/html; charset=utf-8", body.into_bytes())
}

pub fn empty(status: StatusCode) -> Resp {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    resp
}

pub fn bytes_response(status: StatusCode, content_type: &'static str, body: Vec<u8>) -> Resp {
    let len = body.len();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let headers = resp.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    resp
}

pub fn set_header(resp: &mut Resp, name: &'static str, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        resp.headers_mut().insert(name, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    const OWN: &str = "the store's own <words> & \"more\" (E42)";

    /// A store's error is answered with the fixed text of its class; the store's own
    /// message is the `cause`, for the log and an admin.
    #[test]
    fn a_store_error_answers_with_a_fixed_text_and_logs_the_stores_own() {
        let kind = |k: io::ErrorKind| io::Error::new(k, OWN);
        let cases = [
            (
                bunko_store::unavailable(OWN),
                503,
                "the library storage is unavailable",
            ),
            (
                bunko_store::conflict(OWN),
                412,
                "the file changed in the library storage",
            ),
            (
                kind(io::ErrorKind::StorageFull),
                507,
                "the library storage is full",
            ),
            (
                bunko_store::local_disk_full(OWN),
                507,
                "the server's disk is full or cannot be written",
            ),
            (
                kind(io::ErrorKind::PermissionDenied),
                403,
                "the library storage does not allow this",
            ),
            (
                kind(io::ErrorKind::NotConnected),
                503,
                "the library storage needs a new sign-in on the server",
            ),
            (
                io::Error::other(OWN),
                500,
                "the library storage could not do this",
            ),
        ];
        for (e, status, text) in cases {
            let d = DavError::from_io(&e);
            assert_eq!(d.cause.as_deref(), Some(OWN), "{text}");
            assert_eq!(d.log_text(), format!("{text}: {OWN}"));
            assert_eq!((d.status.as_u16(), d.context.as_str()), (status, text));
        }
    }

    /// Only an admin's answer says the store's own message, and no cache keeps that one.
    #[tokio::test]
    async fn only_an_admin_reads_the_stores_own_message() {
        use http_body_util::BodyExt;
        for role in [
            Role::Anonymous,
            Role::Registered,
            Role::Uploader,
            Role::Editor,
            Role::Admin,
        ] {
            let resp = DavError::from_io(&bunko_store::unavailable(OWN)).into_response_for(role);
            let admin = role == Role::Admin;
            assert_eq!(resp.status().as_u16(), 503);
            assert_eq!(resp.headers()["retry-after"], "30");
            assert_eq!(resp.headers().contains_key("cache-control"), admin);
            let page = resp.into_body().collect().await.unwrap().to_bytes();
            let page = String::from_utf8(page.to_vec()).unwrap();
            assert!(page.contains("the library storage is unavailable"));
            // Escaped: a store's message is no markup.
            assert_eq!(
                page.contains(&*xml::escape_text(OWN)),
                admin,
                "{role:?}: {page}"
            );
            assert!(!page.contains("<words>"), "{role:?}: {page}");
        }
        // Without a message of the store's there is nothing to add.
        let resp = DavError::new(StatusCode::CONFLICT, "x").into_response_for(Role::Admin);
        assert!(!resp.headers().contains_key("cache-control"));
    }

    /// The lease's texts, which clients read, are answered as they are.
    #[test]
    fn the_lease_texts_are_answered_as_they_are() {
        for text in [
            "storage-lease: another Bunko manages this library",
            "storage-lease-claiming: this Bunko is claiming the library",
        ] {
            let d = DavError::from_io(&bunko_store::unavailable(text));
            assert_eq!((d.status.as_u16(), d.context.as_str()), (503, text));
        }
        // One that only holds the tag further in is said in the fixed words.
        let own = format!("{OWN} (storage-lease)");
        let d = DavError::from_io(&bunko_store::unavailable(own.as_str()));
        assert_eq!(
            d.context,
            "storage-lease: another Bunko manages this library"
        );
        assert_eq!(d.cause, Some(own));
    }

    /// An operating system's error (a library on this disk) follows the same rule.
    #[test]
    fn an_os_error_is_the_cause_of_a_fixed_text() {
        // Access denied and a full disk: Windows' codes, then everyone else's.
        let (denied, full) = if cfg!(windows) { (5, 112) } else { (13, 28) };
        for (code, status, text) in [
            (denied, 403, "the library storage does not allow this"),
            (full, 507, "the server's disk is full"),
        ] {
            let e = io::Error::from_raw_os_error(code);
            let d = DavError::from_io(&e);
            assert_eq!((d.status.as_u16(), d.context.as_str()), (status, text));
            assert_eq!(d.cause, Some(e.to_string()));
        }
        // A quota that is used up is a full disk to this user.
        let d = DavError::from_io(&io::Error::from(io::ErrorKind::QuotaExceeded));
        assert_eq!(
            (d.status.as_u16(), d.context.as_str()),
            (507, "the server's disk is full")
        );
    }

    /// A file or folder that was the other kind when the request came is no fault of the
    /// server.
    #[test]
    fn the_other_kind_is_a_conflict() {
        for kind in [
            io::ErrorKind::IsADirectory,
            io::ErrorKind::NotADirectory,
            io::ErrorKind::DirectoryNotEmpty,
        ] {
            let d = DavError::from_io(&io::Error::new(kind, "S/v.cbz"));
            assert_eq!(d.status.as_u16(), 409, "{kind}");
        }
    }
}
