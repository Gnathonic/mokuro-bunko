//! The real serve path: it records the address it listens on, and a start that finds
//! Bunko open to others revokes the passwordless admin's tokens.

use bunko_core::{Config, Role};
use bunko_db::{TokenKind, UserStatus};
use bunko_server::app::{ServeOptions, Services, serve_router};
use std::time::{Duration, Instant};

fn config(base: std::path::PathBuf, registration: &str) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.server.host = "127.0.0.1".into();
    c.server.port = 0;
    c.server.serve_readers = false;
    c.registration.mode = registration.into();
    c.update.check = false;
    // Nothing in a test run may look for a release or install one.
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    c.analytics.enabled = false;
    c
}

/// Start, wait for the listener, stop: the token's fate.
async fn start_with(registration: &str) -> (Option<std::net::IpAddr>, bool) {
    let dir = tempfile::tempdir().unwrap();
    let services = Services::new(
        config(dir.path().join("storage"), registration),
        None,
        &ServeOptions::default(),
    )
    .unwrap();
    services
        .db
        .create_user_without_password("admin", Role::Admin, UserStatus::Active, "")
        .unwrap();
    let (token, _) = services
        .db
        .create_auth_token("admin", TokenKind::Web, "web page", None)
        .unwrap();
    let core = services.core.clone();
    let db = services.db.clone();
    let stop = services.stop.clone();
    // The server and the check run side by side in this task.
    let serve = async {
        let _ = serve_router(&services, axum::Router::new()).await;
    };
    let check = async {
        let until = Instant::now() + Duration::from_secs(30);
        while core.listener.read().is_none() {
            assert!(Instant::now() < until, "the server did not listen");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let listener = *core.listener.read();
        let kept = db.resolve_auth_token(&token).unwrap().is_some();
        stop.cancel();
        (listener, kept)
    };
    let ((), found) = tokio::join!(serve, check);
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn the_serve_path_records_its_listener_and_revokes_when_open() {
    let (listener, kept) = start_with("disabled").await;
    assert_eq!(listener, Some("127.0.0.1".parse().unwrap()));
    assert!(kept, "closed to others: the token stays");
    let (_, kept) = start_with("self").await;
    assert!(
        !kept,
        "open to registration: the passwordless admin's tokens go"
    );
}
