//! This server's OCR in its worker: the real scheduler and `OcrControl` over the real
//! worker host (`bunko_processor::worker::host`), whose workers run in-process
//! (`InProcessSpawner`) over the fake engine. What the scheduler sees of a worker that
//! crashes, does not start, idles out, is paused while none runs, or is let go while
//! it starts or works.
//!
//! Real time throughout (the scheduler thread's questions time out on paused time), with
//! the host's waits shortened where a test waits for them; every wait is a poll for a
//! condition, never a fixed sleep that has to be long enough.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_control::PauseState;
use bunko_core::Config;
use bunko_db::{Database, DbOptions};
use bunko_processor::worker::host::{ExitInfo, HostOptions, Recycle, Spawn, WorkerEnd};
use bunko_processor::worker::in_process::{self, ChildIo, ChildMain, InProcessSpawner};
use bunko_processor::worker::wire::{
    FromWorker, Hello, MAX_FRAME_BYTES, WORKER_PROTOCOL, read_frame, write_frame,
};
use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, MachineInfo, PagePipeline, PageProgress, PipelineReport,
    ReadyInfo, RunError, VolumeMeta, VolumeOutcome, VolumeRunner,
};
use bunko_proto::{Event, Op, RowSpec, UpdateReport};
use bunko_server::backend::DbAuthBackend;
use bunko_server::core::Core;
use bunko_server::ocr::{
    DavLocks, FileFacts, LocalChannels, LocalProcessorFactory, LocalStart, OcrControl, OcrDeps,
};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

// --- the engine: the fake, with volumes held mid-way on demand -------------------------------

/// The fake engine, with a hold per archive stem: a held volume says its start and its
/// first page, then waits (until released or cancelled), so a test acts on a volume
/// that is certainly mid-way, whatever the host's speed.
#[derive(Clone)]
struct Engine {
    fake: FakePipeline,
    held: Arc<Mutex<HashSet<String>>>,
    /// Stems waiting at their hold now.
    waiting: Arc<Mutex<HashSet<String>>>,
    /// While set, a session's models do not load (`open` fails with this).
    fail_open: Arc<Mutex<Option<String>>>,
    /// While set, a session's models load forever (`open` waits): a worker that is up
    /// with a session that is certainly not ready yet.
    load_held: Arc<AtomicBool>,
    /// Stems whose reading ends their session, once each (the device is lost).
    fatal: Arc<Mutex<BTreeSet<String>>>,
    /// How many opens began.
    opening: Arc<AtomicUsize>,
    /// The stem of every volume read to its end, in order.
    read: Arc<Mutex<Vec<String>>>,
}

impl Engine {
    fn new(overlap: usize) -> Engine {
        Engine {
            fake: FakePipeline::new(FakeConfig {
                engines: vec!["hayai-nova".into()],
                page_delay: Duration::from_millis(5),
                overlap,
                ..Default::default()
            }),
            held: Arc::default(),
            waiting: Arc::default(),
            fail_open: Arc::default(),
            load_held: Arc::default(),
            fatal: Arc::default(),
            opening: Arc::default(),
            read: Arc::default(),
        }
    }
}

impl PagePipeline for Engine {
    fn describe(&self) -> MachineInfo {
        self.fake.describe()
    }

    fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
        self.opening.fetch_add(1, Ordering::SeqCst);
        while self.load_held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(error) = self.fail_open.lock().clone() {
            return Err(error);
        }
        Ok(Box::new(HeldRunner {
            inner: self.fake.open(spec)?,
            engine: self.clone(),
        }))
    }

    fn session_ended(&self) {
        self.fake.session_ended();
    }
}

struct HeldRunner {
    inner: Box<dyn VolumeRunner>,
    engine: Engine,
}

impl VolumeRunner for HeldRunner {
    fn ready(&self) -> ReadyInfo {
        self.inner.ready()
    }

    fn overlap(&self) -> usize {
        self.inner.overlap()
    }

    fn run_volume(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &bunko_processor::CancelToken,
    ) -> Result<VolumeOutcome, RunError> {
        let stem = meta.stem.clone();
        let hold = |p: PageProgress| {
            progress(p);
            if !matches!(p, PageProgress::Page { done: 1, .. }) {
                return;
            }
            if self.engine.held.lock().contains(&stem) {
                self.engine.waiting.lock().insert(stem.clone());
                while self.engine.held.lock().contains(&stem) && !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                self.engine.waiting.lock().remove(&stem);
            }
        };
        let read = self.inner.run_volume(archive, meta, out, &hold, cancel);
        if self.engine.fatal.lock().remove(&stem) {
            return Err(RunError::Fatal("the device was lost".into()));
        }
        if read.is_ok() {
            self.engine.read.lock().push(stem);
        }
        read
    }

    fn stats(&self) -> Option<PipelineReport> {
        self.inner.stats()
    }

    fn width_ceilings(&self) -> BTreeMap<String, u32> {
        self.inner.width_ceilings()
    }
}

// --- the workers --------------------------------------------------------------------------

/// What one worker does.
#[derive(Clone, Debug)]
enum Kind {
    /// Serves the engine, as `mokuro-bunko ocr-worker` does.
    Serve,
    /// Serves, and the test can slip frames of its own into what it says.
    Injecting,
    /// Its spawn fails (a missing executable).
    SpawnError,
    /// Says `failed` instead of `hello` (a backend that does not load).
    Failed(&'static str),
    /// Exits before its hello.
    ExitEarly(i32),
    /// Never says hello (a driver that hangs); it ends only when killed.
    SlowHello,
}

/// The workers the spawner starts: their kinds by spawn attempt (from 0; `Serve` when
/// not listed), how many run at once, and the frames a test slips in.
struct Workers {
    engine: Engine,
    /// `<storage>/.processing`, as the server's start says it.
    results: Mutex<PathBuf>,
    kinds: Mutex<Vec<(usize, Kind)>>,
    attempts: AtomicUsize,
    running: AtomicUsize,
    most_at_once: AtomicUsize,
    inject: Mutex<Option<mpsc::UnboundedSender<FromWorker>>>,
}

impl Workers {
    fn main(self: &Arc<Workers>) -> std::io::Result<ChildMain> {
        let n = self.attempts.fetch_add(1, Ordering::SeqCst);
        let kind = self
            .kinds
            .lock()
            .iter()
            .find(|(i, _)| *i == n)
            .map(|(_, k)| k.clone())
            .unwrap_or(Kind::Serve);
        let serving = || {
            in_process::serving(
                Arc::new(self.engine.clone()),
                self.results.lock().clone(),
                quick_bench(),
            )
        };
        let main: ChildMain = match kind {
            Kind::Serve => serving(),
            Kind::Injecting => injecting(serving(), self.clone()),
            Kind::SpawnError => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no such file or directory",
                ));
            }
            Kind::Failed(error) => Box::new(move |mut io: ChildIo| {
                Box::pin(async move {
                    let _ = write_frame(
                        &mut io.output,
                        &FromWorker::Failed {
                            error: error.into(),
                        },
                    )
                    .await;
                    1
                })
            }),
            Kind::ExitEarly(code) => Box::new(move |_io: ChildIo| Box::pin(async move { code })),
            Kind::SlowHello => Box::new(move |io: ChildIo| {
                Box::pin(async move {
                    // Its pipes stay open (a worker that ended would close them).
                    let ChildIo {
                        input,
                        output,
                        killed,
                    } = io;
                    killed.cancelled().await;
                    drop((input, output));
                    137
                })
            }),
        };
        Ok(tracked(main, self.clone()))
    }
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

/// Counts the workers running at once (the most is kept).
struct Running(Arc<Workers>);

