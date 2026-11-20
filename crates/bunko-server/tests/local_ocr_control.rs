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
use serde_json::Value;
use tokio::sync::Notify;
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

/// `ocr.local_processing` saved and applied, as the settings pages do.
async fn apply_local(core: &Core, ocr: &OcrControl, on: bool) -> Value {
    core.config.write().ocr.local_processing = on;
    let config = core.config.read().clone();
    let ocr = ocr.clone();
    bunko_core::mem::spawn_blocking(move || ocr.apply_config(&config))
        .await
        .unwrap()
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

/// A benchmark sized for a test (the default one searches for up to 15 minutes).
fn quick_bench() -> BenchConfig {
    BenchConfig {
        budget: Duration::from_secs(60),
        progress_interval: Duration::from_millis(20),
        sample_interval: Duration::from_millis(10),
        rules: bunko_sched::bench::WindowRules {
            min_window_seconds: 0.3,
            short_window_seconds: 0.15,
            ..Default::default()
        },
        workers_budget: Some(3),
        ..BenchConfig::default()
    }
}

/// As above, but the second worker is woken by a benchmark of this server, held
/// mid-run: the new registration (which lets go of this machine) waits for the
/// benchmark too, which ends on the worker that ran it, and nothing fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_later_worker_with_other_engines_registers_this_machine_again_once_its_benchmark_is_done()
{
    let dir = tempfile::tempdir().unwrap();
    let results = dir.path().join("storage/.processing");
    let hold = Arc::new(AtomicBool::new(false));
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
        Ok(in_process::serving(
            Arc::new(fake),
            results.clone(),
            quick_bench(),
        ))
    });
    let factory = Arc::new(HostLocal {
        spawner: spawner.clone(),
        starts: AtomicUsize::new(0),
    });
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    // A volume to take the benchmark's sample from, read by the first worker.
    let lib = core.layout.library();
    ocr_common::write_cbz(&lib.join("A/V1.cbz"), 6);
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("V1 read by the first worker, which then leaves", 30, || {
        let done =
            lib.join("A/V1.mokuro").is_file() && spawner.child(0).is_some_and(|c| !c.running());
        async move { done }
    })
    .await;

    hold.store(true, Ordering::SeqCst);
    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        pages: Some(serde_json::json!(4)),
        ..Default::default()
    };
    ocr.ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    eventually("this machine held for its new registration", 20, || {
        let ocr = ocr.clone();
        async move { ocr.ask(|s| s.held("local")).await == Some(true) }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        factory.starts.load(Ordering::SeqCst),
        1,
        "not while the benchmark runs"
    );
    let now = ocr.ask(|s| s.bench_get("g-1", "local")).await.unwrap();
    assert_eq!(now["state"], "running", "{now}");

    hold.store(false, Ordering::SeqCst);
    let until = Instant::now() + Duration::from_secs(60);
    let done = loop {
        let now = ocr.ask(|s| s.bench_get("g-1", "local")).await.unwrap();
        if now["state"] != "running" && now["state"] != "queued" {
            break now;
        }
        assert!(Instant::now() < until, "the benchmark did not end: {now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    eventually("registered again with what the worker runs now", 30, || {
        let ocr = ocr.clone();
        async move {
            registered(&ocr).await == Some(vec!["hayai-nova".to_string()])
                && ocr.ask(|s| s.held("local")).await == Some(false)
        }
    })
    .await;
    assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
    stop.cancel();
    ocr.stop().await;
}

// --- starts and stops that race ----------------------------------------------------------------

/// This server's OCR in-process over the fake engine, as a start that worked hands it.
fn fake_channels(results_dir: &Path) -> LocalChannels {
    use bunko_processor::PagePipeline;
    let fake = FakePipeline::new(FakeConfig {
        engines: vec!["hayai-nova".into()],
        page_delay: Duration::from_millis(5),
        ..Default::default()
    });
    let info = fake.describe();
    let mut link = bunko_processor::LocalProcessor::spawn(
        Arc::new(fake),
        bunko_processor::LocalConfig {
            results_dir: results_dir.to_path_buf(),
        },
    );
    let finished = link.take_finished();
    LocalChannels {
        ops: link.ops,
        events: link.events,
        catalog: info.catalog,
        host: info.host,
        finished,
        changed: None,
    }
}

/// What a start does.
enum Step {
    /// Comes up at once.
    Up,
    /// Waits until called off, then fails as called off.
    UntilCalledOff,
    /// Waits until called off, then comes up all the same (its worker's hello won the
    /// race with the cancel); its end comes once `release` is notified.
    UpAsCalledOff { release: Arc<Notify> },
    /// Fails.
    Fail,
}

/// A factory whose n-th start (from 0) does `steps[n]` (`Up` past the end), noting in
/// `log` each start, each call-off it saw and each end of what came up.
#[derive(Default)]
struct StepLocal {
    steps: Mutex<Vec<Step>>,
    log: Arc<Mutex<Vec<String>>>,
    starts: AtomicUsize,
}

