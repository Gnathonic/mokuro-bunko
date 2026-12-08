//! The real serve path on a cloud library: a Quit (the control's release flag, set by
//! the tray's menu Quit before it stops the server) writes `released` into the
//! library's marker on the way out; a stop without it (a restart for an update, a
//! signal) leaves the marker `active`.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::config::LibraryBackend;
use bunko_remote::fake::FakeBackend;
use bunko_remote::status::{LeaseEvent, MARKER_NAME, Marker, MarkerState};
use bunko_server::app::{ServeOptions, Services, serve_router};

fn config(base: std::path::PathBuf) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.server.host = "127.0.0.1".into();
    c.server.port = 0;
    c.server.serve_readers = false;
    c.registration.mode = "disabled".into();
    c.update.check = false;
    // Nothing in a test run may look for a release or install one.
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    c.analytics.enabled = false;
    c.storage.library.backend = LibraryBackend::GDrive;
    c
}

fn quick_lease(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = true;
    c.retry_base = Duration::from_millis(50);
}

/// Serve until the lease is held, then stop (as a Quit when `quit`): the marker's state.
async fn stop_and_read_marker(quit: bool) -> MarkerState {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put("mokuro-reader/Series/Vol 1.cbz", b"zip");
    bunko_server::storage::testing::register_tuned(&base, fake.clone(), Some(quick_lease));
    let services = Services::new(config(base), None, &ServeOptions::default()).unwrap();
    let storage = services.storage.clone().expect("a cloud library");
    let stop = services.stop.clone();
    let release = services.release_on_quit.clone();
    let serve = async {
        let _ = serve_router(&services, axum::Router::new()).await;
    };
    let drive = async {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let held = storage
                .fake_store()
                .and_then(|s| s.lease())
                .map(|l| l.event())
                == Some(LeaseEvent::Acquired);
            if held {
                break;
            }
            assert!(Instant::now() < until, "the lease was not held");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if quit {
            // What `Control::stop(release: true)` does before it cancels the token.
            release.store(true, Ordering::SeqCst);
        }
        stop.cancel();
    };
    tokio::join!(serve, drive);
    let node = fake
        .node_at(&format!("mokuro-reader/{MARKER_NAME}"))
        .expect("a marker");
    Marker::parse(&fake.content(&node.pid).unwrap())
        .unwrap()
        .state
}

#[tokio::test(flavor = "multi_thread")]
async fn a_quit_releases_the_library_and_a_plain_stop_does_not() {
    assert_eq!(stop_and_read_marker(true).await, MarkerState::Released);
    assert_eq!(stop_and_read_marker(false).await, MarkerState::Active);
}