impl Running {
    fn enter(workers: Arc<Workers>) -> Running {
        let now = workers.running.fetch_add(1, Ordering::SeqCst) + 1;
        workers.most_at_once.fetch_max(now, Ordering::SeqCst);
        Running(workers)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

fn tracked(main: ChildMain, workers: Arc<Workers>) -> ChildMain {
    Box::new(move |io: ChildIo| {
        Box::pin(async move {
            let _running = Running::enter(workers);
            main(io).await
        })
    })
}

/// `main` with its output passed on frame by frame, and the frames the test sends
/// through [`Workers::inject`] written between them, as if the worker said them.
fn injecting(main: ChildMain, workers: Arc<Workers>) -> ChildMain {
    Box::new(move |io: ChildIo| {
        Box::pin(async move {
            let (inner_out, from_inner) = tokio::io::duplex(64 * 1024);
            let (tx, mut injected) = mpsc::unbounded_channel();
            *workers.inject.lock() = Some(tx);
            let (said_tx, mut said) = mpsc::channel::<FromWorker>(16);
            tokio::spawn(async move {
                let mut from_inner = BufReader::new(from_inner);
                while let Ok(Some(frame)) =
                    read_frame::<_, FromWorker>(&mut from_inner, MAX_FRAME_BYTES).await
                {
                    if said_tx.send(frame).await.is_err() {
                        return;
                    }
                }
            });
            let killed = io.killed.clone();
            let mut output = io.output;
            let writer = tokio::spawn(async move {
                loop {
                    let frame = tokio::select! {
                        _ = killed.cancelled() => return,
                        frame = said.recv() => match frame {
                            Some(frame) => frame,
                            None => break,
                        },
                        Some(frame) = injected.recv() => frame,
                    };
                    if write_frame(&mut output, &frame).await.is_err() {
                        return;
                    }
                }
                let _ = output.shutdown().await;
            });
            let code = main(ChildIo {
                input: io.input,
                output: inner_out,
                killed: io.killed,
            })
            .await;
            let _ = writer.await;
            code
        })
    })
}

// --- this server's OCR over the host ---------------------------------------------------------

/// The binary's factory, as stage G builds it: [`bunko_processor::worker::start`] over
/// a spawner.
struct WorkerLocal {
    spawner: Arc<InProcessSpawner>,
    workers: Arc<Workers>,
    pause: watch::Receiver<Option<PauseState>>,
    idle_exit: Duration,
    hello_wait: Duration,
    recycle_sessions: Option<u32>,
    exit_wait: Duration,
    /// Volumes that crossed their session's end ([`crossing`]), where a test asks for it.
    crossed: Option<Arc<AtomicUsize>>,
    starts: AtomicUsize,
    /// Every worker's end, as the host reports it.
    exits: Arc<Mutex<Vec<ExitInfo>>>,
}

impl LocalProcessorFactory for WorkerLocal {
    fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart {
        self.starts.fetch_add(1, Ordering::SeqCst);
        *self.workers.results.lock() = results_dir.to_path_buf();
        let mut options = HostOptions::new(results_dir.to_path_buf());
        options.pause = Some(self.pause.clone());
        options.idle_exit = self.idle_exit;
        options.hello_wait = self.hello_wait;
        options.exit_wait = self.exit_wait;
        options.respawn_gap = Duration::from_millis(100);
        options.recycle = self.recycle_sessions.map(|n| Recycle {
            max_sessions: n,
            sessions_age: Duration::ZERO,
            held: Arc::new(|_| None),
            ..Recycle::new(Arc::default(), "ocr.worker_memory_mb")
        });
        let exits = self.exits.clone();
        options.on_exit = Some(Arc::new(move |e: &WorkerEnd| exits.lock().push(e.status)));
        let spawner: Arc<dyn Spawn> = self.spawner.clone();
        let crossed = self.crossed.clone();
        Box::pin(async move {
            let link = bunko_processor::worker::start(spawner, options, cancel).await?;
            let (ops, events) = match crossed {
                Some(crossed) => crossing(link.ops, link.events, crossed),
                None => (link.ops, link.events),
            };
            Ok(LocalChannels {
                ops,
                events,
                catalog: link.hello.catalog,
                host: link.hello.host,
                finished: Some(link.finished),
                changed: None,
            })
        })
    }
}

/// The way between the scheduler and the worker's host, where a volume handed out once
/// another has failed is late: the scheduler hands it out before it hears any more, and
/// it reaches the host after that said their session's `exit` (counted in `crossed`).
fn crossing(
    to_host: mpsc::Sender<Op>,
    mut from_host: mpsc::Receiver<Event>,
    crossed: Arc<AtomicUsize>,
) -> (mpsc::Sender<Op>, mpsc::Receiver<Event>) {
    let (ops, mut sent) = mpsc::channel::<Op>(64);
    let (say, events) = mpsc::channel(64);
    tokio::spawn(async move {
        let mut late = Vec::new();
        loop {
            tokio::select! {
                event = from_host.recv() => {
                    let Some(event) = event else { return };
                    let failed = matches!(event, Event::VolumeFailed { .. });
                    let ended = matches!(event, Event::Exit { .. });
                    if say.send(event).await.is_err() {
                        return;
                    }
                    while failed && late.is_empty() {
                        match tokio::time::timeout(Duration::from_secs(5), sent.recv()).await {
                            Ok(Some(op @ Op::Volume(_))) => late.push(op),
                            Ok(Some(op)) => drop(to_host.send(op).await),
                            Ok(None) | Err(_) => break,
                        }
                    }
                    let due = if ended { std::mem::take(&mut late) } else { Vec::new() };
                    for op in due {
                        crossed.fetch_add(1, Ordering::SeqCst);
                        let _ = to_host.send(op).await;
                    }
                }
                op = sent.recv() => match op {
                    Some(op @ Op::Volume(_)) if !late.is_empty() => late.push(op),
                    Some(op) => drop(to_host.send(op).await),
                    None => return,
                },
            }
        }
    });
    (ops, events)
}

/// The DAV write locks, with one sidecar's install held at its lock while `held` names
/// it: a result that is certainly being installed.
#[derive(Default)]
struct HeldLocks {
    inner: Option<DavLocks>,
    held: Mutex<Option<PathBuf>>,
    entered: AtomicBool,
}

impl bunko_library::service::PathWriteLocks for HeldLocks {
    fn try_lock(&self, path: &Path) -> Option<Box<dyn Send>> {
        let held = || self.held.lock().as_ref().is_some_and(|h| path.ends_with(h));
        if held() {
            self.entered.store(true, Ordering::SeqCst);
            while held() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.inner.as_ref()?.try_lock(path)
    }
}

struct Setup {
    /// Library volumes in place before the start, of `pages` pages each.
    volumes: &'static [&'static str],
    pages: usize,
    idle_exit: Duration,
    /// How long the host waits for a worker's hello.
    hello_wait: Duration,
    kinds: Vec<(usize, Kind)>,
    /// Stems held mid-volume from the start.
    held: &'static [&'static str],
    /// `ocr.poll_interval` (s): how soon the next scan offers again what this one tried.
    poll_interval: u32,
    /// Sessions' models do not load (`open` fails with this) from the start.
    fail_open: Option<&'static str>,
    /// Sessions' models load forever from the start (until `load_held` is cleared).
    load_held: bool,
    /// A worker is replaced once it has opened this many sessions.
    recycle_sessions: Option<u32>,
    /// How many volumes a session reads at once.
    overlap: usize,
    /// When a killed worker that is still there is given up by the starts that wait.
    exit_wait: Duration,
    /// Volumes handed out after a failure cross their session's end ([`crossing`]).
    late_volumes: bool,
}

impl Default for Setup {
    fn default() -> Setup {
        Setup {
            volumes: &[],
            pages: 3,
            // Longer than any test: a worker leaves only where a test says so.
            idle_exit: Duration::from_secs(600),
            hello_wait: HostOptions::new(PathBuf::new()).hello_wait,
            kinds: Vec::new(),
            held: &[],
            poll_interval: Config::default().ocr.poll_interval,
            fail_open: None,
            load_held: false,
            recycle_sessions: None,
            overlap: 1,
            exit_wait: HostOptions::new(PathBuf::new()).exit_wait,
            late_volumes: false,
        }
    }
}

struct Env {
    _dir: tempfile::TempDir,
    core: Core,
    lib: PathBuf,
    processing: PathBuf,
    ocr: OcrControl,
    stop: CancellationToken,
    spawner: Arc<InProcessSpawner>,
    workers: Arc<Workers>,
    factory: Arc<WorkerLocal>,
    locks: Arc<HeldLocks>,
    pause: watch::Sender<Option<PauseState>>,
}

/// What the scheduler holds of this server's OCR.
#[derive(Debug, Clone)]
struct Local {
    machine: bool,
    lanes: usize,
    paused: bool,
    /// `(sid, claims in order, ready, completed)`.
    sessions: Vec<(String, Vec<String>, bool, u32)>,
    /// `(rel, sid, claim, settling)`.
    claims: Vec<(String, Option<String>, Option<String>, bool)>,
    failures: Vec<String>,
    failure_text: String,
    strikes: u32,
    stopped: bool,
    backoffs: Vec<Value>,
}

impl Env {
    fn start(setup: Setup) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.storage.base_path = dir.path().join("storage");
        config.ocr.autobench = false;
        config.ocr.local_processing = true;
        config.ocr.concurrency = 1;
        config.ocr.poll_interval = setup.poll_interval;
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
        let lib = layout.library();
        for v in setup.volumes {
            ocr_common::write_cbz(&lib.join(v), setup.pages);
        }
        let engine = Engine::new(setup.overlap);
        engine
            .held
            .lock()
            .extend(setup.held.iter().map(|s| s.to_string()));
        *engine.fail_open.lock() = setup.fail_open.map(str::to_string);
        engine.load_held.store(setup.load_held, Ordering::SeqCst);
        let workers = Arc::new(Workers {
            engine,
            results: Mutex::new(layout.base.join(".processing")),
            kinds: Mutex::new(setup.kinds),
            attempts: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            most_at_once: AtomicUsize::new(0),
            inject: Mutex::new(None),
        });
        let making = workers.clone();
        let spawner = InProcessSpawner::new(move |_| making.main());
        let (pause, watched) = watch::channel(None);
        let factory = Arc::new(WorkerLocal {
            spawner: spawner.clone(),
            workers: workers.clone(),
            pause: watched,
            idle_exit: setup.idle_exit,
            hello_wait: setup.hello_wait,
            recycle_sessions: setup.recycle_sessions,
            exit_wait: setup.exit_wait,
            crossed: setup.late_volumes.then(Arc::default),
            starts: AtomicUsize::new(0),
            exits: Arc::default(),
        });
        let locks = Arc::new(HeldLocks {
            inner: Some(DavLocks(bunko_dav::PathWriteLocks::new())),
            ..Default::default()
        });
        let ocr = OcrControl::new(OcrDeps {
            core: core.clone(),
            db: Some(db),
            facts: Arc::new(FileFacts),
            locks: locks.clone(),
            local: Some(factory.clone()),
            clock: None,
        });
        let stop = CancellationToken::new();
        ocr.start(stop.clone());
        Env {
            processing: layout.base.join(".processing"),
            _dir: dir,
            core,
            lib,
            ocr,
            stop,
            spawner,
            workers,
            factory,
            locks,
            pause,
        }
    }