impl StepLocal {
    fn new(steps: Vec<Step>) -> Arc<StepLocal> {
        Arc::new(StepLocal {
            steps: Mutex::new(steps.into_iter().rev().collect()),
            ..Default::default()
        })
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().clone()
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }
}

impl LocalProcessorFactory for StepLocal {
    fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart {
        let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
        let step = self.steps.lock().pop().unwrap_or(Step::Up);
        let log = self.log.clone();
        log.lock().push(format!("start {n}"));
        let results_dir = results_dir.to_path_buf();
        Box::pin(async move {
            match step {
                Step::Up => Ok(fake_channels(&results_dir)),
                Step::Fail => Err("the OCR backend did not load".to_string()),
                Step::UntilCalledOff => {
                    cancel.cancelled().await;
                    log.lock().push(format!("called off {n}"));
                    Err("called off".to_string())
                }
                Step::UpAsCalledOff { release } => {
                    cancel.cancelled().await;
                    log.lock().push(format!("called off {n}"));
                    let mut up = fake_channels(&results_dir);
                    let inner = up.finished.take();
                    up.finished = Some(tokio::spawn(async move {
                        release.notified().await;
                        if let Some(f) = inner {
                            let _ = f.await;
                        }
                        log.lock().push(format!("ended {n}"));
                    }));
                    Ok(up)
                }
            }
        })
    }
}

/// Whether this machine is registered, its OCR up.
async fn up(ocr: &OcrControl) -> bool {
    ocr.ask(|s| s.machines.contains_key("local")).await == Some(true)
}

/// OCR on this machine turned off in the moment between a start's look at the
/// settings and the start taking its cancel token (an off then finds no start to call
/// off): the start sees it is no longer wanted and starts nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_off_as_a_start_begins_still_calls_that_start_off() {
    let dir = tempfile::tempdir().unwrap();
    let factory = StepLocal::new(vec![]);
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    core.config.write().ocr.local_processing = false;
    let config = core.config.read().clone();
    let ocr2 = ocr.clone();
    bunko_core::mem::spawn_blocking(move || ocr2.apply_config(&config))
        .await
        .unwrap();
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    // The next start waits at its gate, just before it takes its token.
    let reached = Arc::new(Notify::new());
    let go = Arc::new(Notify::new());
    let (r, g) = (reached.clone(), go.clone());
    ocr.set_local_start_gate(Some(Arc::new(move || {
        let (r, g) = (r.clone(), g.clone());
        Box::pin(async move {
            r.notify_one();
            g.notified().await;
        })
    })));
    apply_local(&core, &ocr, true).await;
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the start reached its gate");
    // Turned off now: no start under way has a token yet, nothing runs.
    apply_local(&core, &ocr, false).await;
    go.notify_one();
    // Whatever the start does, it has done it once stop_local has its turn.
    tokio::time::timeout(Duration::from_secs(5), ocr.stop_local("turned off"))
        .await
        .expect("prompt");
    assert_eq!(
        factory.starts(),
        0,
        "a start that was not wanted: {:?}",
        factory.log()
    );
    assert!(!up(&ocr).await);
    stop.cancel();
    ocr.stop().await;
}

/// A start called off just as its worker said hello comes up all the same: it is not
/// left behind. The restart that called it off waits for its end before it starts the
/// next one (never two at once).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_that_comes_up_as_it_is_called_off_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let factory = StepLocal::new(vec![Step::UpAsCalledOff {
        release: release.clone(),
    }]);
    let (_core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("the first start under way", 10, || {
        let n = factory.starts();
        async move { n == 1 }
    })
    .await;
    let restarting = {
        let ocr = ocr.clone();
        tokio::spawn(async move { ocr.restart_local("the backend changed").await })
    };
    eventually("the first start called off", 10, || {
        let called = factory.log().contains(&"called off 1".to_string());
        async move { called }
    })
    .await;
    // What came up regardless is still ending: no second start beside it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(factory.starts(), 1, "{:?}", factory.log());
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(20), restarting)
        .await
        .expect("the restart ends")
        .unwrap();
    assert_eq!(
        factory.log(),
        ["start 1", "called off 1", "ended 1", "start 2"],
        "the second start only after the first one's end"
    );
    assert!(up(&ocr).await);
    stop.cancel();
    ocr.stop().await;
}

/// The server's stop waits for a start that came up as it was called off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_servers_stop_waits_for_a_start_that_came_up_as_it_was_called_off() {
    let dir = tempfile::tempdir().unwrap();
    let release = Arc::new(Notify::new());
    let factory = StepLocal::new(vec![Step::UpAsCalledOff {
        release: release.clone(),
    }]);
    let (_core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("the first start under way", 10, || {
        let n = factory.starts();
        async move { n == 1 }
    })
    .await;
    stop.cancel();
    let stopping = {
        let ocr = ocr.clone();
        tokio::spawn(async move { ocr.stop().await })
    };
    eventually("the start called off", 10, || {
        let called = factory.log().contains(&"called off 1".to_string());
        async move { called }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !stopping.is_finished(),
        "the stop left what came up running"
    );
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(20), stopping)
        .await
        .expect("the stop ends")
        .unwrap();
    assert_eq!(factory.log(), ["start 1", "called off 1", "ended 1"]);
}

