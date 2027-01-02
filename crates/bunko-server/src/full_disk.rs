//! The disk that holds the storage folder (database, accounts, log) is full: Bunko looks
//! every [`LOOK_EVERY`] and, until there is room again, serves reads and deletes only.
//! Background work goes on, but no new OCR work is handed out.

use crate::core::Core;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use bunko_remote::disk::{DiskSpace, OsDisk, Space};
use bunko_remote::room::SIZED_MIN;
use http::{HeaderValue, Method, StatusCode, header};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// What people read about a full disk.
pub mod words {
    /// A browser's page.
    pub const PAGE: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta http-equiv="refresh" content="30">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Server disk full | Mokuro Bunko</title>
<style>:root{color-scheme:light dark}body{font:1rem/1.5 system-ui,sans-serif;max-width:40rem;margin:0 auto;padding:2rem}</style></head>
<body><h1>The server's disk is full</h1>
<p>You can still read your volumes.</p>
<p>Free up space on the server's disk. If your library is on that disk, deleting volumes in Mokuro Reader also helps.</p>
<p>Bunko resumes automatically when there's enough space. This page refreshes on its own.</p>
<p>For server admins: Bunko's log names the affected folder.</p>
</body></html>
"#;
    /// The answer to a request that is refused.
    pub const REFUSED: &str = "The server's disk is full. Try again when there's enough space.";
    pub const LOG_FULL: &str = "The disk that holds {folder} is full ({free} free) or Bunko has \
         reached its disk quota. Free up space or raise the quota.";
    pub const LOG_OVER: &str =
        "The disk that holds {folder} has enough space again. Bunko has resumed normal operation.";
    /// The start's warning, before Bunko tries to open the database.
    pub const LOG_START: &str = "The disk is full or the disk quota has been reached. There's no \
         room for a new file in {folders}. Bunko will try to start.";
    pub const NO_START: &str = "Bunko can't start because the disk that holds {folder} is full or \
         the disk quota has been reached. Free up space and start Bunko again.";
}

/// The time between two looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);
/// Less free room than this is a full disk, or than a 20th of a small one.
const FEW: u64 = 16 << 20;

/// [`Core::full_disk`].
pub struct FullDisk {
    folder: PathBuf,
    /// The OCR scheduler reads it too.
    pub(crate) full: Arc<AtomicBool>,
    /// What a look sees, in tests: the free room, and why the test write failed.
    #[cfg(test)]
    sees: parking_lot::Mutex<Option<(Option<Space>, Option<io::ErrorKind>)>>,
}

impl FullDisk {
    pub(crate) fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            full: Arc::default(),
            #[cfg(test)]
            sees: Default::default(),
        }
    }

    pub fn is_full(&self) -> bool {
        self.full.load(Ordering::SeqCst)
    }

    /// Why Bunko does not start.
    pub fn no_start(&self) -> String {
        self.say(words::NO_START)
    }

    fn say(&self, text: &str) -> String {
        text.replace("{folder}", &self.folder.display().to_string())
    }

    /// One look; a change is logged. Blocking.
    pub fn look(&self) {
        let (space, wrote) = self.see();
        let was = self.is_full();
        let now = full(was, space, &wrote);
        self.full.store(now, Ordering::SeqCst);
        if now && !was {
            let free = space.map_or("? KB".into(), |s| format!("{} KB", s.available / 1024));
            tracing::error!("{}", self.say(&words::LOG_FULL.replace("{free}", &free)));
        } else if was && !now {
            tracing::info!("{}", self.say(words::LOG_OVER));
        }
    }

    fn see(&self) -> (Option<Space>, io::Result<()>) {
        #[cfg(test)]
        if let Some((space, e)) = *self.sees.lock() {
            return (space, e.map_or(Ok(()), |e| Err(e.into())));
        }
        (
            OsDisk.space(&self.folder).ok(),
            bunko_core::storage::probe_room(&self.folder),
        )
    }
}

/// Is the disk full, by its room (`None`, or a size too small to be true: it does not say) and
/// a test write? One that `was` full needs twice the room and a write that works.
fn full(was: bool, space: Option<Space>, wrote: &io::Result<()>) -> bool {
    let few = |s: Space| FEW.min(s.total / 20) * if was { 2 } else { 1 };
    space.is_some_and(|s| s.total >= SIZED_MIN && s.available < few(s))
        || wrote
            .as_ref()
            .is_err_and(|e| was || bunko_remote::disk::no_space(e))
}

/// Looks until `stop`. The first is [`Services::new`](crate::app::Services::new)'s.
pub async fn watch(core: Core, stop: CancellationToken) {
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(LOOK_EVERY) => {}
        }
        let core = core.clone();
        if let Err(e) = bunko_core::mem::spawn_blocking(move || core.full_disk.look()).await {
            tracing::warn!("Looking at the free disk space: {e}");
        }
    }
}