    async fn local(&self) -> Local {
        self.ocr
            .ask(|s| {
                let mut sessions: Vec<_> = s
                    .sessions
                    .iter()
                    .filter(|(_, x)| x.local)
                    .map(|(sid, x)| {
                        (
                            sid.clone(),
                            x.order.clone(),
                            x.ready_at.is_some(),
                            x.completed,
                        )
                    })
                    .collect();
                sessions.sort();
                let mut claims: Vec<_> = s
                    .claims
                    .iter()
                    .filter(|(_, c)| c.pid == "local")
                    .map(|(j, c)| {
                        (
                            j.rel.to_string(),
                            c.sid.clone(),
                            c.claim.clone(),
                            c.settling,
                        )
                    })
                    .collect();
                claims.sort();
                let mut failures: Vec<String> = s.failures.keys().cloned().collect();
                failures.sort();
                Local {
                    machine: s.machines.contains_key("local"),
                    lanes: s.lanes.iter().filter(|l| l.pid == "local").count(),
                    paused: s.machine_paused("local"),
                    sessions,
                    claims,
                    failures,
                    failure_text: serde_json::to_string(&s.failures).unwrap(),
                    strikes: s
                        .strikes
                        .iter()
                        .filter(|((_, m), _)| m == "local")
                        .map(|(_, n)| *n)
                        .sum(),
                    stopped: s.stopped.iter().any(|(_, m)| m == "local"),
                    backoffs: s.start_backoffs("local"),
                }
            })
            .await
            .expect("the scheduler answers")
    }

    /// Wait (up to `secs`) until the scheduler's view of this server's OCR satisfies `f`.
    async fn until_local(&self, what: &str, secs: u64, f: impl Fn(&Local) -> bool) -> Local {
        let until = Instant::now() + Duration::from_secs(secs);
        loop {
            let now = self.local().await;
            if f(&now) {
                return now;
            }
            assert!(
                Instant::now() < until,
                "{what}: not within {secs}s: {now:#?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn release(&self, stem: &str) {
        self.workers.engine.held.lock().remove(stem);
    }

    /// Wait until the volume `stem` is held mid-way by a worker.
    async fn until_held(&self, stem: &str) {
        let waiting = self.workers.engine.waiting.clone();
        eventually(&format!("{stem} held mid-volume"), 20, || {
            waiting.lock().contains(stem)
        })
        .await;
    }

    fn installed(&self, rel: &str) -> bool {
        self.lib.join(rel).is_file()
    }

    async fn until_installed(&self, rels: &[&str]) {
        eventually(&format!("{rels:?} installed"), 30, || {
            rels.iter().all(|r| self.installed(r))
        })
        .await;
    }

    /// A volume arrives (written, then the DAV hook).
    fn arrive(&self, rel: &str, pages: usize) {
        let path = self.lib.join(rel);
        ocr_common::write_cbz(&path, pages);
        self.ocr.archive_arrived(&path);
    }

    /// The workers' ends the host reported.
    fn exits(&self) -> Vec<ExitInfo> {
        self.factory.exits.lock().clone()
    }

    fn running(&self) -> usize {
        self.workers.running.load(Ordering::SeqCst)
    }

    /// Wait until `n` workers have ended (as the host reported) and none runs.
    async fn until_gone(&self, n: usize) {
        eventually(&format!("{n} worker(s) gone"), 20, || {
            self.exits().len() >= n && self.running() == 0
        })
        .await;
    }

    /// `ocr.local_processing` saved and applied, as the settings pages do.
    async fn set_local(&self, on: bool) -> Value {
        self.core.config.write().ocr.local_processing = on;
        let config = self.core.config.read().clone();
        let ocr = self.ocr.clone();
        bunko_core::mem::spawn_blocking(move || ocr.apply_config(&config))
            .await
            .unwrap()
    }

    fn scratch(&self) -> Vec<PathBuf> {
        walk(&self.processing)
    }

    async fn stop(self) {
        self.stop.cancel();
        self.ocr.stop().await;
    }
}

/// Wait up to `secs` for `f` to hold.
async fn eventually(what: &str, secs: u64, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "{what}: not within {secs}s");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        } else {
            out.push(p);
        }
    }
    out
}

fn paused() -> PauseState {
    serde_json::from_value(json!({
        "mode": "after_volume",
        "reason": "user",
        "since": "2030-01-01T00:00:00Z",
    }))
    .unwrap()
}

// --- a worker that dies ----------------------------------------------------------------------

