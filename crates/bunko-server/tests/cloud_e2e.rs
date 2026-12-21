//! A whole server on a cloud library (the in-memory `FakeBackend`), write side: an
//! un-OCR'd volume is OCR'd by this server's own processor (`FakePipeline`) and its
//! sidecar, the covers, `series.json`, `catalog.json` and the series' queue file (the
//! result in its `done`) land in the cloud folder; the lease marker appears; a store that
//! stops mid-upload resumes after a restart with exactly one copy of each result.

// Fixtures are checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::config::LibraryBackend;
use bunko_remote::Backend as _;
use bunko_remote::fake::{FakeBackend, FakeOp};
use bunko_server::admin::ocr::OcrAdmin as _;
use bunko_server::app::{ServeOptions, Services, start_library_services};
use tokio_util::sync::CancellationToken;

const ROOT: &str = "mokuro-reader";

/// A `.cbz` of `pages` small PNG pages (real images: the covers decode them).
fn cbz(pages: usize) -> Vec<u8> {
    let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..pages {
        let img = image::RgbImage::from_fn(24, 32, |x, y| {
            image::Rgb([(x * 9) as u8, (y * 7) as u8, (i * 40) as u8])
        });
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        z.start_file(format!("{:03}.png", i + 1), opts).unwrap();
        z.write_all(&png).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn mokuro(volume: &str, pages: usize) -> Vec<u8> {
    let pages: Vec<serde_json::Value> = (0..pages)
        .map(|i| {
            serde_json::json!({"img_path": format!("{:03}.png", i + 1), "img_width": 24, "img_height": 32, "blocks": []})
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "version": "0.2.5", "title": "Series", "title_uuid": "t-uuid",
        "volume": volume, "volume_uuid": format!("{volume}-uuid"), "pages": pages,
    }))
    .unwrap()
}

fn fake_library() -> Arc<FakeBackend> {
    let fake = Arc::new(FakeBackend::drive_like());
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.cbz"), &cbz(2));
    fake.reader_put(&format!("{ROOT}/Series/Vol 1.mokuro"), &mokuro("Vol 1", 2));
    fake.reader_put(&format!("{ROOT}/Series/Vol 2.cbz"), &cbz(3));
    fake
}

/// No lease (its claim waits a minute before Deferred writes may leave) and a short
/// queue-file floor; everything else as configured.
fn quick(c: &mut bunko_remote::RemoteStoreConfig) {
    c.lease = false;
    c.queue_floor = Some(Duration::from_millis(200));
    c.retry_base = Duration::from_millis(50);
}

struct FakeLocal(bunko_processor::FakePipeline);

impl bunko_server::ocr::LocalProcessorFactory for FakeLocal {
    fn start(
        &self,
        results_dir: &std::path::Path,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> bunko_server::ocr::LocalStart {
        let fake = self.0.clone();
        let results_dir = results_dir.to_path_buf();
        Box::pin(async move {
            use bunko_processor::PagePipeline;
            let info = fake.describe();
            let mut link = bunko_processor::LocalProcessor::spawn(
                Arc::new(fake),
                bunko_processor::LocalConfig { results_dir },
            );
            let finished = link.take_finished();
            Ok(bunko_server::ocr::LocalChannels {
                ops: link.ops,
                events: link.events,
                catalog: info.catalog,
                host: info.host,
                finished,
                changed: None,
            })
        })
    }
}

fn config(base: PathBuf) -> Config {
    let mut c = Config::default();
    c.storage.base_path = base;
    c.storage.library.backend = LibraryBackend::GDrive;
    c.server.serve_readers = false;
    c.ocr.autobench = false;
    c.ocr.local_processing = true;
    c.catalog.enrich_community = false;
    c
}

fn options() -> ServeOptions {
    options_paced(Duration::from_millis(5))
}

/// [`options`] with the fake OCR taking `page_delay` per page.
fn options_paced(page_delay: Duration) -> ServeOptions {
    let pipeline = bunko_processor::FakePipeline::new(bunko_processor::FakeConfig {
        engines: vec![bunko_core::engines::DEFAULT_ENGINE.into()],
        page_delay,
        overlap: 1,
        ..Default::default()
    });
    ServeOptions {
        local: Some(Arc::new(FakeLocal(pipeline))),
        // A finished job stays in the series' queue file until the metadata passes have
        // run, the start-up pass among them: 20 s after the start, 10 s after a change.
        library_policy: Some(bunko_library::DebouncePolicy {
            debounce: Duration::from_secs(1),
            startup_delay: Duration::from_secs(2),
            ..Default::default()
        }),
        ..ServeOptions::default()
    }
}

/// One running server over the cloud library at `base`.
struct Server {
    services: Services,
    stop: CancellationToken,
    running: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start(
        base: &std::path::Path,
        fake: &Arc<FakeBackend>,
        tune: Option<bunko_server::storage::testing::Tune>,
        before: impl FnOnce(&Services),
    ) -> Server {
        Server::start_with(base, fake, tune, before, options()).await
    }

    async fn start_with(
        base: &std::path::Path,
        fake: &Arc<FakeBackend>,
        tune: Option<bunko_server::storage::testing::Tune>,
        before: impl FnOnce(&Services),
        opts: ServeOptions,
    ) -> Server {
        Server::start_config(config(base.to_path_buf()), fake, tune, before, opts).await
    }

    async fn start_config(
        config: Config,
        fake: &Arc<FakeBackend>,
        tune: Option<bunko_server::storage::testing::Tune>,
        before: impl FnOnce(&Services),
        opts: ServeOptions,
    ) -> Server {
        let base = config.storage.base_path.clone();
        bunko_server::storage::testing::register_tuned(&base, fake.clone(), tune);
        let services = Services::new(config, None, &opts).unwrap();
        before(&services);
        let stop = CancellationToken::new();
        let running = start_library_services(&services, stop.clone());
        Server {
            services,
            stop,
            running,
        }
    }

    fn store(&self) -> Arc<bunko_remote::RemoteStore<FakeBackend>> {
        self.services
            .storage
            .as_ref()
            .unwrap()
            .fake_store()
            .unwrap()
            .clone()
    }

    async fn stop(self) {
        self.stop.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), self.running).await;
        self.services.ocr.stop().await;
        self.services.library.stop().await;
        drop(self.services);
    }
}

