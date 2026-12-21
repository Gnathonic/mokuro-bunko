//! [`OcrControl`]: the public handle of the OCR orchestrator, its dependencies and the
//! in-process processor hook.
//!
//! # Wiring (for the orchestrator)
//!
//! ```text
//! let ocr = OcrControl::new(OcrDeps { core, db, facts, locks, local, clock: None });
//! ocr.start(stop.child_token());                       // the scheduler thread (+ local)
//! app modules:  ocr::processor_router(ocr.clone())     // /_processor/*
//!               ocr::queue_router(ocr.clone())         // /queue, /queue/api/*
//! layer:        from_fn_with_state(Some(ocr), ocr::queue_file::middleware)
//!               (before the DAV fallback: /mokuro-reader/.mokuro-queue.json)
//! DavHooks:     server_dav_hooks.add_listener(Arc::new(ocr.clone()))   (arrivals,
//!               removals, the PUT follow-up headers)
//! admin:        AdminDeps.ocr = Arc::new(ocr.clone()); drop_processors → drop_account
//! accounts:     health = Some(Arc::new(ocr.clone()))
//! shutdown:     ocr.stop().await   (after the HTTP server stops)
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bunko_core::Config;
use bunko_db::Database;
use bunko_proto::{Catalog, Event, HostInfo, Op};
use bunko_sched::rate::{Clock, SystemClock};
use futures_util::future::BoxFuture;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::sched::{self, Exec, Msg, SchedDeps, Scheduler, Settings};
use super::types::{self, LibraryFacts, PathLocks};
use super::{actor, api, queue_api, queue_file, series_queue, upgrade};
use crate::core::Core;

pub use super::sched::BenchRequest;
pub use super::types::{DavLocks, FileFacts, Job};

/// What this server's local processor hands back when started (full build).
pub struct LocalChannels {
    /// Ops in (bunko-processor's `LocalLink.ops`).
    pub ops: mpsc::Sender<Op>,
    /// Events out, bounded: a processor faster than the scheduler waits instead of
    /// queueing in the server's memory (bunko-processor's `LocalLink.events` or
    /// `HostLink.events`, as it comes).
    pub events: mpsc::Receiver<Event>,
    pub catalog: Catalog,
    pub host: HostInfo,
    /// Ends once the processor has left (its op sender dropped) and its sessions wound
    /// down, their models freed (bunko-processor's `LocalLink::take_finished`). The
    /// server's stop awaits it, so no OCR thread is still running, and no model still
    /// held, when the process exits.
    pub finished: Option<tokio::task::JoinHandle<()>>,
    /// Bumped when a later worker of this start says it runs other engines, devices or
    /// host than `catalog` and `host` (bunko-processor's `HostLink.changed`): this
    /// machine is then registered again once nothing of it is in flight. None: what it
    /// runs never changes.
    pub changed: Option<tokio::sync::watch::Receiver<u64>>,
}

/// How long the server's stop waits for its local processor to wind down (the
/// processor itself gives its sessions 10 s; a stage finishing its page can add to it).
const LOCAL_STOP_WAIT: Duration = Duration::from_secs(15);

/// How often a registration of this server's OCR that waits for its claims to end
/// ([`OcrControl::register_local_again`]) looks again.
const LOCAL_CLAIMS_POLL: Duration = Duration::from_millis(250);

/// The waits before this server's OCR is started again after a start failed while
/// local processing is on: after the first failure, the second, the third, and then
/// after every later one.
pub const LOCAL_RETRY_STEPS: [Duration; 4] = [
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
    Duration::from_secs(1800),
];

/// The wait after the `failures`-th failed start in a row: the steps in turn, the last
/// one from then on.
fn local_retry_delay(steps: &[Duration], failures: u32) -> Duration {
    let i = (failures.max(1) as usize - 1).min(steps.len().saturating_sub(1));
    steps.get(i).copied().unwrap_or(LOCAL_RETRY_STEPS[0])
}