/// The worker dies mid-volume (as a SIGKILL would end it): the volume it was reading
/// (the oldest the runner had) gets a failure record, the other one its session held
/// goes back to the queue unrecorded, and the session is a strike (nothing finished) but
/// no start failure (it was ready). What the session left in `.processing` goes. The
/// next session starts a new worker, which reads the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_dies_mid_volume_fails_that_volume_and_the_next_worker_reads_on() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"],
        held: &["V1", "V2"],
        ..Default::default()
    });
    env.until_held("V1").await;
    let before = env
        .until_local("one session holding two volumes", 10, |l| {
            l.sessions.len() == 1 && l.sessions[0].1.len() == 2 && l.sessions[0].2
        })
        .await;
    let (sid, order, _, _) = before.sessions[0].clone();
    assert!(
        env.processing.join(&sid).is_dir(),
        "the session's scratch is there while it runs"
    );
    let v1 = before
        .claims
        .iter()
        .find(|c| c.2.as_deref() == Some(order[0].as_str()))
        .map(|c| c.0.clone());
    assert_eq!(v1.as_deref(), Some("A/V1.cbz"), "{before:#?}");

    env.spawner.child(0).unwrap().crash();

    // The session ends as a runner that died: the volume it read is blamed, the other
    // goes back, a strike, no start backoff.
    let after = env
        .until_local("the crash settled", 10, |l| !l.failures.is_empty())
        .await;
    assert_eq!(after.failures.len(), 1, "{after:#?}");
    assert!(after.failures[0].contains("A/V1.cbz"), "{after:#?}");
    assert!(
        after.failure_text.contains("stopped unexpectedly"),
        "{}",
        after.failure_text
    );
    assert_eq!(after.strikes, 1, "{after:#?}");
    assert!(!after.stopped);
    assert!(after.backoffs.is_empty(), "{:?}", after.backoffs);
    assert!(after.machine, "this server's OCR stays registered");
    assert!(after.claims.iter().all(|c| c.1.as_deref() != Some(&sid)));
    assert_eq!(env.exits()[0], ExitInfo::signal(9));
    assert!(!env.spawner.child(0).unwrap().killed_by_host());
    eventually("the crashed session's scratch gone", 10, || {
        !env.processing.join(&sid).exists()
    })
    .await;

    // A new session on a new worker takes V2 (and V3).
    env.until_held("V2").await;
    let next = env.local().await;
    assert_eq!(env.spawner.spawned(), 2);
    assert_eq!(next.sessions.len(), 1);
    assert_ne!(next.sessions[0].0, sid);
    assert!(
        next.claims
            .iter()
            .any(|c| c.0 == "A/V2.cbz" && c.1.as_deref() == Some(next.sessions[0].0.as_str())),
        "{next:#?}"
    );
    env.release("V2");
    env.until_installed(&["A/V2.mokuro", "A/V3.mokuro"]).await;
    assert!(!env.installed("A/V1.mokuro"));
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert_eq!(end.failures.len(), 1, "{end:#?}");
    assert_eq!(env.workers.most_at_once.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.factory.starts.load(Ordering::SeqCst),
        1,
        "no LocalUp again"
    );
    env.stop().await;
}

/// Two workers in a row that die before their session finished anything stop the row
/// on this server for the scan, as two runners that died would: nothing more is
/// claimed and no third worker starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_worker_crashes_in_a_row_stop_the_row_on_this_server_for_the_scan() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"],
        held: &["V1", "V2", "V3", "V4"],
        ..Default::default()
    });
    env.until_held("V1").await;
    env.spawner.child(0).unwrap().crash();
    env.until_local("the first crash settled", 10, |l| l.strikes == 1)
        .await;
    env.until_held("V2").await;
    assert_eq!(env.spawner.spawned(), 2);
    env.spawner.child(1).unwrap().crash();
    let after = env
        .until_local("the second crash settled", 10, |l| l.stopped)
        .await;
    assert_eq!(after.strikes, 2, "{after:#?}");
    assert_eq!(after.failures.len(), 2, "{after:#?}");
    assert!(after.failures.iter().any(|f| f.contains("A/V1.cbz")));
    assert!(after.failures.iter().any(|f| f.contains("A/V2.cbz")));
    // Stopped for the scan: nothing claimed, no session, no new worker.
    assert!(after.claims.is_empty(), "{after:#?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let later = env.local().await;
    assert!(
        later.claims.is_empty() && later.sessions.is_empty(),
        "{later:#?}"
    );
    assert_eq!(env.spawner.spawned(), 2);
    env.stop().await;
}

/// A volume that brings the worker down while its process takes longer to be reaped
/// than the host waits (a GPU driver's teardown at exit, here 3 s, ending with
/// SIGSEGV; the host kills what is left to reap it) is still a crash of the worker by
/// itself: the volume it was reading gets a failure record with the signal it ended
/// with and the session is a strike, and two such crashes in a row stop the row on this
/// server for the scan. Nothing brings such a volume back at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_whose_process_exits_slowly_is_blamed_and_two_stop_the_row_for_the_scan() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz"],
        held: &["V1", "V2", "V3", "V4"],
        ..Default::default()
    });
    let teardown = Duration::from_secs(3);
    env.until_held("V1").await;
    env.spawner
        .child(0)
        .unwrap()
        .crash_slowly(teardown, ExitInfo::signal(11));
    let after = env
        .until_local("the first crash settled", 20, |l| l.strikes == 1)
        .await;
    assert_eq!(after.failures.len(), 1, "{after:#?}");
    assert!(after.failures[0].contains("A/V1.cbz"), "{after:#?}");
    assert!(
        after
            .failure_text
            .contains("stopped unexpectedly (signal 11)"),
        "{}",
        after.failure_text
    );
    assert!(after.backoffs.is_empty(), "{:?}", after.backoffs);
    assert!(env.spawner.child(0).unwrap().killed_by_host(), "reaped");

    env.until_held("V2").await;
    assert_eq!(env.spawner.spawned(), 2);
    env.spawner
        .child(1)
        .unwrap()
        .crash_slowly(teardown, ExitInfo::signal(11));
    let after = env
        .until_local("the second crash settled", 20, |l| l.stopped)
        .await;
    assert_eq!(after.strikes, 2, "{after:#?}");
    assert_eq!(after.failures.len(), 2, "{after:#?}");
    assert!(after.failures.iter().any(|f| f.contains("A/V2.cbz")));
    assert!(after.claims.is_empty(), "{after:#?}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let later = env.local().await;
    assert!(
        later.claims.is_empty() && later.sessions.is_empty(),
        "{later:#?}"
    );
    assert_eq!(env.spawner.spawned(), 2, "no third worker this scan");
    env.until_gone(2).await;
    assert_eq!(env.exits(), [ExitInfo::signal(11), ExitInfo::signal(11)]);
    env.stop().await;
}

// --- a worker that does not start ------------------------------------------------------------