async fn eventually(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn node(fake: &FakeBackend, rel: &str) -> Option<bunko_remote::RNode> {
    fake.node_at(&format!("{ROOT}/{rel}"))
}

fn json_at(fake: &FakeBackend, rel: &str) -> Option<serde_json::Value> {
    let n = node(fake, rel)?;
    serde_json::from_slice(&fake.content(&n.pid)?).ok()
}

async fn copies(fake: &FakeBackend, dir: &str, name: &str) -> usize {
    let parent = node(fake, dir).unwrap().pid;
    fake.find_named(&parent, name).await.unwrap().0.len()
}

async fn idle(store: &Arc<bunko_remote::RemoteStore<FakeBackend>>) {
    let s = store.clone();
    let idle = bunko_core::mem::spawn_blocking(move || s.wait_outbox_idle(Duration::from_secs(30)))
        .await
        .unwrap();
    assert!(idle, "the outbox drains: {:?}", store.outbox());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unocrd_cloud_volume_is_ocrd_and_everything_lands_in_the_cloud() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    let server = Server::start(&base, &fake, Some(quick), |_| {}).await;
    let store = server.store();

    eventually(
        "the OCR result in the cloud",
        Duration::from_secs(60),
        || node(&fake, "Series/Vol 2.mokuro").is_some(),
    )
    .await;
    let sidecar = json_at(&fake, "Series/Vol 2.mokuro").unwrap();
    assert_eq!(sidecar["volume"], "Vol 2");
    assert_eq!(sidecar["pages"].as_array().map(Vec::len), Some(3));
    eventually("both covers in the cloud", Duration::from_secs(30), || {
        node(&fake, "Series/Vol 1.webp").is_some() && node(&fake, "Series/Vol 2.webp").is_some()
    })
    .await;
    assert!(
        node(&fake, "Series/Vol 1.nocover").is_none()
            && node(&fake, "Series/Vol 2.nocover").is_none()
    );

    // The metadata compile (its timers are minutes long; run a pass now).
    assert!(server.services.library.recompile_all_now().await > 0);
    idle(&store).await;
    let series = json_at(&fake, "Series/series.json").expect("series.json in the cloud");
    assert!(series.to_string().contains("Vol 2"), "{series}");
    let catalog = json_at(&fake, "catalog.json").expect("catalog.json in the cloud");
    assert!(catalog.to_string().contains("Series"), "{catalog}");

    // The series' queue file (queue file v2): nothing pending, the volume in `done`.
    // No root queue file is written.
    eventually(
        "the series' queue file with its done entry",
        Duration::from_secs(30),
        || {
            json_at(&fake, "Series/.mokuro-series-queue.json")
                .is_some_and(|q| q["done"].get("Vol 2").is_some())
        },
    )
    .await;
    let queue = json_at(&fake, "Series/.mokuro-series-queue.json").unwrap();
    assert_eq!(queue["instance_id"], store.instance_id());
    assert_eq!(queue["vols"], serde_json::json!({}), "{queue}");
    assert!(node(&fake, ".mokuro-queue.json").is_none());
    // Exactly one copy of everything Bunko wrote.
    for name in [
        "Vol 2.mokuro",
        "Vol 1.webp",
        "Vol 2.webp",
        "series.json",
        ".mokuro-series-queue.json",
    ] {
        assert_eq!(copies(&fake, "Series", name).await, 1, "{name}");
    }
    // Nothing on disk under the synthetic root.
    assert!(!server.services.core.layout.library().exists());
    server.stop().await;
}

/// A reader renames a volume straight in the cloud, the archive alone: the cover Bunko
/// made for it follows it to the new name and none is left under the old one. The
/// cover node itself moved: it was not removed and made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cover_bunko_made_follows_its_archive_renamed_in_the_cloud() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    let server = Server::start(&base, &fake, Some(quick), |_| {}).await;
    let store = server.store();
    eventually("the cover in the cloud", Duration::from_secs(30), || {
        node(&fake, "Series/Vol 1.webp").is_some()
    })
    .await;
    idle(&store).await;
    let cover = node(&fake, "Series/Vol 1.webp").unwrap().pid;

    fake.reader_rename(
        &format!("{ROOT}/Series/Vol 1.cbz"),
        &format!("{ROOT}/Series/Vol 1 renamed.cbz"),
    );
    store.feed().poll_now();
    eventually(
        "the cover under the new name only",
        Duration::from_secs(30),
        || {
            node(&fake, "Series/Vol 1.webp").is_none()
                && node(&fake, "Series/Vol 1 renamed.webp").is_some()
        },
    )
    .await;
    idle(&store).await;
    assert_eq!(copies(&fake, "Series", "Vol 1 renamed.webp").await, 1);
    assert_eq!(
        node(&fake, "Series/Vol 1 renamed.webp").map(|n| n.pid),
        Some(cover),
        "the same node, moved"
    );
    server.stop().await;
}