/// A wait for the log: `30 s`, `2 min`.
fn wait_text(wait: Duration) -> String {
    let secs = wait.as_secs();
    if secs == 0 {
        format!("{} ms", wait.as_millis())
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// A start of this server's local processor under way ([`LocalProcessorFactory::start`]).
pub type LocalStart = BoxFuture<'static, Result<LocalChannels, String>>;

/// Tests only: what a start awaits just before it takes its cancel token
/// ([`OcrControl::set_local_start_gate`]).
pub type LocalStartGate = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// The binary's hook that starts this server's local processor over the real engines.
/// The lite build passes none: `ocr.local_processing` is then off.
pub trait LocalProcessorFactory: Send + Sync {
    /// Start it; sidecars land in `<results_dir>/<sid>/<claim>/<name>`. Starting may take
    /// long and may fail. `cancel` is cancelled when the start is no longer wanted
    /// (OCR on this machine turned off, restarted, the server stopping). The future must
    /// then end promptly: with an error once it has undone what it started (a process it
    /// spawned is killed), or with the channels of what came up all the same (a worker
    /// whose hello won the race), which the server lets go and whose `finished` it waits
    /// for before the next start. The server waits for it at most 15 s.
    fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart;

    /// The configuration the server's scheduler runs with (its OCR settings: the backend,
    /// `ocr.concurrency`, the Vulkan runtimes), given before every start and at every
    /// settings apply: what this server's OCR runs with, so that it and the scheduler
    /// never disagree (the binary's workers get it on their command line, not from the
    /// config file).
    fn configure(&self, _config: &Config) {}

    /// The background install of this server's OCR backend (the pack for its GPU and
    /// the models), when the binary runs one. While it runs the local processor waits;
    /// each install that finishes (re)starts it.
    fn installer(&self) -> Option<Arc<dyn BackgroundInstall>> {
        None
    }

    /// The licence classes this build's OCR runs (`gpl-models`, `nc-models`). The
    /// default runs every class.
    fn license_classes(&self) -> Vec<bunko_core::engines::LicenseClass> {
        use bunko_core::engines::LicenseClass;
        vec![
            LicenseClass::Permissive,
            LicenseClass::Gpl,
            LicenseClass::NonCommercial,
        ]
    }
}

/// The OCR backend install a server runs in the background while it serves.
pub trait BackgroundInstall: Send + Sync {
    /// Where it stands (None: none ran since the start).
    fn view(&self) -> Option<bunko_proto::OcrInstall>;

    /// An install is running now.
    fn running(&self) -> bool {
        self.view().is_some_and(|v| v.running())
    }

    /// Start one (or retry a failed one) unless one runs: `Ok(true)` when one runs now,
    /// `Ok(false)` when there is nothing to install (or automatic installs are off),
    /// `Err` why it cannot start.
    fn start(&self) -> Result<bool, String>;

    /// [`Self::start`] for a settings change (local processing turned on), which is no
    /// retry: what an earlier failure says to wait for still waits. Same answer.
    fn start_for_settings(&self) -> Result<bool, String> {
        self.start()
    }

    /// Bumped each time an install ends (done or failed): the local processor (re)starts
    /// with what is installed then, when that is a backend ([`Self::backend_ready`]).
    fn finished(&self) -> tokio::sync::watch::Receiver<u64>;

    /// This machine has what its enabled OCR generations need from the backend (a pack
    /// is in place, or none is needed). False after an install that failed with no
    /// pack in place: this server's OCR then waits for the retry instead of starting
    /// without the backend.
    fn backend_ready(&self) -> bool {
        true
    }
}

/// Why [`OcrControl::ask_within`] got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswered {
    /// The scheduler is not running.
    Stopped,
    /// It did not get to the question in time.
    Busy,
}

/// What the OCR module is handed.
pub struct OcrDeps {
    pub core: Core,
    pub db: Option<Arc<Database>>,
    /// Page counts / missing pages / recompile hook (bunko-library over the database).
    pub facts: Arc<dyn LibraryFacts>,
    /// The DAV write locks (`Arc::new(DavLocks(locks))`).
    pub locks: PathLocks,
    pub local: Option<Arc<dyn LocalProcessorFactory>>,
    /// None: the system clock.
    pub clock: Option<Arc<dyn Clock>>,
}

/// How long [`OcrControl::ask`] waits for the scheduler.
pub const ASK_WAIT: Duration = Duration::from_secs(30);

/// The scheduler waits that callers do not choose themselves. The defaults are the
/// production ones; tests shorten them ([`OcrControl::set_waits`]).
#[derive(Clone, Copy, Debug)]
pub struct Waits {
    /// [`OcrControl::ask`]'s deadline.
    pub ask: Duration,
    /// How long a processor's socket waits for the scheduler before it opens.
    pub socket_precheck: Duration,
    /// How long after the start what a killed server left in `.processing` is removed
    /// (`leftovers.rs`). Set before [`OcrControl::start`].
    pub leftovers: Duration,
    /// How long nothing in it must have changed. Set before [`OcrControl::start`].
    pub leftovers_age: Duration,
}

/// [`Waits::leftovers`]: the worker process of a killed server ends within seconds.
const LEFTOVERS_AFTER: Duration = Duration::from_secs(30);
/// [`Waits::leftovers_age`].
const LEFTOVERS_AGE: Duration = Duration::from_secs(3600);

impl Default for Waits {
    fn default() -> Self {
        Waits {
            ask: ASK_WAIT,
            socket_precheck: api::SOCKET_PRECHECK_WAIT,
            leftovers: LEFTOVERS_AFTER,
            leftovers_age: LEFTOVERS_AGE,
        }
    }
}

struct Inner {
    core: Core,
    db: Option<Arc<Database>>,
    tx: std::sync::mpsc::Sender<Msg>,
    pending: Mutex<Option<(Scheduler, std::sync::mpsc::Receiver<Msg>)>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    local: Option<Arc<dyn LocalProcessorFactory>>,
    /// The running local processor's end ([`LocalChannels::finished`]).
    local_finished: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Which start of the local processor is current: a stopped one's late "it ended"
    /// must not drop its successor.
    local_gen: std::sync::atomic::AtomicU64,
    /// One (re)start or stop of the local processor at a time. The server's stop takes
    /// it too: a wind-down under way (OCR on this machine just turned off) ends first.
    local_restart: tokio::sync::Mutex<()>,
    /// The start of the local processor under way, to call it off: turning OCR on this
    /// machine off, restarting it and the server's stop cancel it before they wait for
    /// `local_restart` (which the start holds), so none of them waits a slow start out.
    local_start_cancel: Mutex<Option<CancellationToken>>,
    /// Failed starts in a row (reset by a start that works and by turning it on).
    local_failures: Mutex<u32>,
    /// The retry waiting after a failed start; a newer one (or the server's stop)
    /// cancels it, so one retry at most is ever pending.
    local_retry: Mutex<Option<CancellationToken>>,
    /// [`LOCAL_RETRY_STEPS`] (tests shorten them).
    local_retry_steps: Mutex<Vec<Duration>>,
    /// [`Waits::default`] (tests shorten them).
    waits: Mutex<Waits>,
    /// Tests only: awaited by a start just before it takes its cancel token.
    local_start_gate: Mutex<Option<LocalStartGate>>,
    /// The server is stopping: no local processor starts any more.
    stopped: std::sync::atomic::AtomicBool,
    /// The runtime `start` ran in (restarts from synchronous code use it).
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    upgrade: Arc<upgrade::Upgrade>,
    /// What the scheduler thread last published of its running jobs.
    running_jobs: actor::RunningJobs,
    /// What the scheduler thread last published of its failing volumes.
    failing: actor::FailingVolumes,
    /// What the scheduler thread last published of the rows each volume is owed.
    owed: actor::OwedVolumes,
    /// Archives that arrived after the published owed board was built.
    fresh: actor::FreshArrivals,
    queue_file: queue_file::QueueFile,
    series_queue: series_queue::SeriesQueueHttp,
    status: queue_api::StatusCache,
    storage: PathBuf,
}

/// The public handle of the OCR orchestrator (cheap to clone).
#[derive(Clone)]
pub struct OcrControl(Arc<Inner>);

/// What [`OcrControl::ask_within`] got back.
#[derive(Debug, PartialEq, Eq)]
pub enum Asked<T> {
    Answer(T),
    /// The scheduler is running but did not answer in time (busy, or starting).
    TimedOut,
    /// The scheduler is not running.
    Gone,
}

/// `generator`: `mokuro-bunko <version>`.
pub fn generator() -> String {
    format!("mokuro-bunko {}", bunko_core::VERSION)
}

/// The live settings out of the config.
pub fn settings_from_config(config: &Config, local_available: bool) -> Settings {
    Settings {
        rows: config.ocr.generations.clone(),
        poll_interval: f64::from(config.ocr.poll_interval.max(1)),
        local_processing: config.processes_locally(local_available),
        concurrency: config.ocr.concurrency.max(1),
        autobench: config.ocr.autobench,
        upgrade: config.ocr.upgrade.clone(),
        by_volume: config.queue_order() == bunko_core::config::QueueOrder::Volume,
        preset: config.ocr.preset.clone(),
    }
}

/// `urllib.parse.quote(value, safe="!*'()")` (UTF-8).
pub fn quote_component(value: &str) -> String {
    let mut out = String::new();
    for b in value.as_bytes() {
        let c = *b as char;
        if b.is_ascii_alphanumeric() || "_.-~!*'()".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `/catalog/api/manifest?series=<s>&volume=<v>`.
pub fn manifest_url(series: &str, volume: &str) -> String {
    format!(
        "/catalog/api/manifest?series={}&volume={}",
        quote_component(series),
        quote_component(volume)
    )
}

/// `/mokuro-reader/<series>/<file>`.
pub fn reader_file_url(series: &str, file: &str) -> String {
    format!(
        "/mokuro-reader/{}/{}",
        quote_component(series),
        quote_component(file)
    )
}

impl OcrControl {
    pub fn new(deps: OcrDeps) -> OcrControl {
        let (tx, rx) = actor::channel();
        let config = deps.core.config.read().clone();
        let settings = settings_from_config(&config, deps.local.is_some());
        let clock: Arc<dyn Clock> = deps
            .clock
            .clone()
            .unwrap_or_else(|| Arc::new(SystemClock::default()));
        let layout = deps.core.layout.clone();
        let up = Arc::new(upgrade::Upgrade::new(
            layout.library(),
            deps.db.clone(),
            deps.facts.clone(),
            deps.locks.clone(),
            generator(),
        ));
        up.configure(&settings.upgrade, &settings.rows);
        let sched = Scheduler::new(
            SchedDeps {
                layout: layout.clone(),
                db: deps.db.clone(),
                facts: deps.facts.clone(),
                locks: deps.locks.clone(),
                clock,
                exec: Exec::Threads(tx.clone()),
                upgrade: Some(up.clone()),
                generator: generator(),
                version: bunko_core::VERSION.to_string(),
            },
            settings,
        );
        OcrControl(Arc::new(Inner {
            core: deps.core,
            db: deps.db,
            tx,
            pending: Mutex::new(Some((sched, rx))),
            thread: Mutex::new(None),
            local: deps.local,
            local_finished: Mutex::new(None),
            local_gen: std::sync::atomic::AtomicU64::new(0),
            local_restart: tokio::sync::Mutex::new(()),
            local_start_cancel: Mutex::new(None),
            local_failures: Mutex::new(0),
            local_retry: Mutex::new(None),
            local_retry_steps: Mutex::new(LOCAL_RETRY_STEPS.to_vec()),
            waits: Mutex::new(Waits::default()),
            local_start_gate: Mutex::new(None),
            stopped: std::sync::atomic::AtomicBool::new(false),
            runtime: Mutex::new(None),
            upgrade: up,
            running_jobs: actor::RunningJobs::default(),
            failing: actor::FailingVolumes::default(),
            owed: actor::OwedVolumes::default(),
            fresh: actor::FreshArrivals::default(),
            queue_file: queue_file::QueueFile::default(),
            series_queue: series_queue::SeriesQueueHttp::new(),
            status: queue_api::StatusCache::default(),
            storage: layout.base.clone(),
        }))
    }

    pub fn core(&self) -> &Core {
        &self.0.core
    }

    pub fn db(&self) -> Option<&Arc<Database>> {
        self.0.db.as_ref()
    }

    pub fn storage(&self) -> &Path {
        &self.0.storage
    }

    /// The full build: this process may run OCR itself.
    pub fn has_local(&self) -> bool {
        self.0.local.is_some()
    }

    pub(crate) fn queue_file_state(&self) -> &queue_file::QueueFile {
        &self.0.queue_file
    }

    /// The HTTP sink of the queue file v2 (one file per series).
    pub fn series_queue_state(&self) -> &series_queue::SeriesQueueHttp {
        &self.0.series_queue
    }

    pub(crate) fn status_cache(&self) -> &queue_api::StatusCache {
        &self.0.status
    }

    pub fn upgrade(&self) -> &Arc<upgrade::Upgrade> {
        &self.0.upgrade
    }

    /// The running jobs as the scheduler last published them (within about a second);
    /// never waits on the scheduler.
    pub fn running_jobs(&self) -> Arc<Vec<serde_json::Map<String, serde_json::Value>>> {
        self.0.running_jobs.read().clone()
    }

    /// The public text of `rel`'s OCR failure (library-relative archive path, any case),
    /// as the scheduler last published it; None when it is not failing.
    pub fn failing_volume(&self, rel: &str) -> Option<String> {
        self.0
            .failing
            .read()
            .get(&bunko_library::pyunicode::casefold(rel))
            .cloned()
    }

    /// The manifest's `pending` for `rel` (library-relative archive path) as the
    /// scheduler last published it (within seconds), without finishing times; None
    /// before it first published. Never waits on the scheduler.
    pub fn owed_pending(&self, rel: &str) -> Option<Vec<serde_json::Value>> {
        let board = self.0.owed.read().clone()?;
        Some(board.pending(rel))
    }

    /// `rel` (library-relative archive path) arrived after the published owed board
    /// was built: the board's `[]` for it says nothing. Read it before
    /// [`Self::owed_pending`] (an arrival is settled after the board that knows it is
    /// published). Never waits on the scheduler.
    pub fn arrival_unsettled(&self, rel: &str) -> bool {
        actor::arrival_unsettled(&self.0.fresh, rel)
    }

    /// Answer queue and settings requests during a cloud listing. The
    /// scheduler gets LibraryReady once the feed has a complete index.
    pub(crate) fn start_waiting_for_library(&self, stop: CancellationToken) {
        if let Some((sched, _)) = self.0.pending.lock().as_mut() {
            sched.waiting_for_library = true;
        }
        self.start(stop);
    }

    /// Start the scheduler thread, the in-process processor (full build, local
    /// processing on) and the stop watcher. Must be called inside a tokio runtime.
    pub fn start(&self, stop: CancellationToken) {
        let Some((sched, rx)) = self.0.pending.lock().take() else {
            return;
        };
        let local_processing = sched.settings().local_processing;
        // Before this scheduler can open a session.
        let leftovers = super::leftovers::find(&self.0.storage.join(".processing"));
        match actor::spawn(
            sched,
            rx,
            self.0.running_jobs.clone(),
            self.0.failing.clone(),
            self.0.owed.clone(),
            self.0.fresh.clone(),
        ) {
            Ok(handle) => *self.0.thread.lock() = Some(handle),
            Err(e) => {
                tracing::error!("could not start the OCR scheduler: {e}");
                return;
            }
        }
        *self.0.runtime.lock() = tokio::runtime::Handle::try_current().ok();
        // Layers an earlier 0.7 beta's upgrade kept of the replaced file: gone.
        let up = self.0.upgrade.clone();
        bunko_core::mem::spawn_blocking(move || up.sweep_kept_from_audit());
        if !leftovers.is_empty() {
            let me = self.clone();
            let stop = stop.clone();
            tokio::spawn(async move { me.sweep_leftovers(leftovers, stop).await });
        }
        let installer = self.installer();
        if local_processing && let Some(factory) = self.0.local.clone() {
            if installer.as_ref().is_some_and(|i| i.running()) {
                tracing::info!(
                    "This server's OCR starts once its OCR backend is installed (installing in the background)"
                );
            } else {
                let me = self.clone();
                tokio::spawn(async move {
                    let _one = me.0.local_restart.lock().await;
                    me.start_local(factory).await;
                });
            }
        }
        // Each finished install (re)starts this server's OCR with the new backend.
        if let Some(installer) = installer {
            let mut done = installer.finished();
            done.borrow_and_update();
            let me = self.clone();
            let stop2 = stop.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop2.cancelled() => return,
                        changed = done.changed() => if changed.is_err() { return },
                    }
                    done.borrow_and_update();
                    me.after_install(installer.as_ref()).await;
                }
            });
        }
        let me = self.clone();
        tokio::spawn(async move {
            stop.cancelled().await;
            me.send(Msg::Stop);
        });
    }

    /// Remove what a killed server left in `.processing` (`leftovers.rs` says what may go
    /// and when).
    async fn sweep_leftovers(
        &self,
        mut found: Vec<super::leftovers::Leftover>,
        stop: CancellationToken,
    ) {
        let (mut wait, age) = {
            let w = self.0.waits.lock();
            (w.leftovers, w.leftovers_age)
        };
        while !found.is_empty() {
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            // Those that were too young are looked at once more, when they are old enough.
            wait = age;
            let ours = self
                .ask(|s| {
                    let mut ours: HashSet<String> = s.sessions.keys().cloned().collect();
                    ours.extend(s.claims.values().filter_map(|c| c.sid.clone()));
                    ours
                })
                .await;
            let Some(ours) = ours else {
                return; // Stopped, or too busy to say: the next start looks again.
            };
            found.retain(|l| !l.sid.as_ref().is_some_and(|sid| ours.contains(sid)));
            let storage = self.0.storage.clone();
            let list = std::mem::take(&mut found);
            let (gone, young) = bunko_core::mem::spawn_blocking(move || {
                // The setup app runs no OCR.
                let other = bunko_control::file::live_instance(&storage)
                    .is_some_and(|f| f.role != bunko_control::types::Role::Gui);
                if other {
                    (0, Vec::new())
                } else {
                    super::leftovers::remove(list, age)
                }
            })
            .await
            .unwrap_or_default();
            if gone > 0 {
                tracing::info!("Removed {gone} unfinished result folder(s) of an earlier run");
            }
            found = young;
        }
    }

    /// The licence classes this server's own OCR runs (none without local OCR).
    pub fn local_license_classes(&self) -> Vec<bunko_core::engines::LicenseClass> {
        self.0
            .local
            .as_ref()
            .map(|f| f.license_classes())
            .unwrap_or_default()
    }

    /// The background OCR backend install, when this build runs one.
    pub fn installer(&self) -> Option<Arc<dyn BackgroundInstall>> {
        self.0.local.as_ref().and_then(|f| f.installer())
    }

    /// The background install's state for the admin panel (null: none ran).
    pub fn install_view(&self) -> Option<bunko_proto::OcrInstall> {
        self.installer().and_then(|i| i.view())
    }

    /// Start (or retry) the background OCR backend install.
    pub fn start_install(&self) -> Result<bool, String> {
        match self.installer() {
            Some(i) => i.start(),
            None => Err("this build installs no OCR backend (lite build)".into()),
        }
    }

    /// Stop this server's local processor (if it runs) and start it again when local
    /// processing is on: after an OCR backend install, or local processing turned on.
    /// What it was running goes back to the queue unrecorded. A processor let go
    /// earlier (local processing turned off) has wound down before a new one starts.
    pub async fn restart_local(&self, why: &str) {
        let Some(factory) = self.0.local.clone() else {
            return;
        };
        // A start under way is the old one: called off, not waited out.
        self.cancel_local_start();
        let _one = self.0.local_restart.lock().await;
        let state = self
            .ask(|s| {
                (
                    s.settings().local_processing,
                    s.machines.contains_key(types::LOCAL),
                )
            })
            .await;
        let Some((wanted, running)) = state else {
            return; // stopped
        };
        if running {
            tracing::info!("Restarting this server's OCR: {why}");
            self.retire_local(&format!("restarting: {why}"), "starting the new one anyway")
                .await;
        } else {
            self.wind_down_local("starting the new one anyway").await;
        }
        if wanted {
            if !running {
                tracing::info!("Starting this server's OCR: {why}");
            }
            self.start_local(factory).await;
        }
    }

    /// Local processing was turned off: the scheduler dropped this server's OCR in the
    /// same step (what it ran is back in the queue). Wait for its processor to wind
    /// down (its sessions end, their models freed) and sweep what they left in
    /// `.processing`. Turned on again meanwhile, nothing is stopped: the start that
    /// turned it on waited for the old processor itself.
    pub async fn stop_local(&self, why: &str) {
        if self.0.local.is_none() {
            return;
        }
        // A start under way is called off, not waited out (it holds `local_restart`).
        // Taken before the question: a start that turning it on again begins after the
        // answer is not this one.
        let starting = self.0.local_start_cancel.lock().clone();
        if let Some(start) = starting
            && self.ask(|s| s.settings().local_processing).await == Some(false)
        {
            start.cancel();
        }
        let _one = self.0.local_restart.lock().await;
        let wanted = self.ask(|s| s.settings().local_processing).await;
        if wanted == Some(false) {
            self.retire_local(why, "going on without it").await;
        }
    }

    /// Let this server's running processor go: a new generation first (its late events
    /// and its "it ended" are no successor's), dropped from the scheduler (what it runs
    /// goes back to the queue unrecorded; nothing when it is gone already), then
    /// [`Self::wind_down_local`].
    async fn retire_local(&self, reason: &str, if_slow: &str) {
        self.0
            .local_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.send(Msg::Drop {
            pid: types::LOCAL.into(),
            reason: reason.to_string(),
        });
        self.wind_down_local(if_slow).await;
    }

    /// Wait (bounded) for the processor the scheduler let go to wind down, its sessions
    /// ended and their models freed, then remove what they left in `.processing`.
    async fn wind_down_local(&self, if_slow: &str) {
        // It is no longer the current one: its late events and its end are nobody's.
        self.0
            .local_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let old = self.0.local_finished.lock().take();
        if let Some(f) = old
            && tokio::time::timeout(LOCAL_STOP_WAIT, f).await.is_err()
        {
            tracing::warn!(
                "this server's OCR was still stopping after {}s; {if_slow}",
                LOCAL_STOP_WAIT.as_secs()
            );
        }
        // Its runners have stopped writing: their scratch goes.
        let _ = self.ask(|s| s.sweep_local_scratch()).await;
    }

    /// An install ended. Done: this server's OCR (re)starts with the new backend. Failed:
    /// nothing changed, so OCR that runs keeps running; OCR that waited for the backend
    /// starts only if a backend is in place after all, else it keeps waiting (the
    /// failure shows with a retry in the dashboard and the admin panel, and a retry that
    /// succeeds ends up here as done).
    pub(crate) async fn after_install(&self, installer: &dyn BackgroundInstall) {
        let failed = installer.view().is_some_and(|v| v.failed());
        if !failed {
            self.restart_local("its OCR backend is installed").await;
            return;
        }
        if !installer.backend_ready() {
            let running = self
                .ask(|s| s.machines.contains_key(types::LOCAL))
                .await
                .unwrap_or(false);
            if !running && self.0.local.is_some() {
                tracing::info!(
                    "This server's OCR waits for its OCR backend: the install failed (it is retried, or retry it from the dashboard or the admin panel)"
                );
            }
            return;
        }
        self.start_local_if_stopped("an OCR backend is installed (the new install failed)")
            .await;
    }

    /// Start this server's OCR unless it runs (local processing on).
    async fn start_local_if_stopped(&self, why: &str) {
        let Some(factory) = self.0.local.clone() else {
            return;
        };
        let _one = self.0.local_restart.lock().await;
        let state = self
            .ask(|s| {
                (
                    s.settings().local_processing,
                    s.machines.contains_key(types::LOCAL),
                )
            })
            .await;
        if let Some((true, false)) = state {
            self.wind_down_local("starting the new one anyway").await;
            tracing::info!("Starting this server's OCR: {why}");
            self.start_local(factory).await;
        }
    }

    /// [`Self::restart_local`] from synchronous code (the settings apply path).
    fn restart_local_soon(&self, why: &str) {
        let handle = self.0.runtime.lock().clone();
        let Some(handle) = handle else {
            return;
        };
        let me = self.clone();
        let why = why.to_string();
        handle.spawn(async move { me.restart_local(&why).await });
    }

    /// [`Self::stop_local`] from synchronous code (the settings apply path).
    fn stop_local_soon(&self, why: &str) {
        let handle = self.0.runtime.lock().clone();
        let Some(handle) = handle else {
            return;
        };
        let me = self.clone();
        let why = why.to_string();
        handle.spawn(async move { me.stop_local(&why).await });
    }

    /// Tests only: shorter waits than [`LOCAL_RETRY_STEPS`] (at least one).
    #[doc(hidden)]
    pub fn set_local_retry_steps(&self, steps: &[Duration]) {
        if !steps.is_empty() {
            *self.0.local_retry_steps.lock() = steps.to_vec();
        }
    }

    /// Tests only: every later start of this server's OCR awaits `gate` just before it
    /// takes its cancel token (a test puts something in that moment).
    #[doc(hidden)]
    pub fn set_local_start_gate(&self, gate: Option<LocalStartGate>) {
        *self.0.local_start_gate.lock() = gate;
    }

    /// Call off the start of this server's OCR under way, if one is.
    fn cancel_local_start(&self) {
        if let Some(start) = self.0.local_start_cancel.lock().take() {
            start.cancel();
        }
    }

    /// A start failed while it was wanted: try again after the next wait in
    /// [`LOCAL_RETRY_STEPS`], if local processing is still on and nothing started it
    /// meanwhile. A retry already waiting is replaced.
    fn retry_local_later(&self, error: &str) {
        let failures = {
            let mut n = self.0.local_failures.lock();
            *n = n.saturating_add(1);
            *n
        };
        let delay = local_retry_delay(&self.0.local_retry_steps.lock(), failures);
        let token = CancellationToken::new();
        if let Some(old) = self.0.local_retry.lock().replace(token.clone()) {
            old.cancel();
        }
        tracing::error!(
            "could not start this server's OCR: {error}; trying again in {} while OCR on this machine is on",
            wait_text(delay)
        );
        let me = self.clone();
        let why = format!("retrying after a failed start ({error})");
        tokio::spawn(async move {
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(delay) => {}
            }
            me.start_local_if_stopped(&why).await;
        });
    }

    /// Start this server's OCR. The caller holds `local_restart`. A start called off
    /// meanwhile ([`Self::cancel_local_start`]), or one whose generation moved or the
    /// server stopping, brings nothing up: what it opened is let go at once.
    async fn start_local(&self, factory: Arc<dyn LocalProcessorFactory>) {
        if self.0.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return; // The server is stopping.
        }
        // Each start is a generation of its own, taken before its `LocalUp`: a processor
        // let go before it (turned off, restarted, or one that stopped by itself) never
        // speaks for it or drops it.
        let generation = self
            .0
            .local_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let results = self.0.storage.join(".processing");
        // unmounted: the `.processing` spool, beside the library.
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::create_dir_all(&results);
        let gate = self.0.local_start_gate.lock().clone();
        if let Some(gate) = gate {
            gate().await;
        }
        let cancel = CancellationToken::new();
        *self.0.local_start_cancel.lock() = Some(cancel.clone());
        // Turned off between the caller's look at the settings and the token above: that
        // off found no start to call off, so this start sees it itself (the settings are
        // applied before the token is looked for, the token is in place before this).
        if self.ask(|s| s.settings().local_processing).await != Some(true) {
            self.0.local_start_cancel.lock().take();
            tracing::info!("This server's OCR was turned off as its start began: not started");
            return;
        }
        // What the server runs with now (a backend chosen in This server is saved there
        // without a settings apply), with the scheduler's own lanes as the jobs.
        let mut config = self.0.core.config.read().clone();
        if let Some(lanes) = self.ask(|s| s.settings().concurrency).await {
            config.ocr.concurrency = lanes;
        }
        factory.configure(&config);
        let start = factory.start(&results, cancel.clone());
        tokio::pin!(start);
        let started = tokio::select! {
            started = &mut start => Some(started),
            _ = cancel.cancelled() => {
                // Called off. The start ends on its token (a worker still starting is
                // killed); one whose worker came up all the same (its hello won the race)
                // is let go below, its end kept for whoever stops or starts this server's
                // OCR next, so none starts beside it. A start that does not end in time
                // is the factory's to undo.
                tokio::time::timeout(LOCAL_STOP_WAIT, &mut start).await.ok()
            }
        };
        // Starts take `local_restart`, so the slot holds this one's token (or nothing,
        // when it was called off).
        self.0.local_start_cancel.lock().take();
        let stopping = || self.0.stopped.load(std::sync::atomic::Ordering::SeqCst);
        let channels = match started {
            None => {
                tracing::warn!(
                    "This server's OCR was still starting {} s after it was called off; going on without it",
                    LOCAL_STOP_WAIT.as_secs()
                );
                return;
            }
            Some(Err(e)) if cancel.is_cancelled() || stopping() => {
                tracing::info!("This server's OCR was still starting: called off ({e})");
                return;
            }
            Some(Err(e)) => {
                self.retry_local_later(&e);
                return;
            }
            Some(Ok(c)) => c,
        };
        if let Some(f) = channels.finished {
            // Whoever stops or restarts it next waits for this end.
            self.keep_local_finished(f);
        }
        let moved = self.0.local_gen.load(std::sync::atomic::Ordering::SeqCst) != generation;
        if cancel.is_cancelled() || moved || stopping() {
            // Turned off, restarted or the server stopping while it started: no `LocalUp`;
            // its op sender dropped here is the processor leaving.
            tracing::info!("This server's OCR came up after it was called off: stopped again");
            return;
        }
        *self.0.local_failures.lock() = 0;
        if let Some(retry) = self.0.local_retry.lock().take() {
            retry.cancel();
        }
        let (ops_tx, mut ops_rx) = mpsc::unbounded_channel::<Op>();
        let bounded = channels.ops;
        tokio::spawn(async move {
            while let Some(op) = ops_rx.recv().await {
                if bounded.send(op).await.is_err() {
                    break;
                }
            }
        });
        // `LocalUp` goes first: the processor's first events (a pause in force says
        // `availability` at once) must find the `local` machine registered.
        self.send(Msg::LocalUp {
            ops: ops_tx,
            catalog: channels.catalog,
            host: channels.host,
        });
        if let Some(changed) = channels.changed {
            self.watch_local_catalog(generation, changed);
        }
        let tx = self.0.tx.clone();
        let mut events = channels.events;
        let me = self.clone();
        let pace = self.clone();
        let current =
            move || me.0.local_gen.load(std::sync::atomic::Ordering::SeqCst) == generation;
        tokio::spawn(async move {
            let mut queued: u32 = 0;
            while let Some(event) = events.recv().await {
                // A restarted processor's last events are not its successor's.
                if !current() {
                    return;
                }
                if tx
                    .send(Msg::Event {
                        pid: types::LOCAL.into(),
                        event,
                    })
                    .is_err()
                {
                    return;
                }
                queued += 1;
                if queued >= api::MAILBOX_WINDOW {
                    // The mailbox is unbounded: once this no-op is answered, everything
                    // sent before it has been handled, so the bounded event channel (and
                    // the processor behind it) waits instead of the server's memory.
                    queued = 0;
                    let _ = pace.ask(|_| ()).await;
                }
            }
            // Judged when the scheduler takes it: a successor whose `LocalUp` came first
            // is the current one by then, and stays.
            let _ = tx.send(Msg::Query(Box::new(move |s: &mut Scheduler| {
                if current() {
                    s.drop_processor(types::LOCAL, "the local processor stopped");
                }
            })));
        });
    }

    /// Keep `f` as the end of this server's OCR to wait for. One still kept (it cannot be,
    /// starts and stops take turns; kept anyway) is waited for as well.
    fn keep_local_finished(&self, f: tokio::task::JoinHandle<()>) {
        let mut slot = self.0.local_finished.lock();
        *slot = Some(match slot.take() {
            Some(old) => tokio::spawn(async move {
                let _ = old.await;
                let _ = f.await;
            }),
            None => f,
        });
    }

    /// Whether `generation` is the current start of this server's OCR.
    fn local_current(&self, generation: u64) -> bool {
        self.0.local_gen.load(std::sync::atomic::Ordering::SeqCst) == generation
    }

    /// A later worker of start `generation` says it runs other engines, devices or host
    /// than this machine registered with (`LocalChannels::changed`): register again.
    fn watch_local_catalog(&self, generation: u64, mut changed: tokio::sync::watch::Receiver<u64>) {
        let me = self.clone();
        tokio::spawn(async move {
            changed.borrow_and_update();
            // Err: the host is gone (this start was let go), nothing to register.
            if changed.changed().await.is_ok() && me.local_current(generation) {
                me.register_local_again(generation).await;
            }
        });
    }

    /// Register this server's OCR again ([`Self::restart_local`]: its new first worker
    /// says what it runs now) once the scheduler holds no claim of it and no benchmark
    /// of it is sent or being built (the restart lets go of the machine, which would
    /// fail them). New local claims are held meanwhile, so no session opens against
    /// engines or devices the worker no longer has; the sessions and the benchmark
    /// running finish first. Turned off or restarted meanwhile, nothing more is done.
    async fn register_local_again(&self, generation: u64) {
        tracing::info!(
            "This server's OCR worker says it runs other engines or devices than this machine registered with: registering it again once its volumes in flight are done"
        );
        self.hold(types::LOCAL).await;
        loop {
            if !self.local_current(generation) {
                break;
            }
            let busy = self
                .ask(|s| {
                    s.claims.values().any(|c| c.pid == types::LOCAL)
                        || s.bench
                            .lines
                            .get(types::LOCAL)
                            .is_some_and(|l| l.iter().any(|r| r.sent || r.building))
                })
                .await;
            match busy {
                Some(true) => tokio::time::sleep(LOCAL_CLAIMS_POLL).await,
                Some(false) => {
                    self.restart_local("its OCR worker runs other engines or devices now")
                        .await;
                    break;
                }
                None => break, // the scheduler stopped
            }
        }
        self.release(types::LOCAL).await;
    }

    /// Stop the scheduler (in-flight volumes go back unrecorded) and wait for it, then
    /// for the local processor it let go of: its sessions wind down and free their
    /// models before this returns (bounded), not under the process exit. A stop, restart
    /// or start of the local processor under way (OCR on this machine turned off just
    /// before) ends first: it may hold the processor's end and be waiting for it.
    pub async fn stop(&self) {
        self.0
            .stopped
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // A start under way is called off, a retry waiting dropped: neither is waited out.
        self.cancel_local_start();
        if let Some(retry) = self.0.local_retry.lock().take() {
            retry.cancel();
        }
        // A paced direct-upgrade job ends after its current volume.
        self.0.upgrade.halt();
        self.send(Msg::Stop);
        let handle = self.0.thread.lock().take();
        if let Some(h) = handle {
            let _ = bunko_core::mem::spawn_blocking(move || h.join()).await;
        }
        // Bounded: that wind-down waits for the processor at most LOCAL_STOP_WAIT itself,
        // and with the scheduler gone it gets no answer to wait for.
        let waited = tokio::time::timeout(
            LOCAL_STOP_WAIT + Duration::from_secs(5),
            self.0.local_restart.lock(),
        )
        .await;
        if waited.is_err() {
            tracing::warn!(
                "this server's OCR was still being stopped or restarted; exiting anyway"
            );
        }
        let local = self.0.local_finished.lock().take();
        if let Some(f) = local
            && tokio::time::timeout(LOCAL_STOP_WAIT, f).await.is_err()
        {
            tracing::warn!(
                "this server's OCR was still stopping after {}s; exiting anyway",
                LOCAL_STOP_WAIT.as_secs()
            );
        }
    }

    pub fn send(&self, msg: Msg) -> bool {
        self.0.tx.send(msg).is_ok()
    }

    /// The scheduler waits in use ([`Waits::default`] unless a test set them).
    pub fn waits(&self) -> Waits {
        *self.0.waits.lock()
    }

    /// Tests only: shorter scheduler waits than [`Waits::default`].
    #[doc(hidden)]
    pub fn set_waits(&self, w: Waits) {
        *self.0.waits.lock() = w;
    }

    /// Run `f` on the scheduler and await its answer (None: stopped or busy longer
    /// than [`Waits::ask`], 30 s).
    pub async fn ask<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Scheduler) -> T + Send + 'static,
    ) -> Option<T> {
        self.ask_with_deadline(self.waits().ask, f).await.ok()
    }

    /// [`Self::ask`] with its own deadline, saying why no answer came.
    pub async fn ask_with_deadline<T: Send + 'static>(
        &self,
        wait: Duration,
        f: impl FnOnce(&mut Scheduler) -> T + Send + 'static,
    ) -> Result<T, Unanswered> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let q: sched::Query = Box::new(move |s: &mut Scheduler| {
            let _ = reply.send(f(s));
        });
        if !self.send(Msg::Query(q)) {
            return Err(Unanswered::Stopped);
        }
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(v)) => Ok(v),
            // The scheduler dropped the question: it stopped.
            Ok(Err(_)) => Err(Unanswered::Stopped),
            Err(_) => Err(Unanswered::Busy),
        }
    }

    /// [`Self::ask`] from synchronous code (a blocking thread), with a deadline.
    pub fn ask_blocking<T: Send + 'static>(
        &self,
        wait: Duration,
        f: impl FnOnce(&mut Scheduler) -> T + Send + 'static,
    ) -> Option<T> {
        match self.ask_within(wait, f) {
            Asked::Answer(t) => Some(t),
            Asked::TimedOut | Asked::Gone => None,
        }
    }

    /// [`Self::ask_blocking`] that tells a scheduler too busy to answer within `wait`
    /// from one that is not running.
    pub fn ask_within<T: Send + 'static>(
        &self,
        wait: Duration,
        f: impl FnOnce(&mut Scheduler) -> T + Send + 'static,
    ) -> Asked<T> {
        let (reply, rx) = std::sync::mpsc::channel();
        let q: sched::Query = Box::new(move |s: &mut Scheduler| {
            let _ = reply.send(f(s));
        });
        if !self.send(Msg::Query(q)) {
            return Asked::Gone;
        }
        match rx.recv_timeout(wait) {
            Ok(t) => Asked::Answer(t),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Asked::TimedOut,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Asked::Gone,
        }
    }

    // --- hooks the DAV layer calls (from blocking threads) ------------------------------------

    /// A library `.cbz` is in place (PUT, MOVE/COPY into place): queue its OCR now.
    pub fn archive_arrived(&self, cbz: &Path) {
        // Noted before the scheduler hears of it: a manifest asked meanwhile must not
        // read the published board's `[]` as "nothing owed".
        if let Some(rel) = types::arrival_rel(&self.0.core.layout.library(), cbz) {
            actor::note_arrival(&self.0.fresh, rel);
        }
        self.send(Msg::ArchiveArrived(cbz.to_path_buf()));
    }

    /// Archives or folders a DELETE / MOVE took away: cancel their OCR.
    pub fn archives_removed(&self, paths: &[PathBuf]) {
        for p in paths {
            self.send(Msg::ArchiveRemoved(p.clone()));
        }
    }

    /// A result this server installed in a cloud library never landed there
    /// ([`sched::Scheduler::result_refused`]).
    pub fn result_refused(&self, sidecar: &Path, reason: &str) {
        self.send(Msg::ResultRefused {
            sidecar: sidecar.to_path_buf(),
            reason: reason.to_string(),
        });
    }

    /// The PUT follow-up headers: `(X-Mokuro-Manifest, X-Mokuro-Recheck-After)` when
    /// OCR is owed. Call after `archive_arrived` (the scheduler handles messages in
    /// order, so it has seen the arrival).
    pub fn put_follow_up(&self, cbz: &Path, series: &str, volume: &str) -> Option<(String, i64)> {
        let library = self.0.core.layout.library();
        let rel = types::rel_of(&library, cbz)?;
        let (pending, now) = self.ask_blocking(Duration::from_secs(1), move |s| {
            (s.volume_pending(&rel, Some(300)), s.now())
        })?;
        if pending.is_empty() {
            return None;
        }
        let recheck = bunko_sched::outlook::recheck_after(&pending, now)?;
        Some((manifest_url(series, volume), recheck))
    }

    /// A catalog manifest's `pending` and `recheck_after` for one volume (None: the
    /// scheduler is not running; `([], None)` when nothing is owed).
    pub async fn volume_outlook(&self, cbz: &Path) -> Option<(Vec<Value>, Option<i64>)> {
        let library = self.0.core.layout.library();
        let rel = types::rel_of(&library, cbz)?;
        let (pending, now) = self
            .ask(move |s| (s.volume_pending(&rel, None), s.now()))
            .await?;
        let recheck = bunko_sched::outlook::recheck_after(&pending, now);
        Some((pending, recheck))
    }

    // --- settings and accounts -------------------------------------------------------------

    /// A saved `ocr.preset` whose rows did not change: the scheduler only decides its
    /// run order again ([`Scheduler::set_preset`]).
    pub fn set_preset(&self, preset: &str) {
        let p = preset.to_string();
        if let Some((s, _)) = self.0.pending.lock().as_mut() {
            s.set_preset(p);
            return;
        }
        let q: sched::Query = Box::new(move |s: &mut Scheduler| s.set_preset(p));
        let _ = self.send(Msg::Query(q));
    }

    /// `OcrControl.apply`: push saved OCR settings into the running scheduler.
    /// `{applied, installing, restart_required, reason}`.
    pub fn apply_config(&self, config: &Config) -> Value {
        let settings = settings_from_config(config, self.has_local());
        self.0.upgrade.configure(&settings.upgrade, &settings.rows);
        // This server's OCR runs with what the scheduler runs with: a worker its host
        // starts from now on gets these settings.
        if let Some(factory) = &self.0.local {
            factory.configure(config);
        }
        let wanted_local = settings.local_processing;
        let (local_was_on, local_was_running, local_running, returned) =
            if self.0.pending.lock().is_some() {
                // Not started yet: the new settings simply become the starting ones.
                if let Some((s, _)) = self.0.pending.lock().as_mut() {
                    s.apply_settings(settings);
                }
                (false, false, wanted_local, 0)
            } else {
                // Turned off, the scheduler drops this server's OCR in this same step: what
                // it held (not being installed) goes back to the queue.
                self.ask_blocking(Duration::from_secs(10), move |s| {
                    let was_on = s.settings().local_processing;
                    let was = s.machines.contains_key(types::LOCAL);
                    let held = |s: &Scheduler| {
                        s.claims
                            .values()
                            .filter(|c| c.pid == types::LOCAL && !c.settling)
                            .count()
                    };
                    let before = held(s);
                    s.apply_settings(settings);
                    let returned = before.saturating_sub(held(s));
                    (was_on, was, s.machines.contains_key(types::LOCAL), returned)
                })
                .unwrap_or((false, false, false, 0))
            };
        // Turned on just now: its start is a new one, the first failure waits the first
        // step again. Still on, nothing about its start changes: a slow start goes on and
        // a retry keeps its backoff.
        let turned_on = wanted_local && !local_was_on;
        if turned_on {
            *self.0.local_failures.lock() = 0;
        }
        if !wanted_local
            && self.has_local()
            && self.0.pending.lock().is_none()
            && (local_was_running
                || self.0.local_finished.lock().is_some()
                || self.0.local_start_cancel.lock().is_some())
        {
            // Its processor winds down (its models freed) and its scratch goes.
            self.stop_local_soon("local processing was turned off");
        }
        let restart_required = false;
        let mut installing = false;
        let mut reason = String::new();
        if config.ocr.local_processing && !self.has_local() && config.ocr.backend != "skip" {
            reason = "this build runs no OCR of its own; only a connected processor reads volumes"
                .into();
        } else if turned_on && !local_running && self.0.pending.lock().is_none() {
            // Turned on: install the OCR backend first if it is missing (in the
            // background; its end starts this server's OCR), else start it now.
            match self.installer().map(|i| i.start_for_settings()) {
                Some(Ok(true)) => {
                    installing = true;
                    reason = "installing the OCR backend in the background; this server's OCR starts when it is done".into();
                }
                Some(Err(e)) => {
                    tracing::warn!("could not start the OCR backend install: {e}");
                    self.restart_local_soon("local processing was turned on");
                    reason = format!(
                        "this server's OCR starts now; the OCR backend install did not start ({e})"
                    );
                }
                Some(Ok(false)) | None => {
                    self.restart_local_soon("local processing was turned on");
                    reason = "this server's OCR starts now".into();
                }
            }
        }
        json!({"applied": true, "installing": installing, "restart_required": restart_required, "reason": reason, "returned": returned})
    }

    /// From a blocking thread: wait (bounded) until this server's OCR, turned off, has
    /// wound down (its sessions ended, its engine freed, its scratch swept). A stop
    /// under way is waited for. Nothing is stopped while local processing is on.
    pub fn wait_local_stopped(&self, why: &str) {
        let handle = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.0.runtime.lock().clone());
        if let Some(h) = handle {
            h.block_on(self.stop_local(why));
        }
    }

    /// Cut off every processor of an account now (disabled, deleted, re-roled).
    pub fn drop_account(&self, username: &str, reason: &str) {
        self.send(Msg::DropAccount {
            username: username.to_string(),
            reason: reason.to_string(),
        });
    }

    /// A login on a processor path was refused (the admin's Processors card lists them).
    pub fn record_failed_login(&self, username: &str, reason: &str) {
        self.send(Msg::FailedLogin {
            username: username.to_string(),
            reason: reason.to_string(),
        });
    }

    // --- holds -------------------------------------------------------------------------------

    /// An automatic update waits: no machine gets new claims (`false`: they do again).
    pub async fn set_update_drain(&self, on: bool) {
        let _ = self.ask(move |s| s.set_update_drain(on)).await;
    }

    /// What OCR has in flight that a restart would break (None: nothing).
    pub async fn in_flight(&self) -> Option<String> {
        self.ask(|s| s.in_flight()).await.flatten()
    }

    pub async fn hold(&self, machine: &str) {
        let m = machine.to_string();
        let _ = self.ask(move |s| s.hold_queue(&m)).await;
    }

    pub async fn release(&self, machine: &str) {
        let m = machine.to_string();
        let _ = self.ask(move |s| s.release_queue(&m)).await;
    }

    /// `processing_hold()`: `{reason: "no-processor", since, last?}` or None.
    pub async fn processing_hold(&self) -> Option<Value> {
        self.ask(|s| s.processing_hold()).await.flatten()
    }

    /// `queue_hold()`: `no-processor` | `benchmarking` | `paused` | None.
    pub async fn queue_hold(&self) -> Option<&'static str> {
        self.ask(|s| s.queue_hold()).await.flatten()
    }

    // --- health ------------------------------------------------------------------------------

    /// The `ocr` block of `/api/health`: `{backend, worker_alive, pending, failed,
    /// queued_jobs}`. `pending` is null here: it is 0.5.3's count of volumes without a
    /// primary sidecar, which the health handler takes from the library index.
    /// `queued_jobs` (new in 0.7) is the scheduler's waiting `(volume, generation)`
    /// jobs, one volume counting once per generation it is owed.
    pub fn health(&self) -> Value {
        let alive = self
            .0
            .thread
            .lock()
            .as_ref()
            .is_some_and(|h| !h.is_finished());
        let counts = self.ask_blocking(Duration::from_secs(2), |s| {
            (s.pending_jobs().len(), s.failures.len())
        });
        let backend = self.0.core.config.read().ocr.backend.clone();
        match counts {
            Some((queued, failed)) => {
                json!({"backend": backend, "worker_alive": alive, "pending": null, "failed": failed, "queued_jobs": queued})
            }
            None => {
                json!({"backend": backend, "worker_alive": false, "pending": null, "failed": 0, "queued_jobs": null})
            }
        }
    }
}