/// The first worker comes up and leaves when idle; the next one, woken by a volume,
/// does not start (`kind`). A worker that never said hello never saw the volume, so the
/// failure is this server's, not the volume's: a start backoff for its row (its error
/// naming why) and nothing else. The volume goes back to the queue with no failure
/// record, the session is no strike, this server's OCR stays registered and no worker
/// runs. Once the backoff is over, the next worker (which starts) reads it.
async fn a_wake_that_does_not_start(kind: Kind, says: &str) {
    let env = Env::start(Setup {
        idle_exit: Duration::from_millis(300),
        kinds: vec![(1, kind)],
        // A worker that never says hello is given up on soon.
        hello_wait: Duration::from_secs(2),
        // The backoff after one start failure: one poll interval.
        poll_interval: 1,
        ..Default::default()
    });
    env.until_local("this server's OCR is up", 10, |l| l.machine && l.lanes == 1)
        .await;
    env.until_gone(1).await;
    assert_eq!(env.exits(), [ExitInfo::code(0)], "it left when idle");

    env.arrive("A/V1.cbz", 3);

    let after = env
        .until_local("the start failure settled", 10, |l| !l.backoffs.is_empty())
        .await;
    let backoff = &after.backoffs[0];
    assert_eq!(backoff["failures"], 1, "{backoff}");
    let error = backoff["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("this server's OCR worker did not start") && error.contains(says),
        "{error}"
    );
    assert!(after.claims.is_empty(), "{after:#?}");
    assert!(after.failures.is_empty(), "no failure record: {after:#?}");
    assert_eq!(after.strikes, 0, "no strike: {after:#?}");
    assert!(after.sessions.is_empty(), "{after:#?}");
    assert!(after.machine && after.lanes == 1, "{after:#?}");
    assert_eq!(env.running(), 0);
    assert_eq!(env.factory.starts.load(Ordering::SeqCst), 1);

    // The volume was only put back: after the backoff a third worker reads it.
    env.until_installed(&["A/V1.mokuro"]).await;
    assert_eq!(env.workers.attempts.load(Ordering::SeqCst), 3);
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(end.failures.is_empty(), "{end:#?}");
    assert_eq!(end.strikes, 0, "{end:#?}");
    assert_eq!(
        env.factory.starts.load(Ordering::SeqCst),
        1,
        "no LocalUp again"
    );
    env.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_cannot_be_spawned_at_a_wake_backs_the_row_off() {
    a_wake_that_does_not_start(Kind::SpawnError, "it could not be started").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_says_failed_at_a_wake_backs_the_row_off() {
    a_wake_that_does_not_start(
        Kind::Failed("the OCR backend did not load"),
        "the OCR backend did not load",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_exits_before_its_hello_at_a_wake_backs_the_row_off() {
    a_wake_that_does_not_start(Kind::ExitEarly(3), "exit status 3").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_never_says_hello_at_a_wake_backs_the_row_off() {
    a_wake_that_does_not_start(Kind::SlowHello, "did not start within").await;
}

/// A session whose models do not load in a worker that is up (it said hello) keeps the
/// rule of a runner that failed to open on this server: the volume it was opened for
/// gets a failure record, the session is a strike and its row backs off. The worker
/// itself stays up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_fails_to_open_in_a_running_worker_blames_its_volume() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz"],
        fail_open: Some("the models did not load on gpu:0"),
        ..Default::default()
    });
    let after = env
        .until_local("the open failure settled", 10, |l| !l.failures.is_empty())
        .await;
    assert_eq!(after.failures, ["A/V1.cbz"], "{after:#?}");
    assert!(
        after
            .failure_text
            .contains("the models did not load on gpu:0"),
        "{}",
        after.failure_text
    );
    assert_eq!(after.strikes, 1, "{after:#?}");
    assert_eq!(after.backoffs.len(), 1, "{after:#?}");
    let error = after.backoffs[0]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("the models did not load on gpu:0"),
        "{error}"
    );
    assert!(
        after.claims.is_empty() && after.sessions.is_empty(),
        "{after:#?}"
    );
    assert_eq!(env.spawner.spawned(), 1);
    assert_eq!(env.running(), 1, "the worker stays up");
    env.stop().await;
}

/// Workers replaced one after the other under a backlog: each volume is read, once, by one
/// of them, the next starts only when the last is gone, and nobody hears of a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replaced_workers_read_every_volume_of_a_backlog_once() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz", "A/V5.cbz"],
        recycle_sessions: Some(1),
        ..Default::default()
    });
    env.until_installed(&[
        "A/V1.mokuro",
        "A/V2.mokuro",
        "A/V3.mokuro",
        "A/V4.mokuro",
        "A/V5.mokuro",
    ])
    .await;
    let end = env
        .until_local("nothing claimed, taking work", 10, |l| {
            l.claims.is_empty() && l.sessions.is_empty() && !l.paused
        })
        .await;
    assert!(end.failures.is_empty() && !end.stopped, "{end:#?}");
    assert_eq!((end.strikes, end.backoffs.len()), (0, 0), "{end:#?}");
    let mut read = env.workers.engine.read.lock().clone();
    read.sort();
    assert_eq!(read, ["V1", "V2", "V3", "V4", "V5"]);
    assert!(env.spawner.spawned() >= 3, "{}", env.spawner.spawned());
    assert_eq!(env.workers.most_at_once.load(Ordering::SeqCst), 1);
    assert!(env.exits().iter().all(|e| e.code == Some(0)));
    env.stop().await;
}

/// The worker that comes after a replaced one does not start: the volumes are back with
/// the scheduler by then, so it is a start that failed, which backs the row off, and no
/// volume's failure. After that the backlog is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replacement_that_does_not_start_blames_no_volume_of_the_backlog() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz", "A/V5.cbz"],
        kinds: vec![(1, Kind::ExitEarly(3))],
        poll_interval: 1,
        recycle_sessions: Some(1),
        ..Default::default()
    });
    let after = env
        .until_local("the failed start settled", 20, |l| !l.backoffs.is_empty())
        .await;
    let says = "this server's OCR worker did not start";
    let error = after.backoffs[0]["error"].as_str().unwrap_or_default();
    assert!(error.contains(says), "{error}");
    assert!(after.failures.is_empty(), "no failure record: {after:#?}");
    assert_eq!(after.strikes, 0, "no strike: {after:#?}");
    env.until_installed(&[
        "A/V1.mokuro",
        "A/V2.mokuro",
        "A/V3.mokuro",
        "A/V4.mokuro",
        "A/V5.mokuro",
    ])
    .await;
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(end.failures.is_empty() && !end.stopped, "{end:#?}");
    env.stop().await;
}

/// The worker crashes in the middle of a volume while it is being replaced: that volume
/// is recorded as failed, as after any crash, and the one that had gone back is read by
/// the next worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_crashes_while_it_is_replaced_fails_the_volume_it_read() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"],
        held: &["V1", "V2"],
        poll_interval: 600,
        recycle_sessions: Some(1),
        overlap: 2,
        ..Default::default()
    });
    // Both are being read when V1 ends.
    env.until_held("V1").await;
    env.until_held("V2").await;
    env.release("V1");
    env.until_local("being replaced", 10, |l| l.paused).await;
    env.spawner.child(0).unwrap().crash();
    env.until_installed(&["A/V1.mokuro", "A/V3.mokuro"]).await;
    let after = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert_eq!(after.failures.len(), 1, "{after:#?}");
    assert!(after.failures[0].contains("V2.cbz"), "{after:#?}");
    env.stop().await;
}