/// While the disk is full: a page a person opens is [`words::PAGE`], reads and the library's
/// deletes (they make room) go on, a sign-out is tried (ending a session needs next to no
/// room), and anything else is refused before it touches anything.
pub async fn middleware(State(core): State<Core>, req: Request, next: Next) -> Response {
    if !core.full_disk.is_full() || req.uri().path() == "/api/health" {
        return next.run(req).await;
    }
    let path = percent_encoding::percent_decode_str(req.uri().path()).decode_utf8_lossy();
    let html = |v: &HeaderValue| v.to_str().is_ok_and(|v| v.contains("text/html"));
    let library = crate::app::is_reader_path(&path);
    if req.method() == Method::GET
        && !library
        && req.headers().get(header::ACCEPT).is_some_and(html)
    {
        return page();
    }
    let goes_on = match req.method().as_str() {
        "GET" | "HEAD" | "OPTIONS" | "PROPFIND" => true,
        "DELETE" => library || path == "/login/api/token",
        _ => false,
    };
    if goes_on {
        return next.run(req).await;
    }
    let mut resp = crate::accounts::json_error(507, words::REFUSED);
    if req.method() != Method::PUT {
        return resp;
    }
    resp.extensions_mut()
        .insert(bunko_dav::RefusalDetail(words::REFUSED));
    bunko_dav::put_refusal_verdict(&path, resp)
}