/// The marker lease: claimed after the first sync, in the cloud root (§9.2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lease_marker_appears_in_the_cloud() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    let server = Server::start(&base, &fake, None, |_| {}).await;
    let store = server.store();
    eventually("the lease marker", Duration::from_secs(30), || {
        json_at(&fake, ".mokuro-bunko.json").is_some()
    })
    .await;
    let marker = json_at(&fake, ".mokuro-bunko.json").unwrap();
    assert_eq!(marker["instance_id"], store.instance_id());
    assert_eq!(marker["kind"], "mokuro-bunko");
    server.stop().await;
}

/// The store stops right after the provider took the OCR result's bytes, before it
/// recorded the commit (a crash between UPLOADING and COMMITTED); after a restart the
/// outbox reconciles it: every result is in the cloud exactly once, and the volume is
/// not OCR'd again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_mid_upload_resumes_with_one_copy_of_each_result() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    let watched = fake.clone();
    let server = Server::start(&base, &fake, Some(quick), move |services| {
        let store = services.storage.as_ref().unwrap().fake_store().unwrap();
        store.set_failpoint(Some(Arc::new(move |at: &str| {
            at == "uploaded"
                && watched
                    .upload_log()
                    .last()
                    .is_some_and(|n| n == "Vol 2.mokuro")
        })));
    })
    .await;
    let store = server.store();
    eventually(
        "the store to stop mid-upload",
        Duration::from_secs(60),
        || store.crashed(),
    )
    .await;
    assert_eq!(
        copies(&fake, "Series", "Vol 2.mokuro").await,
        1,
        "the bytes were taken"
    );
    let failures = server.services.ocr.ask(|s| s.failures.len()).await.unwrap();
    assert_eq!(failures, 0);
    drop(store);
    server.stop().await;

    let server = Server::start(&base, &fake, Some(quick), |_| {}).await;
    eventually(
        "the covers after the restart",
        Duration::from_secs(60),
        || node(&fake, "Series/Vol 1.webp").is_some() && node(&fake, "Series/Vol 2.webp").is_some(),
    )
    .await;
    idle(&server.store()).await;
    for name in ["Vol 2.mokuro", "Vol 1.webp", "Vol 2.webp"] {
        assert_eq!(copies(&fake, "Series", name).await, 1, "{name}");
    }
    // The queue file is republished every few seconds: a fresh write of it may be
    // in flight whenever this looks.
    assert!(
        server
            .store()
            .outbox()
            .iter()
            .filter(|o| o.origin != "status")
            .all(|o| o.state == "COMMITTED" || o.state == "CONFIRMED"),
        "{:?}",
        server.store().outbox()
    );
    let lib = server.services.core.layout.library();
    let meta = bunko_store::fs::metadata(lib.join("Series/Vol 2.mokuro")).unwrap();
    assert!(meta.own(), "the reconciled upload is Bunko's own version");
    // Not OCR'd again: the volume owes nothing.
    let owed = server
        .services
        .ocr
        .ask(|s| s.owed.volumes.contains_key("Series/Vol 2.cbz"))
        .await
        .unwrap();
    assert!(!owed);
    server.stop().await;
}

