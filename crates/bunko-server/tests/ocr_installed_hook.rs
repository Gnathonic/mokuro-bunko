//! A sidecar OCR installs asks for its series' recompile through the hook
//! `Services::new` gives the OCR control, which holds the library weakly. Asked for
//! directly here: no file is written, so the file watcher cannot stand in for it.

use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_library::DebouncePolicy;
use bunko_server::app::{ServeOptions, Services};

async fn until(what: &str, done: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "still waiting: {what}");
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_sidecar_asks_for_its_series_recompile() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Config::default();
    c.storage.base_path = dir.path().join("storage");
    c.update.check = false;
    c.update.auto = false;
    c.ocr.local_processing = false;
    c.ocr.autobench = false;
    c.catalog.enrich_community = false;
    let opts = ServeOptions {
        // The startup pass at once; a series' own recompile stays armed for the test.
        library_policy: Some(DebouncePolicy {
            startup_delay: Duration::ZERO,
            debounce: Duration::from_secs(600),
            max_debounce: Duration::from_secs(600),
            ..Default::default()
        }),
        ..Default::default()
    };
    let services = Services::new(c, None, &opts).unwrap();
    let library = services.library.clone();
    library.start();
    // The startup pass makes every series pending: it has to be over first.
    until("the startup pass", || {
        library.passes_run() > 0 && !library.has_pending_pass()
    })
    .await;
    assert!(!library.series_regeneration_pending("Series"));

    let volume = services.core.layout.library().join("Series/Vol 1.cbz");
    services.ocr.upgrade().facts.sidecar_installed(&volume);
    until("the recompile of the volume's series", || {
        library.series_regeneration_pending("Series")
    })
    .await;
    assert!(!library.series_regeneration_pending("Other"));
    library.stop().await;
}