/// A benchmark asked for while a worker past its limit reads: the session it cancels ends,
/// so the worker may be replaced just as the benchmark is sent. It runs, on that one before
/// it goes or on the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_benchmark_sent_as_the_worker_is_replaced_runs() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz"],
        pages: 8,
        held: &["V1"],
        recycle_sessions: Some(1),
        ..Default::default()
    });
    env.until_held("V1").await;
    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        pages: Some(json!(6)),
        ..Default::default()
    };
    env.ocr
        .ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    env.release("V1");
    let until = Instant::now() + Duration::from_secs(60);
    let done = loop {
        let now = env.ocr.ask(|s| s.bench_get("g-1", "local")).await.unwrap();
        if now["state"] != "running" && now["state"] != "queued" {
            break now;
        }
        assert!(Instant::now() < until, "the benchmark did not end: {now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    env.until_installed(&["A/V1.mokuro", "A/V2.mokuro"]).await;
    // The worker past its limit goes, also when it read both itself (the scheduler may hand
    // them out between the benchmark's result and its end), and the next volume is a new
    // one's.
    env.until_gone(1).await;
    let had = env.spawner.spawned();
    env.arrive("A/V3.cbz", 3);
    env.until_installed(&["A/V3.mokuro"]).await;
    assert!(env.spawner.spawned() > had, "{had}");
    env.stop().await;
}

/// The process of a worker that crashed while it was being replaced takes longer to go than
/// a start would wait for it (a GPU driver's teardown). A benchmark asked for meanwhile
/// waits for that, is sent once, and runs on the new worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_benchmark_waits_for_an_old_worker_that_is_slow_to_go() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz"],
        pages: 8,
        held: &["V1", "V2"],
        poll_interval: 600,
        recycle_sessions: Some(1),
        overlap: 2,
        exit_wait: Duration::from_secs(1),
        ..Default::default()
    });
    env.until_held("V1").await;
    env.until_held("V2").await;
    env.release("V1");
    env.until_local("being replaced", 10, |l| l.paused).await;
    let old = env.spawner.child(0).unwrap();
    // (The host gives its sessions up 4 s after a crash, and starts would fail from then.)
    old.crash_slowly(Duration::from_secs(7), ExitInfo::signal(9));
    env.until_local("the crash settled", 15, |l| l.sessions.is_empty())
        .await;
    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        pages: Some(json!(6)),
        ..Default::default()
    };
    env.ocr
        .ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    let until = Instant::now() + Duration::from_secs(60);
    let done = loop {
        let there = old.running();
        let now = env.ocr.ask(|s| s.bench_get("g-1", "local")).await.unwrap();
        if there && old.running() {
            assert_eq!(now["state"], "queued", "{now}");
            assert!(env.local().await.paused || !old.running());
        }
        if now["state"] != "running" && now["state"] != "queued" {
            break now;
        }
        assert!(Instant::now() < until, "the benchmark did not end: {now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(env.exits()[0], ExitInfo::signal(9));
    assert_eq!(env.spawner.spawned(), 2, "one start for one benchmark");
    env.stop().await;
}

/// The device is lost at V2. The scheduler hears of that volume before it hears that its
/// session cannot go on, and hands out V4 at once: that one only arrives when the session
/// has ended. Nobody read it, so it is nobody's failure, and it is read next. (V3 the
/// runner had already.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_volume_that_crosses_its_sessions_end_is_not_its_failure() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz", "A/V2.cbz", "A/V3.cbz", "A/V4.cbz", "A/V5.cbz"],
        held: &["V1", "V2"],
        poll_interval: 600,
        late_volumes: true,
        ..Default::default()
    });
    env.workers.engine.fatal.lock().insert("V2".into());
    env.until_held("V1").await;
    env.release("V1");
    env.until_held("V2").await;
    env.until_local("V3 handed out", 10, |l| {
        l.claims.iter().any(|(rel, ..)| rel == "A/V3.cbz")
    })
    .await;
    env.release("V2");
    env.until_installed(&["A/V1.mokuro", "A/V4.mokuro", "A/V5.mokuro"])
        .await;
    let crossed = env.factory.crossed.as_ref().unwrap();
    assert!(crossed.load(Ordering::SeqCst) >= 1, "nothing was late");
    let after = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(
        after.failures.iter().any(|f| f.contains("V2.cbz")),
        "{after:#?}"
    );
    assert!(
        !after.failures.iter().any(|f| f.contains("V4.cbz")),
        "{after:#?}"
    );
    assert!(!after.stopped, "{after:#?}");
    env.stop().await;
}

/// The worker dies (an OOM kill, a driver's segfault) while its session's models load:
/// the runner had read nothing, so no volume is to blame. The row backs off, the volume
/// goes back to the queue unrecorded, and the session is no strike. A worker that dies
/// so at every start keeps the row backing off, longer each time, so it never loops at
/// full speed; once the models load, the volume is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_dies_before_its_session_is_ready_blames_no_volume() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz"],
        load_held: true,
        // The backoff after n start failures: 1 s x 4^(n-1).
        poll_interval: 1,
        ..Default::default()
    });
    let opening = env.workers.engine.opening.clone();
    eventually("the first load began", 10, || {
        opening.load(Ordering::SeqCst) == 1
    })
    .await;
    let before = env.local().await;
    assert!(
        before.sessions.len() == 1 && !before.sessions[0].2,
        "one session, not ready: {before:#?}"
    );
    let sid = before.sessions[0].0.clone();
    env.spawner.child(0).unwrap().crash();

    let after = env
        .until_local("the first crash settled", 10, |l| !l.backoffs.is_empty())
        .await;
    let backoff = &after.backoffs[0];
    assert_eq!(backoff["failures"], 1, "{backoff}");
    let error = backoff["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("stopped unexpectedly") && error.contains("before this session was ready"),
        "{error}"
    );
    assert!(after.failures.is_empty(), "no failure record: {after:#?}");
    assert_eq!(after.strikes, 0, "no strike: {after:#?}");
    assert!(
        after.claims.iter().all(|c| c.1.as_deref() != Some(&sid)),
        "{after:#?}"
    );
    assert!(after.machine, "this server's OCR stays registered");
    let first_until = backoff["until"].as_f64().unwrap();

    // The next start dies the same way: a second failure, and a longer wait.
    eventually("the second load began", 15, || {
        opening.load(Ordering::SeqCst) == 2
    })
    .await;
    assert_eq!(env.spawner.spawned(), 2);
    env.spawner.last().unwrap().crash();
    let again = env
        .until_local("the second crash settled", 10, |l| {
            l.backoffs.first().is_some_and(|b| b["failures"] == 2)
        })
        .await;
    let second_until = again.backoffs[0]["until"].as_f64().unwrap();
    assert!(
        second_until - first_until >= 3.9,
        "the second wait (4 s) began after the first (1 s) ended: {first_until} {second_until}"
    );
    assert!(again.failures.is_empty(), "{again:#?}");
    assert_eq!(again.strikes, 0, "{again:#?}");
    assert!(!again.stopped, "{again:#?}");

    // The models load now: the next worker reads the volume.
    env.workers.engine.load_held.store(false, Ordering::SeqCst);
    env.until_installed(&["A/V1.mokuro"]).await;
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(end.failures.is_empty(), "{end:#?}");
    assert_eq!(end.strikes, 0, "{end:#?}");
    assert_eq!(env.spawner.spawned(), 3);
    assert_eq!(
        env.factory.starts.load(Ordering::SeqCst),
        1,
        "no LocalUp again"
    );
    env.stop().await;
}

/// The host kills a worker that breaks the protocol (here: a second `hello`) while a
/// ready session reads a volume. The session is not blamed for that: its volume goes
/// back to the queue unrecorded, it is no strike and its row does not back off (its
/// runner had started). But what it read may be what broke the worker, so the volume
/// waits for the next scan (here an upload's) rather than bring a new worker down at
/// once, again and again; then the next worker reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_the_host_kills_blames_no_session_and_its_volumes_wait_for_the_next_scan() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz"],
        held: &["V1"],
        kinds: vec![(0, Kind::Injecting)],
        // No walk starts a scan while the test looks.
        poll_interval: 600,
        ..Default::default()
    });
    env.until_held("V1").await;
    let before = env
        .until_local("ready, reading V1", 10, |l| {
            l.sessions.len() == 1 && l.sessions[0].2
        })
        .await;
    let sid = before.sessions[0].0.clone();
    let machine = env.workers.engine.describe();
    let again = FromWorker::Hello(Box::new(Hello {
        protocol: WORKER_PROTOCOL,
        version: bunko_processor::worker::VERSION.into(),
        pid: 1,
        catalog: machine.catalog,
        host: machine.host,
        report: Value::Null,
    }));
    let inject = env.workers.inject.lock().clone().unwrap();
    inject.send(again).unwrap();

    let after = env
        .until_local("the kill settled", 10, |l| {
            !l.sessions.iter().any(|s| s.0 == sid)
        })
        .await;
    assert!(env.spawner.child(0).unwrap().killed_by_host());
    assert!(after.failures.is_empty(), "no failure record: {after:#?}");
    assert_eq!(after.strikes, 0, "no strike: {after:#?}");
    assert!(
        after.backoffs.is_empty(),
        "no backoff: {:?}",
        after.backoffs
    );
    assert!(
        after.claims.iter().all(|c| c.1.as_deref() != Some(&sid)),
        "{after:#?}"
    );
    tokio::time::sleep(Duration::from_secs(1)).await;
    let between = env.local().await;
    assert!(
        between.claims.is_empty() && between.sessions.is_empty(),
        "not again this scan: {between:#?}"
    );
    assert_eq!(env.spawner.spawned(), 1, "no worker woken for it this scan");
    // An upload starts the next scan, which offers it again.
    env.release("V1");
    env.arrive("A/V2.cbz", 3);
    env.until_installed(&["A/V1.mokuro", "A/V2.mokuro"]).await;
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(end.failures.is_empty(), "{end:#?}");
    assert_eq!(end.strikes, 0, "{end:#?}");
    assert_eq!(env.spawner.spawned(), 2);
    env.stop().await;
}