/// No metadata pass runs before first adoption (§9.4) ends: while the series.json
/// submissions cannot be read the library services wait (a pass would compile the
/// series on top of a version not read yet), then they start, and the compiled
/// series.json keeps the facts it was adopted with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_metadata_passes_wait_for_first_adoption() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use bunko_remote::BErr;
    use bunko_remote::fake::FakeOp;

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    fake.reader_put(
        &format!("{ROOT}/Series/series.json"),
        br#"{"version":2,"series_title":"Series","updated_at":"2026-01-01T00:00:00.000Z","external_ids":{"anilist":4242},"titles":{"english":"The Series"},"volumes":[]}"#,
    );
    // Every content read fails while the gate is shut.
    let gate = Arc::new(AtomicBool::new(true));
    {
        let (gate, weak) = (gate.clone(), Arc::downgrade(&fake));
        fake.set_call_hook(Some(Arc::new(move |op| {
            if op == FakeOp::Read
                && gate.load(Ordering::SeqCst)
                && let Some(fake) = weak.upgrade()
            {
                fake.fail_next(FakeOp::Read, BErr::Transient("gated".into()));
            }
        })));
    }
    let server = Server::start(&base, &fake, Some(quick), |_| {}).await;
    let store = server.store();
    let s = store.clone();
    let steady = bunko_core::mem::spawn_blocking(move || s.wait_steady(Duration::from_secs(30)))
        .await
        .unwrap();
    assert!(steady);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!store.adopted());
    assert!(
        !server.services.library.is_started(),
        "the library services wait for first adoption"
    );

    gate.store(false, Ordering::SeqCst);
    eventually(
        "first adoption and the library services",
        Duration::from_secs(60),
        || store.adopted() && server.services.library.is_started(),
    )
    .await;
    server.services.library.recompile_all_now().await;
    idle(&store).await;
    let series = json_at(&fake, "Series/series.json").expect("series.json in the cloud");
    assert_eq!(series["external_ids"]["anilist"], 4242, "{series}");
    assert!(series.to_string().contains("Vol 1"), "{series}");
    assert!(store.conflicts().is_empty(), "{:?}", store.conflicts());
    fake.set_call_hook(None);
    server.stop().await;
}