/// Settings saved while OCR on this machine stays on change nothing about its start: a
/// slow first start goes on (not called off and begun again).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saving_settings_with_local_ocr_still_on_leaves_a_slow_start_alone() {
    let dir = tempfile::tempdir().unwrap();
    let factory = StepLocal::new(vec![Step::UntilCalledOff]);
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("the first start under way", 10, || {
        let n = factory.starts();
        async move { n == 1 }
    })
    .await;
    apply_local(&core, &ocr, true).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        factory.log(),
        ["start 1"],
        "the start was called off and begun again"
    );
    stop.cancel();
    ocr.stop().await;
}

/// Settings saved while OCR on this machine stays on keep the retry's backoff: after two
/// failed starts the third comes at its step, not at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saving_settings_with_local_ocr_still_on_keeps_the_retry_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let factory = StepLocal::new(vec![Step::Fail, Step::Fail, Step::Fail]);
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    ocr.set_local_retry_steps(&[Duration::from_millis(200), Duration::from_secs(3)]);
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("two failed starts", 10, || {
        let n = factory.starts();
        async move { n == 2 }
    })
    .await;
    let second = Instant::now();
    apply_local(&core, &ocr, true).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        factory.starts(),
        2,
        "started again at once: {:?}",
        factory.log()
    );
    eventually("the third start at its step", 10, || {
        let n = factory.starts();
        async move { n == 3 }
    })
    .await;
    assert!(
        second.elapsed() >= Duration::from_millis(2500),
        "{:?}",
        second.elapsed()
    );
    stop.cancel();
    ocr.stop().await;
}

/// A retry waiting after a failed start does nothing once OCR on this machine is turned
/// off: its time comes and goes with no start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_retry_waiting_when_local_ocr_is_turned_off_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let factory = StepLocal::new(vec![Step::Fail]);
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    ocr.set_local_retry_steps(&[Duration::from_millis(400)]);
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("the first start failed", 10, || {
        let n = factory.starts();
        async move { n == 1 }
    })
    .await;
    apply_local(&core, &ocr, false).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(factory.log(), ["start 1"], "a start while off");
    assert!(!up(&ocr).await);
    stop.cancel();
    ocr.stop().await;
}

// --- what the worker runs with ------------------------------------------------------------------

/// Records the OCR settings it was given, and starts as [`StepLocal`] does.
#[derive(Default)]
struct ConfiguredLocal {
    seen: Mutex<Vec<(String, u32)>>,
    starts: Mutex<Vec<usize>>,
}

impl LocalProcessorFactory for ConfiguredLocal {
    fn configure(&self, config: &Config) {
        self.seen
            .lock()
            .push((config.ocr.backend.clone(), config.ocr.concurrency));
    }

    fn start(&self, results_dir: &Path, _cancel: CancellationToken) -> LocalStart {
        // How many settings it had been given when this start began.
        self.starts.lock().push(self.seen.lock().len());
        let up = fake_channels(results_dir);
        Box::pin(async move { Ok(up) })
    }
}

/// The local processor gets the settings the scheduler runs with: those it started
/// with before its first start, and every settings apply at once (a worker started
/// later by the running host runs with them), so worker and scheduler never disagree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_local_processor_runs_with_the_settings_the_scheduler_applied() {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(ConfiguredLocal::default());
    let (core, ocr) = local_ocr(dir.path(), factory.clone());
    let stop = CancellationToken::new();
    ocr.start(stop.clone());
    eventually("this server's OCR is up", 10, || {
        let ocr = ocr.clone();
        async move { up(&ocr).await }
    })
    .await;
    assert_eq!(*factory.starts.lock(), [1], "configured before its start");
    let backend = core.config.read().ocr.backend.clone();
    assert_eq!(factory.seen.lock().clone(), [(backend.clone(), 1)]);

    core.config.write().ocr.concurrency = 3;
    let config = core.config.read().clone();
    let ocr2 = ocr.clone();
    bunko_core::mem::spawn_blocking(move || ocr2.apply_config(&config))
        .await
        .unwrap();
    assert_eq!(factory.seen.lock().last(), Some(&(backend, 3)));

    // Another backend chosen in This server: saved, then only this server's OCR is
    // restarted (no settings apply); its new start runs with it.
    core.config.write().ocr.backend = "cpu".into();
    ocr.restart_local("the OCR backend preference changed")
        .await;
    assert_eq!(factory.starts.lock().len(), 2);
    assert_eq!(factory.seen.lock().last(), Some(&("cpu".to_string(), 3)));
    stop.cancel();
    ocr.stop().await;
}