/// Anybody can open it, so it does not name the folder; the log does.
fn page() -> Response {
    let mut resp = Response::new(Body::from(words::PAGE));
    *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{ServeOptions, Services, assemble_all, serve_router};
    use axum::Router;
    use bunko_core::Role;

    const NO_ROOM: Option<io::ErrorKind> = Some(io::ErrorKind::StorageFull);

    fn space(total: u64, available: u64) -> Option<Space> {
        Some(Space { total, available })
    }

    #[test]
    fn what_a_full_disk_is() {
        use io::ErrorKind::{PermissionDenied, QuotaExceeded, StorageFull};
        const BIG: u64 = 1 << 40;
        const SMALL: u64 = 100 << 20;
        let few = 5 << 20;
        for (space, wrote, fills, stays) in [
            (space(BIG, FEW - 1), None, true, true),
            (space(BIG, FEW), None, false, true),
            (space(BIG, 2 * FEW - 1), None, false, true),
            (space(BIG, 2 * FEW), None, false, false),
            (space(SMALL, few - 1), None, true, true),
            (space(SMALL, few), None, false, true),
            (space(SMALL, 2 * few), None, false, false),
            // A quota is used up.
            (space(BIG, BIG), Some(QuotaExceeded), true, true),
            (space(BIG, BIG), Some(PermissionDenied), false, true),
            // The disk does not say its free room.
            (None, None, false, false),
            (space(4096, 0), None, false, false),
            (None, Some(StorageFull), true, true),
        ] {
            let wrote = wrote.map_or(Ok(()), |e| Err(e.into()));
            let says = (full(false, space, &wrote), full(true, space, &wrote));
            assert_eq!(says, (fills, stays), "{space:?} {wrote:?}");
        }
    }

    /// A server with the admin `alice` and one volume.
    fn server(dir: &std::path::Path) -> (Services, ServeOptions) {
        let mut config = bunko_core::Config::default();
        config.storage.base_path = dir.join("storage");
        config.server.host = "127.0.0.1".into();
        config.server.port = 0;
        config.update.check = false;
        config.update.auto = false;
        config.ocr.local_processing = false;
        config.ocr.autobench = false;
        config.catalog.enrich_community = false;
        let series = config.storage.layout().library().join("S");
        let opts = ServeOptions::default();
        let services = Services::new(config, None, &opts).unwrap();
        bunko_store::fs::create_dir_all(&series).unwrap();
        bunko_store::fs::write(series.join("v.cbz"), b"a volume").unwrap();
        let active = bunko_db::UserStatus::Active;
        services
            .db
            .create_user("alice", "alice-password", Role::Admin, active, "")
            .unwrap();
        (services, opts)
    }

    async fn ask(app: &Router, method: &str, path: &str, accept: &str) -> (u16, String) {
        use base64::Engine as _;
        let login = base64::engine::general_purpose::STANDARD.encode("alice:alice-password");
        ask_as(app, &format!("Basic {login}"), method, path, accept).await
    }

    async fn ask_as(
        app: &Router,
        login: &str,
        method: &str,
        path: &str,
        accept: &str,
    ) -> (u16, String) {
        let req = http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", login)
            .header("origin", "http://localhost:3000")
            .header("accept", accept)
            .header("depth", "0")
            .body(Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
        let status = resp.status().as_u16();
        if status == 507 {
            // The network port's: the desktop app's pages have no other site to answer.
            let cors = resp.headers().contains_key("access-control-allow-origin");
            assert_eq!(cors, path != "/setup/api/complete", "{path}");
        }
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20).await;
        (status, String::from_utf8_lossy(&body.unwrap()).into_owned())
    }

    #[tokio::test]
    async fn a_full_disk_is_said_and_only_reads_and_deletes_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let (services, opts) = server(dir.path());
        let library = services.core.layout.library();
        let app = assemble_all(&services, &opts);
        let disk = &services.core.full_disk;
        assert!(!disk.is_full());
        let health: serde_json::Value =
            serde_json::from_str(&ask(&app.main, "GET", "/api/health", "*/*").await.1).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health.get("disk_full"), None);

        let db = &services.db;
        let kind = bunko_db::TokenKind::Reader;
        let (token, _) = db.create_auth_token("alice", kind, "", None).unwrap();

        *disk.sees.lock() = Some((None, NO_ROOM));
        disk.look();
        // The desktop app's pages, while they are the app's.
        let in_app = |on| services.core.app_interface.store(on, Ordering::SeqCst);
        assert_eq!(ask(&app.app, "GET", "/", "text/html").await.0, 410);
        for (router, path) in [(&app.main, "/"), (&app.main, "/_admin"), (&app.app, "/")] {
            in_app(std::ptr::eq(router, &app.app));
            let (status, page) = ask(router, "GET", path, "text/html,*/*").await;
            assert_eq!(status, 503, "{path}");
            let folder = dir.path().display().to_string();
            assert!(!page.contains(&folder), "anybody can read it: {page}");
            assert!(page.contains("Mokuro Reader"), "{page}");
        }
        assert_eq!(
            ask(&app.app, "POST", "/setup/api/complete", "*/*").await.0,
            507
        );
        in_app(false);
        for (method, path, want) in [
            ("GET", "/mokuro-reader/S/v.cbz", 200),
            ("HEAD", "/mokuro-reader/S/v.cbz", 200),
            ("OPTIONS", "/mokuro-reader/", 200),
            ("PROPFIND", "/mokuro-reader/S", 207),
            ("POST", "/login/api/token", 507),
            ("MKCOL", "/mokuro-reader/T", 507),
            ("MOVE", "/mokuro-reader/S/v.cbz", 507),
            ("PUT", "/mokuro-reader/S/w.cbz", 507),
            ("PUT", "/mokuro-reader/S/series.json", 507),
            // Of an account, not of a file.
            ("DELETE", "/_admin/api/users/alice", 507),
        ] {
            // A browser that opens a volume's link gets the volume.
            let (status, body) = ask(&app.main, method, path, "text/html,*/*").await;
            assert_eq!(status, want, "{method} {path}: {body}");
            assert_eq!(body.contains(words::REFUSED), want == 507, "{body}");
            if path.ends_with("w.cbz") {
                assert!(body.contains(r#""reason": "disk-full""#), "{body}");
            }
        }
        assert!(!bunko_store::fs::exists(library.join("T")));
        assert!(!bunko_store::fs::exists(library.join("S/w.cbz")));
        // A sign-out ends the session.
        let session = || db.resolve_auth_token(&token).unwrap();
        assert!(session().is_some());
        let login = format!("Bearer {token}");
        let (status, body) = ask_as(&app.main, &login, "DELETE", "/login/api/token", "*/*").await;
        assert_eq!(status, 200, "{body}");
        assert!(session().is_none());
        // A browser reads it too.
        let (status, health) = ask(&app.main, "GET", "/api/health", "text/html").await;
        let health: serde_json::Value = serde_json::from_str(&health).unwrap();
        assert_eq!(
            (status, &health["status"], &health["disk_full"]),
            (200, &"degraded".into(), &true.into())
        );
        let (status, body) = ask(&app.main, "DELETE", "/mokuro-reader/S/v.cbz", "*/*").await;
        assert_eq!(status, 204, "{body}");
        assert!(!bunko_store::fs::exists(library.join("S/v.cbz")));

        *disk.sees.lock() = Some((None, None));
        disk.look();
        assert_eq!(
            ask(&app.main, "MKCOL", "/mokuro-reader/T", "*/*").await.0,
            201
        );
        assert_ne!(ask(&app.main, "GET", "/", "text/html").await.0, 503);
    }

    /// A running server sees by itself that its disk filled, and that there is room again.
    /// Meanwhile it hands out no OCR work: the results could not be saved.
    #[tokio::test(start_paused = true)]
    async fn a_running_server_looks_again() {
        let dir = tempfile::tempdir().unwrap();
        let (services, opts) = server(dir.path());
        let app = assemble_all(&services, &opts).main;
        let (core, stop) = (services.core.clone(), services.stop.clone());
        let looks = async {
            for (sees, now) in [(NO_ROOM, true), (None, false)] {
                *core.full_disk.sees.lock() = Some((None, sees));
                tokio::time::sleep(LOOK_EVERY * 3).await;
                assert_eq!(core.full_disk.is_full(), now);
                let ocr = &services.ocr;
                let hold = ocr.ask_blocking(LOOK_EVERY, |s| s.storage_hold()).unwrap();
                assert_eq!(hold, now.then_some("storage-disk-low"));
            }
            stop.cancel();
        };
        let (served, ()) = tokio::join!(serve_router(&services, app), looks);
        served.unwrap();
    }
}