/// No lease; D19 trips on a handful of removals so a test can make the store Suspect.
fn touchy(c: &mut bunko_remote::RemoteStoreConfig) {
    quick(c);
    c.suspect_min_removals = 3;
}

/// A cloud folder that lost its last archive loses its `series.json` too, but only
/// while the store is `Online` (X16): mid full sync, or while removals wait to be
/// confirmed (Suspect), a folder may only look empty. Bunko's own version goes for
/// good; a version someone else wrote goes to the provider trash, never deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_emptied_cloud_folder_retires_its_series_file_only_while_online() {
    use std::sync::atomic::{AtomicBool, Ordering};

    use bunko_store::{Health, LibraryStore as _};

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    fake.reader_put(&format!("{ROOT}/Gone/Gone 1.cbz"), &cbz(1));
    // A reader's series.json in a folder with no volume: its facts are kept (D18).
    fake.reader_put(
        &format!("{ROOT}/Foreign/series.json"),
        br#"{"version":2,"series_title":"Foreign","updated_at":"2026-01-01T00:00:00.000Z","external_ids":{"anilist":7},"volumes":[]}"#,
    );
    for i in 0..10 {
        fake.reader_put(&format!("{ROOT}/Other/f{i}.jpg"), b"x");
    }
    // Lets the test hold a full sync open: every listed node waits while set.
    let hold = Arc::new(AtomicBool::new(false));
    {
        let hold = hold.clone();
        fake.set_list_hook(Some(Arc::new(move |_| {
            while hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        })));
    }
    let server = Server::start(&base, &fake, Some(touchy), |_| {}).await;
    let store = server.store();
    eventually(
        "first adoption and the library services",
        Duration::from_secs(60),
        || store.adopted() && server.services.library.is_started(),
    )
    .await;
    // The Foreign file is foreign: Bunko never wrote a version of it, so it is
    // compiled nowhere and an Online pass trashes it at once.
    let foreign = node(&fake, "Foreign/series.json").unwrap().pid;
    server.services.library.recompile_all_now().await;
    idle(&store).await;
    let own = node(&fake, "Gone/series.json")
        .expect("Gone/series.json compiled")
        .pid;
    eventually(
        "the foreign orphan is trashed",
        Duration::from_secs(10),
        || node(&fake, "Foreign/series.json").is_none(),
    )
    .await;
    assert!(
        fake.trashed_log().contains(&foreign),
        "{:?}",
        fake.trashed_log()
    );
    assert!(!fake.deleted_log().contains(&foreign));

    // Gone loses its last archive, then the store turns Suspect.
    fake.reader_delete(&format!("{ROOT}/Gone/Gone 1.cbz"));
    store.feed().poll_now();
    eventually("the index sees the delete", Duration::from_secs(10), || {
        node(&fake, "Gone/Gone 1.cbz").is_none()
            && !bunko_store::fs::exists(base.join("library/Gone/Gone 1.cbz"))
    })
    .await;
    for i in 0..10 {
        fake.reader_delete(&format!("{ROOT}/Other/f{i}.jpg"));
    }
    store.feed().poll_now();
    eventually("suspect", Duration::from_secs(10), || {
        store.health() == Health::Suspect
    })
    .await;
    server.services.library.recompile_all_now().await;
    assert!(
        node(&fake, "Gone/series.json").is_some(),
        "retired while Suspect"
    );

    // Confirmed straight into a full sync, held open. The cursor is lost first, so
    // the feed's next call after applying the removals falls into the full sync: no
    // Online window in which a background pass (the Gone batch, the startup pass)
    // could retire the file before the gate is checked.
    hold.store(true, Ordering::SeqCst);
    fake.lose_cursor();
    store.feed().confirm_suspect();
    eventually("a full sync", Duration::from_secs(20), || {
        matches!(store.health(), Health::Syncing { .. })
    })
    .await;
    server.services.library.recompile_all_now().await;
    assert!(
        node(&fake, "Gone/series.json").is_some(),
        "retired mid full sync"
    );
    hold.store(false, Ordering::SeqCst);
    eventually("online again", Duration::from_secs(20), || {
        store.health() == Health::Online
    })
    .await;

    server.services.library.recompile_all_now().await;
    idle(&store).await;
    assert!(node(&fake, "Gone/series.json").is_none());
    assert!(node(&fake, "Gone").is_some(), "the folder stays");
    // Bunko's own version may go for good; anything else only to the trash.
    let gone = fake.deleted_log().contains(&own) || fake.trashed_log().contains(&own);
    assert!(gone, "{:?} {:?}", fake.deleted_log(), fake.trashed_log());
    let catalog = json_at(&fake, "catalog.json").unwrap();
    assert!(!catalog.to_string().contains("\"Gone\""), "{catalog}");
    assert!(store.conflicts().is_empty(), "{:?}", store.conflicts());
    fake.set_list_hook(None);
    server.stop().await;
}