/// The OCR side of the WebDAV hooks: add it with `ServerDavHooks::add_listener`.
impl bunko_dav::DavHooks for OcrControl {
    fn archive_arrived(&self, cbz: &Path) {
        OcrControl::archive_arrived(self, cbz);
    }

    fn archives_removed(&self, paths: &[PathBuf]) {
        OcrControl::archives_removed(self, paths);
    }

    fn ocr_result_refused(&self, sidecar: &Path, reason: &str) {
        OcrControl::result_refused(self, sidecar, reason);
    }

    fn put_follow_up(
        &self,
        cbz: &Path,
        series: &str,
        volume: &str,
    ) -> Option<bunko_dav::PutFollowUp> {
        let (manifest, recheck) = OcrControl::put_follow_up(self, cbz, series, volume)?;
        Some(bunko_dav::PutFollowUp {
            manifest,
            recheck_after: recheck.max(0) as u64,
        })
    }
}

impl crate::accounts::HealthSource for OcrControl {
    fn ocr_health(&self) -> Value {
        self.health()
    }
}

/// `/_processor/*`: registration, the socket, result uploads, bench samples.
pub fn processor_router(ocr: OcrControl) -> axum::Router {
    api::router(ocr)
}

/// `/queue`, `/queue/`, `/queue/api/config`, `/queue/api/status`, `/queue/<file>`.
pub fn queue_router(ocr: OcrControl) -> axum::Router {
    queue_api::router(ocr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bunko_core::config::{LibraryBackend, QueueOrder};

    #[test]
    fn the_socket_precheck_outlasts_an_ask_and_ends_before_a_processor_gives_up() {
        let w = Waits::default();
        assert_eq!(
            (w.ask, w.socket_precheck),
            (Duration::from_secs(30), Duration::from_secs(85))
        );
        // A processor waits 90 s for its socket.
        assert!(w.ask < w.socket_precheck && w.socket_precheck < Duration::from_secs(90));
    }

    /// The live settings take work by volume on a MEGA library (its transfer quota
    /// counts every download) unless `ocr.queue_order` says otherwise.
    #[test]
    fn settings_take_work_by_volume_on_mega_unless_set() {
        let mut config = Config::default();
        assert!(!settings_from_config(&config, true).by_volume);
        config.storage.library.backend = LibraryBackend::Mega;
        assert!(settings_from_config(&config, true).by_volume);
        config.ocr.queue_order = Some(QueueOrder::Generation);
        assert!(!settings_from_config(&config, true).by_volume);
        config.storage.library.backend = LibraryBackend::GDrive;
        config.ocr.queue_order = Some(QueueOrder::Volume);
        assert!(settings_from_config(&config, true).by_volume);
    }

    /// A failed start of this server's OCR is tried again after 30 s, 2 min, 10 min,
    /// then every 30 min.
    #[test]
    fn failed_local_starts_wait_longer_each_time_up_to_half_an_hour() {
        let waits: Vec<String> = (1..=6)
            .map(|n| wait_text(local_retry_delay(&LOCAL_RETRY_STEPS, n)))
            .collect();
        assert_eq!(
            waits,
            ["30 s", "2 min", "10 min", "30 min", "30 min", "30 min"]
        );
        assert_eq!(
            local_retry_delay(&LOCAL_RETRY_STEPS, u32::MAX),
            Duration::from_secs(1800)
        );
        assert_eq!(wait_text(Duration::from_millis(200)), "200 ms");
        assert_eq!(wait_text(Duration::from_secs(90)), "90 s");
    }
}