// --- no worker running ----------------------------------------------------------------------

/// Paused while no worker runs, this server's lanes go (the host says the pause as the
/// worker's hub would); a volume that arrives meanwhile wakes no worker. Resumed, the
/// lanes come back and the volume is read by a new worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_while_no_worker_runs_takes_the_lanes_away_and_a_resume_brings_them_back() {
    let env = Env::start(Setup {
        idle_exit: Duration::from_millis(300),
        ..Default::default()
    });
    env.until_local("this server's OCR is up", 10, |l| l.machine && l.lanes == 1)
        .await;
    env.until_gone(1).await;

    env.pause.send_replace(Some(paused()));
    let now = env
        .until_local("paused, no lanes", 10, |l| l.paused && l.lanes == 0)
        .await;
    assert!(now.machine);
    env.arrive("A/V1.cbz", 3);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let now = env.local().await;
    assert!(now.claims.is_empty() && now.sessions.is_empty(), "{now:#?}");
    assert_eq!(env.spawner.spawned(), 1, "a paused machine wakes no worker");

    env.pause.send_replace(None);
    env.until_local("resumed, a lane again", 10, |l| !l.paused && l.lanes == 1)
        .await;
    env.until_installed(&["A/V1.mokuro"]).await;
    assert_eq!(env.spawner.spawned(), 2);
    assert!(env.local().await.failures.is_empty());
    env.stop().await;
}

/// A worker that left when idle is started again by the next volume, which it reads;
/// it leaves again, and the next volume starts a third. Never two at once, and this
/// server's OCR is registered once for all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_idle_exit_a_new_volume_starts_a_new_worker_never_two_at_once() {
    let env = Env::start(Setup {
        idle_exit: Duration::from_millis(300),
        ..Default::default()
    });
    env.until_gone(1).await;
    for (n, rel) in [(2, "A/V1"), (3, "B/V1")] {
        env.arrive(&format!("{rel}.cbz"), 3);
        env.until_installed(&[&format!("{rel}.mokuro")]).await;
        assert_eq!(env.spawner.spawned(), n);
        env.until_gone(n).await;
    }
    assert_eq!(
        env.exits(),
        [ExitInfo::code(0), ExitInfo::code(0), ExitInfo::code(0)]
    );
    assert_eq!(env.workers.most_at_once.load(Ordering::SeqCst), 1);
    assert_eq!(env.factory.starts.load(Ordering::SeqCst), 1);
    let end = env.local().await;
    assert!(end.machine && end.failures.is_empty(), "{end:#?}");
    assert!(env.scratch().is_empty(), "{:?}", env.scratch());
    env.stop().await;
}

/// A benchmark of this server while its worker is gone wakes one, which runs it to
/// the end; the result is this server's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_benchmark_while_no_worker_runs_wakes_one_that_runs_it() {
    let env = Env::start(Setup {
        volumes: &["S/V1.cbz"],
        pages: 8,
        idle_exit: Duration::from_millis(300),
        ..Default::default()
    });
    env.until_installed(&["S/V1.mokuro"]).await;
    // (The first worker may have left before the scan began: count from here.)
    let before = env.spawner.spawned();
    env.until_gone(before).await;

    let req = bunko_server::ocr::BenchRequest {
        key: "g-1".into(),
        processor: "local".into(),
        pages: Some(json!(6)),
        ..Default::default()
    };
    env.ocr
        .ask(move |s| s.bench_enqueue(req))
        .await
        .unwrap()
        .expect("queued");
    let until = Instant::now() + Duration::from_secs(60);
    let done = loop {
        let now = env.ocr.ask(|s| s.bench_get("g-1", "local")).await.unwrap();
        if now["state"] != "running" && now["state"] != "queued" {
            break now;
        }
        assert!(Instant::now() < until, "the benchmark did not end: {now}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(env.spawner.spawned(), before + 1, "a worker woken for it");
    assert_eq!(env.workers.most_at_once.load(Ordering::SeqCst), 1);
    // Its scratch went with it, and the worker leaves again once idle.
    env.until_gone(before + 1).await;
    eventually("an empty scratch directory", 10, || {
        env.scratch().is_empty()
    })
    .await;
    env.stop().await;
}

// --- this server's OCR turned off ---------------------------------------------------------------

/// Turning this server's OCR off while its first worker is still starting (it says no
/// hello) calls the start off at once: no `LocalUp`, the worker killed, nothing left
/// running. Turned on again, a new worker comes up and reads what arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_off_while_the_worker_starts_kills_it_and_turning_on_again_works() {
    let env = Env::start(Setup {
        kinds: vec![(0, Kind::SlowHello)],
        ..Default::default()
    });
    eventually("the first worker starting", 10, || env.running() == 1).await;
    // Still starting, not failed by itself.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(env.exits().is_empty() && env.running() == 1);

    env.set_local(false).await;
    let began = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(1),
        env.ocr.stop_local("local processing was turned off"),
    )
    .await
    .expect("stop_local waited for the worker's hello");
    assert!(began.elapsed() < Duration::from_secs(1));
    eventually("the starting worker killed", 5, || env.running() == 0).await;
    let child = env.spawner.child(0).unwrap();
    assert!(child.killed_by_host());
    eventually("its end reaped", 5, || !child.running()).await;
    let (was_up, machine) = env
        .ocr
        .ask(|s| (s.local_was_up, s.machines.contains_key("local")))
        .await
        .unwrap();
    assert_eq!((was_up, machine), (false, false), "no LocalUp");

    env.set_local(true).await;
    env.until_local("this server's OCR is up", 10, |l| l.machine && l.lanes == 1)
        .await;
    env.arrive("A/V1.cbz", 3);
    env.until_installed(&["A/V1.mokuro"]).await;
    assert_eq!(env.spawner.spawned(), 2);
    assert_eq!(env.factory.starts.load(Ordering::SeqCst), 2);
    assert_eq!(env.workers.most_at_once.load(Ordering::SeqCst), 1);
    env.stop().await;
}

/// Turning this server's OCR off mid-volume through the worker host keeps the rules of
/// turning it off in-process: a volume that is not being installed goes back to the
/// queue unrecorded, a result already being installed completes, the worker leaves,
/// and nothing is left in `.processing`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn turning_off_mid_volume_returns_the_claims_and_completes_the_install_under_way() {
    let env = Env::start(Setup {
        held: &["V2"],
        ..Default::default()
    });
    *env.locks.held.lock() = Some(PathBuf::from("A/V1.mokuro"));
    ocr_common::write_cbz(&env.lib.join("A/V1.cbz"), 3);
    ocr_common::write_cbz(&env.lib.join("A/V2.cbz"), 3);
    env.ocr.archive_arrived(&env.lib.join("A/V1.cbz"));
    env.ocr.archive_arrived(&env.lib.join("A/V2.cbz"));
    // V1 is read and being installed (held at its lock); V2 is mid-volume.
    eventually("V1's install under way", 20, || {
        env.locks.entered.load(Ordering::SeqCst)
    })
    .await;
    env.until_held("V2").await;
    let before = env.local().await;
    assert_eq!(before.claims.len(), 2, "{before:#?}");
    assert!(
        before.claims.iter().any(|c| c.0 == "A/V1.cbz" && c.3),
        "V1 settling: {before:#?}"
    );

    let applied = env.set_local(false).await;
    assert_eq!(applied["returned"], 1, "{applied}");
    let now = env.local().await;
    assert!(
        !now.machine && now.lanes == 0 && now.sessions.is_empty(),
        "{now:#?}"
    );
    assert_eq!(now.claims.len(), 1, "only the install under way: {now:#?}");
    assert!(now.claims[0].0 == "A/V1.cbz" && now.claims[0].3);

    // The worker leaves (its held volume cancelled), and the install completes.
    env.until_gone(1).await;
    assert_eq!(env.exits(), [ExitInfo::code(0)]);
    assert!(!env.spawner.child(0).unwrap().killed_by_host());
    *env.locks.held.lock() = None;
    env.until_installed(&["A/V1.mokuro"]).await;
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(
        end.failures.is_empty(),
        "turning it off records nothing: {end:#?}"
    );
    assert!(!env.installed("A/V2.mokuro"));
    eventually("an empty scratch directory", 10, || {
        env.scratch().is_empty()
    })
    .await;
    assert_eq!(env.spawner.spawned(), 1);
    env.stop().await;
}