/// Regression (§5.3 poll cadence): OCR running on a cloud library keeps its change
/// feed at the active interval (Drive: 30 s) instead of the idle 5 min, and the admin
/// storage status says why. Nothing noted OCR work before, so the feed stayed idle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ocr_running_turns_the_cloud_feed_to_its_active_interval() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    // Vol 2 (3 pages) takes about 6 s to OCR: the claim is in flight for a few ticks.
    let server = Server::start_with(
        &base,
        &fake,
        Some(quick),
        |_| {},
        options_paced(Duration::from_secs(2)),
    )
    .await;
    let store = server.store();
    eventually("OCR noted on the feed", Duration::from_secs(60), || {
        store
            .poll_cadence()
            .because
            .contains(&bunko_store::Activity::Ocr)
    })
    .await;
    assert!(
        node(&fake, "Series/Vol 2.mokuro").is_none(),
        "noted while the claim runs, not after"
    );
    let c = store.poll_cadence();
    assert!(c.active && !c.push, "{c:?}");
    assert_eq!(c.every, Duration::from_secs(30), "Drive's active interval");
    let storage = server.services.storage.clone().unwrap();
    let st = bunko_core::mem::spawn_blocking(move || storage.status_json())
        .await
        .unwrap();
    assert_eq!(st["poll"]["every_s"], 30, "{st}");
    assert_eq!(st["poll"]["active"], true, "{st}");
    assert!(
        st["poll"]["because"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("ocr")),
        "{st}"
    );
    eventually(
        "the OCR result in the cloud",
        Duration::from_secs(60),
        || node(&fake, "Series/Vol 2.mokuro").is_some(),
    )
    .await;
    server.stop().await;
}

