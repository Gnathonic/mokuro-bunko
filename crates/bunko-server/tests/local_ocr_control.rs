//! This server's OCR as `OcrControl` drives it: its registration when a later worker
//! says it runs something else, and starts and stops that race each other. The workers
//! run in-process (`InProcessSpawner`) over the fake engine, or the factory is a fake
//! whose start a test steps through.
//!
//! Real time throughout (the scheduler thread's questions time out on paused time); a
//! wait is a poll for a condition, and an interleaving a test needs is made to happen
//! (a gate in the start), not hoped for.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_db::{Database, DbOptions};
use bunko_processor::worker::host::{HostOptions, Spawn};
use bunko_processor::worker::in_process::{self, InProcessSpawner};
use bunko_processor::{BenchConfig, FakeConfig, FakePipeline};
use bunko_server::backend::DbAuthBackend;
use bunko_server::core::Core;
use bunko_server::ocr::{
    DavLocks, FileFacts, LocalChannels, LocalProcessorFactory, LocalStart, OcrControl, OcrDeps,
};
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

/// An OCR control whose local processor comes from `factory`, local processing on.
fn local_ocr(dir: &Path, factory: Arc<dyn LocalProcessorFactory>) -> (Core, OcrControl) {
    let mut config = Config::default();
    config.storage.base_path = dir.join("storage");
    config.ocr.autobench = false;
    config.ocr.local_processing = true;
    config.ocr.concurrency = 1;
    config.ocr.poll_interval = 1;
    let layout = config.storage.layout();
    layout.ensure_directories().unwrap();
    let db = Arc::new(
        Database::open_with(
            layout.database(),
            &DbOptions {
                bcrypt_cost: 4,
                ..DbOptions::default()
            },
        )
        .unwrap(),
    );
    let backend = Arc::new(DbAuthBackend::new(db.clone(), layout.clone()));
    let core = Core::new(Arc::new(RwLock::new(config)), None, backend);
    let ocr = OcrControl::new(OcrDeps {
        core: core.clone(),
        db: Some(db),
        facts: Arc::new(FileFacts),
        locks: Arc::new(DavLocks(bunko_dav::PathWriteLocks::new())),
        local: Some(factory),
        clock: None,
    });
    (core, ocr)
}

/// Wait up to `secs` for `f` to hold.
async fn eventually<F: std::future::Future<Output = bool>>(
    what: &str,
    secs: u64,
    mut f: impl FnMut() -> F,
) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what}: not within {secs}s");
}

/// The engines this machine is registered with (None: it is not).
async fn registered(ocr: &OcrControl) -> Option<Vec<String>> {
    ocr.ask(|s| s.machines.get("local").map(|m| m.catalog.engines.clone()))
        .await
        .flatten()
}

// --- a later worker that runs something else -------------------------------------------------

/// The binary's factory: the worker host over a spawner, its `changed` passed on.
struct HostLocal {
    spawner: Arc<InProcessSpawner>,
    starts: AtomicUsize,
}

impl LocalProcessorFactory for HostLocal {
    fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let mut options = HostOptions::new(results_dir.to_path_buf());
        options.idle_exit = Duration::from_millis(300);
        options.respawn_gap = Duration::from_millis(50);
        let spawner: Arc<dyn Spawn> = self.spawner.clone();
        Box::pin(async move {
            let link = bunko_processor::worker::start(spawner, options, cancel).await?;
            Ok(LocalChannels {
                ops: link.ops,
                events: link.events,
                catalog: link.hello.catalog,
                host: link.hello.host,
                finished: Some(link.finished),
                changed: Some(link.changed),
            })
        })
    }
}

/// The first worker runs hayai-nova and paddle-manga, every later one only hayai-nova
/// (its models pruned, say). The second worker, woken for a volume, says so in its
/// hello: this machine is held (no new claim is made against engines it may lack) until
/// that volume is done, which it finishes on that worker, and is then registered again
/// with what the worker runs now. Nothing fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_worker_with_other_engines_registers_this_machine_again_once_its_volumes_are_done()
{
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("storage/.processing");
    let hold = Arc::new(AtomicBool::new(true));
    let pipelines: Arc<Mutex<Vec<FakePipeline>>> = Arc::default();
    let made = pipelines.clone();
    let held = hold.clone();
    let spawner = InProcessSpawner::new(move |n| {
        let engines = if n == 0 {
            vec!["hayai-nova".to_string(), "paddle-manga".to_string()]
        } else {
            vec!["hayai-nova".to_string()]
        };
        let fake = FakePipeline::new(FakeConfig {
            engines,
            page_delay: Duration::from_millis(5),
            overlap: 1,
            hold: (n == 1).then(|| held.clone()),
            ..Default::default()
        });
        made.lock().push(fake.clone());
        Ok(in_process::serving(
            Arc::new(fake),
            results.clone(),
            BenchConfig::default(),
        ))
    });
    let factory = Arc::new(HostLocal {
        spawner: spawner.clone(),
        starts: AtomicUsize::new(0),
    });
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    let both = vec!["hayai-nova".to_string(), "paddle-manga".to_string()];
    eventually("registered with the first worker's engines", 20, || {
        let ocr = ocr.clone();
        let both = both.clone();
        async move { registered(&ocr).await == Some(both) }
    })
    .await;
    let first = spawner.child(0).unwrap();
    eventually("the first worker leaves when idle", 20, || {
        let gone = !first.running();
        async move { gone }
    })
    .await;

    // A volume wakes the second worker, which runs only hayai-nova; held mid-volume.
    let lib = core.layout.library();
    ocr_common::write_cbz(&lib.join("A/V1.cbz"), 3);
    ocr.archive_arrived(&lib.join("A/V1.cbz"));
    eventually("V1 running in the second worker", 20, || {
        let started = pipelines.lock().get(1).is_some_and(|p| p.ran().len() == 1);
        async move { started }
    })
    .await;
    eventually("this machine held for its new registration", 20, || {
        let ocr = ocr.clone();
        async move { ocr.ask(|s| s.held("local")).await == Some(true) }
    })
    .await;
    assert_eq!(
        factory.starts.load(Ordering::SeqCst),
        1,
        "not before V1 is done"
    );
    assert_eq!(registered(&ocr).await, Some(both.clone()));

    // V1 ends on the worker that started it; then this machine registers again.
    hold.store(false, Ordering::SeqCst);
    eventually("V1 read", 30, || {
        let done = lib.join("A/V1.mokuro").is_file();
        async move { done }
    })
    .await;
    eventually("registered again with what the worker runs now", 30, || {
        let ocr = ocr.clone();
        async move {
            registered(&ocr).await == Some(vec!["hayai-nova".to_string()])
                && ocr.ask(|s| s.held("local")).await == Some(false)
        }
    })
    .await;
    assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
    assert_eq!(pipelines.lock()[1].ran().len(), 1, "V1 ran once, there");
    let failures = ocr.ask(|s| s.failures.len()).await.unwrap();
    assert_eq!(failures, 0);
    stop.cancel();
    ocr.stop().await;
}