// --- late events --------------------------------------------------------------------------------

/// Events a worker says about a session the scheduler already ended (it was stopped:
/// its archive was replaced mid-volume) are nobody's: the worker winding it down says
/// them, and so does the test, every kind of session event for that session and for one
/// never opened. Nothing is recorded, installed or claimed for them, and the volume's
/// next session, on the same worker, is untouched and finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_events_for_a_session_already_ended_change_nothing() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz"],
        held: &["V1"],
        kinds: vec![(0, Kind::Injecting)],
        // The replaced volume is offered again at the next scan.
        poll_interval: 1,
        ..Default::default()
    });
    env.until_held("V1").await;
    let before = env
        .until_local("V1's session ready", 10, |l| {
            l.sessions.len() == 1 && l.sessions[0].2
        })
        .await;
    let (old_sid, old_order, _, _) = before.sessions[0].clone();
    let old_claim = old_order[0].clone();

    // Replaced mid-volume: the session is stopped, the new archive queued again.
    env.arrive("A/V1.cbz", 4);
    let next = env
        .until_local("a new session for V1", 10, |l| {
            l.sessions.len() == 1 && l.sessions[0].0 != old_sid && !l.claims.is_empty()
        })
        .await;
    let (new_sid, new_order, _, _) = next.sessions[0].clone();
    assert!(next.failures.is_empty(), "{next:#?}");

    let late = |sid: &str, claim: &str| {
        let (sid, claim) = (sid.to_string(), claim.to_string());
        vec![
            Event::Ready {
                sid: sid.clone(),
                startup_seconds: 0.5,
                weights: Default::default(),
                stage_workers: Default::default(),
                queue_capacity: Default::default(),
                stage_device: Default::default(),
                pipeline: String::new(),
                precision: None,
            },
            Event::VolumeStarted {
                sid: sid.clone(),
                id: claim.clone(),
                pages: 3,
            },
            Event::Page {
                sid: sid.clone(),
                id: claim.clone(),
                done: 2,
                total: 3,
            },
            Event::Stats {
                sid: sid.clone(),
                pipeline: json!({}),
                cpu_pressure: Some(0.1),
                other_cpu: None,
            },
            Event::Fetch {
                sid: sid.clone(),
                id: claim.clone(),
                state: "ready".into(),
                detail: Default::default(),
            },
            Event::VolumeDone {
                sid: sid.clone(),
                id: claim.clone(),
                pages: 3,
                failed_pages: 0,
                seconds: 1.0,
                stats: Value::Null,
                cpu_pressure: None,
                other_cpu: None,
                sidecar_sha256: Some("0".repeat(64)),
            },
            Event::VolumeFailed {
                sid: sid.clone(),
                id: claim.clone(),
                error: "every page failed".into(),
            },
            Event::VolumeReturned {
                sid: sid.clone(),
                id: claim.clone(),
                class: "stalled".into(),
                error: "late".into(),
                detail: Default::default(),
            },
            Event::Released {
                claims: vec![claim.clone()],
            },
            Event::Fatal {
                sid: sid.clone(),
                error: "the recognizer is gone".into(),
            },
            Event::Exit {
                sid,
                returncode: Some(1),
                unfinished: None,
            },
        ]
    };
    let inject = env
        .workers
        .inject
        .lock()
        .clone()
        .expect("the injecting worker");
    for event in late(&old_sid, &old_claim)
        .into_iter()
        .chain(late("0123456789ab", "v999999"))
    {
        inject.send(FromWorker::Event(event)).unwrap();
    }
    // A marker after them: once the scheduler has it, it has handled them all.
    inject
        .send(FromWorker::Event(Event::UpdateStatus(UpdateReport {
            state: "idle".into(),
            version: Some("marker".into()),
            ..Default::default()
        })))
        .unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let marker = env
            .ocr
            .ask(|s| {
                s.machines
                    .get("local")
                    .and_then(|m| m.update.as_ref())
                    .and_then(|u| u.version.clone())
            })
            .await
            .flatten();
        if marker.as_deref() == Some("marker") {
            break;
        }
        assert!(Instant::now() < until, "the late events were not handled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let now = env.local().await;
    assert!(now.failures.is_empty(), "{now:#?}");
    assert_eq!(now.sessions.len(), 1, "{now:#?}");
    assert_eq!(now.sessions[0].0, new_sid);
    assert_eq!(now.sessions[0].1, new_order, "the new session's claims");
    assert_eq!(
        now.sessions[0].3, 0,
        "nothing completed by a late volume_done"
    );
    assert_eq!(now.claims.len(), 1, "{now:#?}");
    assert_eq!(now.claims[0].1.as_deref(), Some(new_sid.as_str()));
    assert!(!now.claims[0].3, "a late volume_done installs nothing");
    assert!(now.backoffs.is_empty() && now.strikes == 0, "{now:#?}");
    assert!(!env.installed("A/V1.mokuro"));
    let results = env.ocr.ask(|s| s.results.len()).await.unwrap();
    assert_eq!(results, 0);

    // The new session finishes on the same worker.
    env.release("V1");
    env.until_installed(&["A/V1.mokuro"]).await;
    let end = env
        .until_local("nothing claimed", 10, |l| l.claims.is_empty())
        .await;
    assert!(end.failures.is_empty(), "{end:#?}");
    assert_eq!(env.spawner.spawned(), 1);
    let sidecar = std::fs::read_to_string(env.lib.join("A/V1.mokuro")).unwrap();
    let pages = serde_json::from_str::<Value>(&sidecar).unwrap()["pages"]
        .as_array()
        .map(Vec::len);
    assert_eq!(pages, Some(4), "read from the archive that replaced it");
    env.stop().await;
}

// --- the server stopping ------------------------------------------------------------------------

/// The server stopping while its worker reads a volume is over well within the local
/// wind-down's bound: the worker is told to leave, its volume is cancelled, it is gone
/// when the stop returns, and nothing is recorded or installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_server_stopping_mid_volume_ends_its_worker_before_the_stop_returns() {
    let env = Env::start(Setup {
        volumes: &["A/V1.cbz"],
        held: &["V1"],
        ..Default::default()
    });
    env.until_held("V1").await;
    let child = env.spawner.child(0).unwrap();
    let workers = env.workers.clone();
    let exits = env.factory.exits.clone();
    let lib = env.lib.clone();
    let db = env.ocr.db().cloned().unwrap();
    let began = Instant::now();
    env.stop.cancel();
    tokio::time::timeout(Duration::from_secs(15), env.ocr.stop())
        .await
        .expect("the stop took longer than LOCAL_STOP_WAIT");
    let took = began.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(workers.running.load(Ordering::SeqCst), 0);
    assert!(!child.running());
    assert!(!child.killed_by_host(), "it left when told");
    assert_eq!(*exits.lock(), [ExitInfo::code(0)]);
    assert!(!lib.join("A/V1.mokuro").exists());
    assert!(db.get_ocr_sidecar("A/V1.mokuro").unwrap().is_none());
}