/// What the store keeps in its outbox folder.
fn outbox_files(base: &std::path::Path) -> usize {
    walk(base)
        .into_iter()
        .filter(|p| p.parent().and_then(|d| d.file_name()) == Some("outbox".as_ref()))
        .count()
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            out.extend(walk(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}

/// The provider refuses every sidecar for good. The volume counts as failed then, as if
/// its OCR had: one record whose attempts add up and whose waits get longer, and nothing
/// stays in the outbox. It used to count as done, so every scan read it again, and each
/// round left a dead write with its bytes.
async fn a_refused_result_is_a_failure(e: bunko_remote::BErr) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    fake.refuse_uploads(".mokuro", Some(e.clone()));
    let mut c = config(base.clone());
    c.ocr.poll_interval = 1;
    let server = Server::start_config(c, &fake, Some(quick), |_| {}, options()).await;
    let store = server.store();
    let failures = base.join(".ocr-failures.json");
    // When each attempt was made: the second follows the first after a second, the third
    // four later, the fourth sixteen.
    let mut made = std::collections::BTreeMap::new();
    eventually("three attempts on record", Duration::from_secs(30), || {
        let records: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&failures).unwrap_or_default())
                .unwrap_or_default();
        let r = &records["Series/Vol 2.cbz"];
        if let (Some(n), Some(at)) = (r["attempts"].as_i64(), r["last_attempt_at"].as_f64()) {
            made.insert(n, at);
        }
        made.contains_key(&3)
    })
    .await;
    assert!(made.len() <= 3, "{e}: {made:?}");
    assert!(
        made[&3] - made[&2] >= 4.0,
        "{e}: the wait gets longer: {made:?}"
    );
    idle(&store).await;
    let dead = |o: &bunko_remote::outbox::OpSummary| o.dest.ends_with(".mokuro");
    assert!(!store.outbox().iter().any(dead), "{:?}", store.outbox());
    assert_eq!(outbox_files(&base), 0);
    let audit = server.services.db.list_audit_events(1000, None).unwrap();
    let told = audit.iter().filter(|a| a.action == "ocr_sidecar_refused");
    assert_eq!(told.count(), 3, "{audit:?}");

    // The provider takes it again: an admin's retry reads the volume once more.
    fake.refuse_uploads(".mokuro", None);
    let ocr = server.services.ocr.clone();
    let (_, cleared) = bunko_core::mem::spawn_blocking(move || {
        let path = ["ocr", "failures", "retry"];
        let c = Config::default();
        ocr.other(&c, &http::Method::POST, &path, "", &serde_json::json!({}))
    })
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(cleared["cleared"], 1);
    eventually("the result in the cloud", Duration::from_secs(30), || {
        node(&fake, "Series/Vol 2.mokuro").is_some()
    })
    .await;
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_the_cloud_refuses_backs_off_like_any_failure() {
    a_refused_result_is_a_failure(bunko_remote::BErr::Fatal("no".into())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_whose_name_is_taken_out_of_sight_backs_off_like_any_failure() {
    a_refused_result_is_a_failure(bunko_remote::BErr::NameConflict).await;
}

/// The provider refuses every `series.json`. One refusal is kept with its report, and
/// Bunko's own writes ask for no compile: it used to stage the file again every time the
/// refusal took it out of the listing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_series_file_is_not_written_again_and_again() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("storage");
    let fake = fake_library();
    fake.refuse_uploads("series.json", Some(bunko_remote::BErr::Fatal("no".into())));
    let opts = ServeOptions {
        library_policy: Some(bunko_library::DebouncePolicy {
            debounce: Duration::from_millis(100),
            startup_delay: Duration::from_millis(50),
            ..Default::default()
        }),
        ..options()
    };
    let server = Server::start_with(&base, &fake, Some(quick), |_| {}, opts).await;
    let store = server.store();
    eventually(
        "everything else in the cloud",
        Duration::from_secs(60),
        || {
            node(&fake, "Series/Vol 2.mokuro").is_some()
                && node(&fake, "Series/Vol 2.webp").is_some()
                && node(&fake, "Series/Vol 1.webp").is_some()
                && !store.conflicts().is_empty()
        },
    )
    .await;
    // The passes those writes asked for.
    let library = &server.services.library;
    eventually("no pass to come", Duration::from_secs(60), || {
        !library.has_pending_pass() && store.outbox_bytes() == 0
    })
    .await;
    for _ in 0..3 {
        library.recompile_all_now().await;
    }
    idle(&store).await;
    let before = fake.calls(FakeOp::Upload);
    for _ in 0..3 {
        library.recompile_all_now().await;
        idle(&store).await;
        assert!(!library.has_pending_pass(), "it asks for the next one");
    }
    assert_eq!(fake.calls(FakeOp::Upload), before, "sent again unasked");
    let refused: Vec<_> = store
        .outbox()
        .into_iter()
        .filter(|o| o.dest.ends_with("series.json"))
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(outbox_files(&base), 1);
    let told = store.conflicts();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].1, "Series/series.json");
    server.stop().await;
}
