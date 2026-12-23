//! `processor serve`: log in, register, hold the socket, run what the library sends,
//! and register again whenever the connection ends (spec remote-processors §8.1, §9.1).
//!
//! A refused login is final (the caller exits 1). A socket answered 409 (or a
//! registration the library no longer knows) re-registers after a 1 s floor; every
//! other ending backs off 5 s, doubling to 300 s, reset by a successful registration.
//! Whatever ends a connection, everything in flight is shut down silently: the
//! library sees the socket close without the sessions' `exit`s, which is a processor
//! going away — every claim goes back unrecorded and nothing is blamed.
//!
//! The OCR runs in a worker process of its own ([`crate::worker`]), as a library's own
//! does: this process keeps the registration, the socket, the owner's pause and the
//! updates, and passes ops and events on; the worker downloads the archives, reads them
//! and uploads the sidecars. A worker that grew is replaced between two volumes, and
//! the library shows the machine as replacing its OCR worker meanwhile (an older
//! library: as paused by its owner); one with nothing to do leaves after a minute. Each
//! connection starts with a worker of its own, whose `hello` is what the machine
//! registers with; a worker that dies with work in hand ends the connection, as this
//! process dying would.
//!
//! A worker that does not start is no fault of the library's: the processor registers
//! all the same, with nothing to run and not available (`no-ocr`, and why), and goes on
//! trying in longer and longer waits over that connection; once one starts, it registers
//! again with what it runs.
//!
//! Automatic update (`processor.auto_update`, on unless the config says off; PROTOCOL.md
//! "Version mismatch"):
//! when the registration reply's `version_mismatch` says the library is newer, the hub
//! drains (after-volume: the running volumes finish and upload, the rest go back), the
//! [`ServeOptions::installer`] installs exactly the library's release, and `serve`
//! returns [`ServeExit::Updated`] so the binary restarts into it. A library that is
//! older is only reported (never a downgrade); a failed install keeps this version
//! running and is retried with backoff (`bunko_update::auto::Retry`). Progress goes to
//! the library as `update_status` events and to the control API's `status.update`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bunko_control::{PauseMode, PauseState};
use bunko_proto::{
    Availability, Event, HEARTBEAT_SECONDS, OcrInstall, Op, PROTOCOL_VERSION, RegisterReply,
    RegisterRequest, UpdateReport, VersionMismatch,
};
use bunko_update::auto::{InstallFailure, ProcessorAction, ReleaseInstaller, Retry};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::bench::BenchConfig;
use crate::client::{ClientError, LibraryClient, WebSocket};
use crate::config::ProcessorConfig;
use crate::fetch::FetchTiming;
use crate::lock::lock_storage;
use crate::pipeline::PagePipeline;
use crate::session::{Announced, INSTALLING, NO_OCR, availability_for};
use crate::spool::ArchiveSpool;
use crate::status::{State, write_status};
use crate::worker::wire::LibraryLink;
use crate::worker::{
    self, Gone, HostLink, HostOptions, Library, Recycle, RemoteOptions, Spawn, Whose, in_process,
    memory,
};

pub const BACKOFF_START: Duration = Duration::from_secs(5);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
/// A 409 says "register again now" — but not faster than this.
pub const REREGISTER_FLOOR: Duration = Duration::from_secs(1);
/// No frame at all from the library for this long: it is gone (2 heartbeats + 5 s).
pub const SOCKET_SILENCE: Duration = Duration::from_secs(2 * HEARTBEAT_SECONDS + 5);
/// The processor says `ping` when it has said nothing for this long.
pub const KEEPALIVE: Duration = Duration::from_secs(10);
/// The setting that limits what the worker may hold, as its log line names it.
const MEMORY_SETTING: &str = "processor.worker_memory_mb";

/// Where the OCR runs.
#[derive(Clone)]
pub enum Engines {
    /// In workers this starts (the binary's `ocr-worker` processes).
    Workers(Arc<dyn Spawn>),
    /// In workers that are tasks of this process, over this pipeline (tests, the fake
    /// processor).
    InProcess(Arc<dyn PagePipeline>),
}

/// Everything `serve` needs.
pub struct ServeOptions {
    pub config: ProcessorConfig,
    pub engines: Engines,
    /// How the workers are kept: `serve` adds what a connection brings (the pause, the
    /// activity, the library).
    pub worker: HostOptions,
    /// For [`Engines::InProcess`]; a worker process has its own.
    pub timing: FetchTiming,
    /// Cancel to stop (SIGTERM / Ctrl+C): sessions are abandoned silently.
    pub shutdown: CancellationToken,
    /// Log every op.
    pub verbose: bool,
    /// The first reconnect wait (doubles up to [`BACKOFF_MAX`]); tests shorten it.
    pub backoff_start: Duration,
    /// The numbers benchmarks run by (`jobs` = this processor's sessions), for
    /// [`Engines::InProcess`]; a worker process has its own.
    pub bench: BenchConfig,
    /// The local control API (GUI.md §2-3): its pause is obeyed, its activity and link
    /// state kept current. None: no control API (tests, `MOKURO_CONTROL=off`).
    pub control: Option<bunko_control::Control>,
    /// Installs a release for `processor.auto_update` (the binary supplies it). None:
    /// a version mismatch is only reported.
    pub installer: Option<Arc<dyn ReleaseInstaller>>,
    /// The first retry wait after a failed automatic update (tests shorten it).
    pub retry_first: Duration,
    /// The background OCR backend install (the binary runs it): while it runs the
    /// processor registers as not available (reason `installing`, with its progress)
    /// and takes no work; once it is done the processor registers again with what it
    /// can run now. None: no install (tests, the lite build).
    pub install: Option<crate::session::InstallWatch>,
    /// Called after each registration whose reply names the library's engines (kept in
    /// [`crate::wants`]): the binary fetches the models it lacks for them. None: nothing.
    pub on_engines: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// How `serve` ended without an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeExit {
    /// Shutdown (SIGTERM / Ctrl+C / the control API's stop).
    Stopped,
    /// An automatic update installed this release, or the program was replaced by it:
    /// restart into it.
    Updated(String),
}

impl ServeOptions {
    /// Over `pipeline`, in this process ([`Engines::InProcess`]).
    pub fn new(config: ProcessorConfig, pipeline: Arc<dyn PagePipeline>) -> ServeOptions {
        ServeOptions::with(config, Engines::InProcess(pipeline))
    }

    /// With worker processes `spawn` starts, replaced when they grow past
    /// `processor.worker_memory_mb`.
    pub fn with_workers(config: ProcessorConfig, spawn: Arc<dyn Spawn>) -> ServeOptions {
        let limit = memory::limit_bytes(config.processor.worker_memory_mb);
        let mut options = ServeOptions::with(config, Engines::Workers(spawn));
        options.worker.recycle = Some(Recycle::new(Arc::new(limit.into()), MEMORY_SETTING));
        options
    }

    fn with(config: ProcessorConfig, engines: Engines) -> ServeOptions {
        let mut worker = HostOptions::new(work_dir(&config));
        worker.whose = Whose::Processor;
        let bench = BenchConfig {
            jobs: config.processor.max_sessions.max(1) as usize,
            ..BenchConfig::default()
        };
        ServeOptions {
            bench,
            config,
            engines,
            worker,
            timing: FetchTiming::default(),
            shutdown: CancellationToken::new(),
            verbose: false,
            backoff_start: BACKOFF_START,
            control: None,
            installer: None,
            retry_first: bunko_update::auto::retry_first(),
            install: None,
            on_engines: None,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ServeError {
    #[error("another processor is running on {}; give each processor its own `storage`", .0.display())]
    StorageLocked(PathBuf),
    /// Exit 1.
    #[error("Login refused: {0}")]
    LoginRefused(String),
    #[error("{0}")]
    Storage(String),
}

/// How a worker of a processor with this storage and `sessions` session slots keeps the
/// archives it downloads.
pub fn remote_options(storage: PathBuf, archive_memory_mb: u64, sessions: u32) -> RemoteOptions {
    RemoteOptions {
        storage,
        archive_memory_mb,
        // One per session slot: what a library taking work by volume asks to keep for
        // each session's next job.
        kept_archives: sessions.max(1) as usize,
        timing: FetchTiming::default(),
    }
}

impl Engines {
    fn spawner(&self, options: &ServeOptions) -> Arc<dyn Spawn> {
        match self {
            Engines::Workers(spawn) => spawn.clone(),
            Engines::InProcess(pipeline) => {
                let pipeline = pipeline.clone();
                let work = work_dir(&options.config);
                let bench = options.bench.clone();
                let processor = &options.config.processor;
                let remote = RemoteOptions {
                    timing: options.timing.clone(),
                    ..remote_options(
                        processor.storage.clone(),
                        processor.archive_memory_mb,
                        processor.max_sessions,
                    )
                };
                in_process::InProcessSpawner::new(move |_| {
                    Ok(in_process::serving_link(
                        pipeline.clone(),
                        work.clone(),
                        bench.clone(),
                        Some(remote.clone()),
                    ))
                })
            }
        }
    }
}

/// `<storage>/.processing/work`: per-claim workspaces (sidecars before upload).
pub fn work_dir(config: &ProcessorConfig) -> PathBuf {
    config.processor.storage.join(".processing").join("work")
}

/// Run until `shutdown` or an installed automatic update (Ok) or a refused login (Err).
pub async fn serve(options: ServeOptions) -> Result<ServeExit, ServeError> {
    let storage = options.config.processor.storage.clone();
    std::fs::create_dir_all(&storage)
        .map_err(|e| ServeError::Storage(format!("could not create {}: {e}", storage.display())))?;
    // FIRST, before anything touches the storage.
    let _lock = lock_storage(&storage)
        .map_err(|e| ServeError::Storage(format!("could not lock {}: {e}", storage.display())))?
        .ok_or_else(|| ServeError::StorageLocked(storage.clone()))?;
    ArchiveSpool::new(&storage, 0).sweep();
    let _ = std::fs::remove_dir_all(work_dir(&options.config));
    let result = serve_loop(&options).await;
    if result == Ok(ServeExit::Stopped) {
        write_status(
            &storage,
            State::Stopped,
            &options.config.library.url,
            None,
            None,
        );
        tracing::info!("Processor stopped");
    }
    result
}

/// Keep the control API's view of the link current.
fn link_state(options: &ServeOptions, phase: bunko_control::LinkPhase, error: Option<&str>) {
    if let Some(c) = &options.control {
        c.set_link(phase, Some(&options.config.library.url), error);
    }
}

async fn pause(shutdown: &CancellationToken, wait: Duration) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => false,
        _ = tokio::time::sleep(wait) => true,
    }
}

enum Next {
    Backoff,
    AtOnce,
}

/// The automatic update across connections: its retry clock, what it last said, and its
/// install under way.
struct UpdateTrack {
    retry: Retry,
    report: Option<UpdateReport>,
    /// The version being installed, and by what. Not the connection's: once it switches
    /// the program nothing calls it off, so what became of it is always heard.
    installing: Option<(String, AbortOnDrop)>,
}

impl UpdateTrack {
    /// Remember and publish (control API) a new state; the caller sends it to the
    /// library too when connected.
    fn set(
        &mut self,
        options: &ServeOptions,
        report: UpdateReport,
        problems: Vec<bunko_control::Problem>,
    ) {
        if let Some(c) = &options.control {
            let since = match &self.report {
                Some(r) if r.state == report.state => c.update_view().and_then(|v| v.since),
                _ => Some(bunko_update::auto::now_rfc3339()),
            };
            c.set_update(Some(bunko_control::UpdateView {
                state: report.state.clone(),
                version: report.version.clone(),
                from: None,
                message: report.message.clone(),
                auto: options.config.processor.auto_update,
                since,
            }));
            c.set_update_problems(problems);
        }
        self.report = Some(report);
    }

    /// The install under way ends (never, if there is none).
    async fn install_over(&mut self) -> Result<String, InstallFailure> {
        match &mut self.installing {
            Some((_, task)) => (&mut task.0).await.unwrap_or_else(|e| {
                Err(InstallFailure::retry(format!("the installer stopped: {e}")))
            }),
            None => std::future::pending().await,
        }
    }

    /// Take in how the install ended: the version to restart into, or a failure to try
    /// again later; and the report to make of it.
    fn install_ended(
        &mut self,
        options: &ServeOptions,
        result: Result<String, InstallFailure>,
    ) -> (Option<String>, UpdateReport) {
        let v = self.installing.take().map(|(v, _)| v).unwrap_or_default();
        let f = match result {
            Ok(installed) => {
                self.retry.succeeded();
                let r = report(
                    "restarting",
                    Some(&installed),
                    Some(format!("restarting into {installed}")),
                    None,
                );
                self.set(options, r.clone(), Vec::new());
                return (Some(installed), r);
            }
            Err(f) => f,
        };
        let wait = self.retry.failed(&v, &f.message, Instant::now());
        tracing::error!(
            "Automatic update to {v} failed: {}; still running {}, taking work again; next try in {} min",
            f.message,
            env!("CARGO_PKG_VERSION"),
            wait.as_secs().div_ceil(60)
        );
        let (state, problems) = if f.needs_owner {
            (
                "blocked",
                vec![bunko_control::Problem::update_needs_you(
                    format!("The automatic update to {v} needs you: {}", f.message),
                    f.action
                        .clone()
                        .unwrap_or_else(|| "See the processor log.".into()),
                )],
            )
        } else if self.retry.keeps_failing() {
            (
                "failed",
                vec![bunko_control::Problem::update_needs_you(
                    format!("The automatic update to {v} keeps failing: {}", f.message),
                    "See the processor log.".to_string(),
                )],
            )
        } else {
            (
                "failed",
                vec![bunko_control::Problem::update_warning(
                    format!(
                        "The automatic update to {v} failed (trying again later): {}",
                        f.message
                    ),
                    None,
                )],
            )
        };
        let r = report(state, Some(&v), Some(f.message.clone()), f.action.clone());
        self.set(options, r.clone(), problems);
        (None, r)
    }
}

/// What the registration reply means for the automatic update, and the report to make.
fn mismatch_of(reply: &RegisterReply) -> (Option<VersionMismatch>, bool) {
    match &reply.version_mismatch {
        Some(m) => (Some(m.clone()), true),
        // A library that predates the field: compare here, but only to report.
        None => (
            VersionMismatch::between(&reply.version, env!("CARGO_PKG_VERSION")),
            false,
        ),
    }
}

fn report(
    state: &str,
    version: Option<&str>,
    message: Option<String>,
    action: Option<String>,
) -> UpdateReport {
    UpdateReport {
        state: state.into(),
        version: version.map(str::to_string),
        message,
        action,
    }
}

/// Decide at registration: `Some(version)` to update now; otherwise report.
fn on_registered(
    options: &ServeOptions,
    track: &mut UpdateTrack,
    reply: &RegisterReply,
) -> Option<String> {
    if let Some(wants) = &reply.engines {
        let storage = &options.config.processor.storage;
        match crate::wants::write(storage, wants) {
            Ok(changed) => {
                if changed {
                    tracing::info!(
                        "The library runs {}: models are fetched for these",
                        if wants.is_empty() {
                            "no engine".to_string()
                        } else {
                            wants
                                .iter()
                                .map(|w| w.engine.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    );
                }
                if let Some(hook) = &options.on_engines {
                    hook();
                }
            }
            Err(e) => tracing::warn!(
                "Could not keep the library's engines in {}: {e}",
                crate::wants::path(storage).display()
            ),
        }
    }
    let (mismatch, from_library) = mismatch_of(reply);
    let auto = options.config.processor.auto_update && from_library && options.installer.is_some();
    let ours = env!("CARGO_PKG_VERSION");
    match bunko_update::auto::processor_action(mismatch.as_ref(), auto) {
        ProcessorAction::Nothing => {
            if track.report.as_ref().is_some_and(|r| r.state != "idle") {
                track.set(options, report("idle", None, None, None), Vec::new());
            }
            None
        }
        ProcessorAction::Update(v) => {
            if let Some(b) = bunko_update::auto::Blocked::read(&options.config.processor.storage)
                .filter(|b| b.blocks(&v))
            {
                tracing::warn!(
                    "The library runs {v}; the update to it was rolled back here ({}): not trying again",
                    b.reason
                );
                let action = format!(
                    "Fix the cause, then install {v} by hand ('mokuro-bunko update apply'); this processor stays on {ours}."
                );
                track.set(
                    options,
                    report(
                        "blocked",
                        Some(&v),
                        Some(format!("rolled back: {}", b.reason)),
                        Some(action.clone()),
                    ),
                    vec![bunko_control::Problem::update_needs_you(
                        format!("The update to {v} was rolled back: {}", b.reason),
                        action,
                    )],
                );
                return None;
            }
            if track.retry.may_try(&v, Instant::now()) {
                Some(v)
            } else {
                tracing::info!(
                    "The library runs {v}; the last automatic update to it failed, trying again later"
                );
                None
            }
        }
        ProcessorAction::ReportNewer(v) => {
            // Turning automatic updates on is advice only where they are off. On with
            // no installer: this copy cannot replace itself (a container, a package
            // manager's install).
            let hint = if !options.config.processor.auto_update {
                "Update this machine, or turn on automatic updates (processor.auto_update: true) so it follows the library."
            } else if options.installer.is_none() {
                "Update this machine the way it was installed (pull the new image, or update the package): this copy cannot update itself."
            } else {
                "Update this machine."
            };
            tracing::warn!("The library runs mokuro-bunko {v}, this processor {ours}. {hint}");
            track.set(
                options,
                report(
                    "off",
                    Some(&v),
                    Some(format!("the library runs {v}; this processor runs {ours}")),
                    None,
                ),
                vec![bunko_control::Problem::update_warning(
                    format!("The library runs mokuro-bunko {v}; this processor runs {ours}"),
                    Some(hint.into()),
                )],
            );
            None
        }
        ProcessorAction::ReportOlder(v) => {
            tracing::warn!(
                "The library runs mokuro-bunko {v}, older than this processor ({ours}): a processor never downgrades itself; update the library"
            );
            let action = format!(
                "Update the library to {ours} or newer (its admin panel → Updates); a processor never downgrades itself."
            );
            track.set(
                options,
                report(
                    "blocked",
                    Some(&v),
                    Some(format!("the library runs {v}, older than this processor ({ours})")),
                    Some(action.clone()),
                ),
                vec![bunko_control::Problem::update_needs_you(
                    format!("This processor ({ours}) cannot follow its library: the library runs the older {v}"),
                    action,
                )],
            );
            None
        }
        ProcessorAction::ReportUnknown(v) => {
            tracing::warn!(
                "The library runs mokuro-bunko {v:?}, this processor {ours}: versions do not compare; not updating"
            );
            None
        }
    }
}

/// A worker that started while the processor was connected without one, for its next
/// registration.
type Prepared = Arc<Mutex<Option<Worker>>>;

async fn retire_prepared(prepared: &Prepared) {
    let worker = prepared.lock().take();
    if let Some(worker) = worker {
        worker.retire().await;
    }
}

async fn serve_loop(options: &ServeOptions) -> Result<ServeExit, ServeError> {
    let prepared = Prepared::default();
    let result = connect_and_serve(options, &prepared).await;
    retire_prepared(&prepared).await;
    result
}

async fn connect_and_serve(
    options: &ServeOptions,
    prepared: &Prepared,
) -> Result<ServeExit, ServeError> {
    let starter = Starter::of(options);
    let config = &options.config;
    let storage = &config.processor.storage;
    let url = &config.library.url;
    let start = options.backoff_start;
    let mut backoff = start;
    let mut track = UpdateTrack {
        retry: Retry::with_first(options.retry_first),
        report: None,
        installing: None,
    };
    loop {
        if options.shutdown.is_cancelled() {
            return Ok(ServeExit::Stopped);
        }
        let connected = match connect(options, &starter, prepared).await {
            Err(NotConnected::Replaced(version)) => return Ok(restart_into(version)),
            Err(NotConnected::Refused(e)) => Err(e),
            Ok(connected) => Ok(connected),
        };
        let next = match connected {
            Err(ClientError::LoginRefused(e)) => {
                write_status(storage, State::Refused, url, None, Some(&e));
                link_state(
                    options,
                    bunko_control::LinkPhase::Refused,
                    Some(&format!("login refused: {e}")),
                );
                tracing::error!("Login refused: {e}");
                return Err(ServeError::LoginRefused(e));
            }
            Err(ClientError::Reregister(e)) => {
                tracing::warn!("{e}");
                Next::AtOnce
            }
            Err(ClientError::Library(e)) => {
                write_status(storage, State::Unreachable, url, None, Some(&e));
                link_state(options, bunko_control::LinkPhase::Disconnected, Some(&e));
                tracing::warn!("{e}; retrying in {}s", backoff.as_secs());
                Next::Backoff
            }
            Ok(connected) => {
                backoff = start;
                link_state(options, bunko_control::LinkPhase::Connected, None);
                say_connected(options, connected.no_ocr.as_ref());
                tracing::info!(
                    "Connected to {url} as {} ({} engine(s), {} session slot(s)); library {}",
                    config.processor.name,
                    connected.worker.link.hello.catalog.engines.len(),
                    config.processor.max_sessions,
                    connected.reply.version
                );
                let update = on_registered(options, &mut track, &connected.reply);
                let ended = run_connection(options, connected, &mut track, update).await;
                write_status(storage, State::Disconnected, url, None, None);
                // An install that was under way goes on without the connection: nothing
                // is started before it is over.
                let ended = match ended {
                    Ended::Shutdown | Ended::Updated(_) => ended,
                    ended => {
                        if let Some((v, _)) = &track.installing {
                            tracing::info!(
                                "The connection ended while mokuro-bunko {v} was being installed: waiting for that first"
                            );
                            retire_prepared(prepared).await;
                            let result = tokio::select! {
                                _ = options.shutdown.cancelled() => return Ok(ServeExit::Stopped),
                                result = track.install_over() => result,
                            };
                            track
                                .install_ended(options, result)
                                .0
                                .map_or(ended, Ended::Updated)
                        } else {
                            ended
                        }
                    }
                };
                let why = match &ended {
                    Ended::Shutdown
                    | Ended::Updated(_)
                    | Ended::Replaced(_)
                    | Ended::Installed
                    | Ended::Started => None,
                    Ended::Lost(r) | Ended::Closed(r) => Some(r.as_str()),
                };
                link_state(options, bunko_control::LinkPhase::Disconnected, why);
                match ended {
                    Ended::Shutdown => return Ok(ServeExit::Stopped),
                    Ended::Replaced(version) => return Ok(restart_into(version)),
                    Ended::Updated(v) => {
                        tracing::info!("Automatic update: installed mokuro-bunko {v}; restarting");
                        return Ok(ServeExit::Updated(v));
                    }
                    Ended::Installed => {
                        // One started meanwhile runs what was there before.
                        retire_prepared(prepared).await;
                        starter.start_afresh();
                        tracing::info!(
                            "OCR backend changed: registering again with what this processor can run now"
                        );
                        Next::AtOnce
                    }
                    Ended::Started => {
                        tracing::info!(
                            "This processor's OCR started: registering again with what it can run"
                        );
                        Next::AtOnce
                    }
                    Ended::Lost(reason) | Ended::Closed(reason) => {
                        tracing::warn!(
                            "Disconnected ({reason}); reconnecting in {}s",
                            backoff.as_secs()
                        );
                        Next::Backoff
                    }
                }
            }
        };
        let wait = match next {
            Next::AtOnce => REREGISTER_FLOOR.min(start),
            Next::Backoff => {
                let wait = backoff;
                backoff = (backoff * 2).min(BACKOFF_MAX);
                wait
            }
        };
        if !pause(&options.shutdown, wait).await {
            return Ok(ServeExit::Stopped);
        }
    }
}

/// The status file and the control API: connected, and whether the OCR starts (`no_ocr`:
/// it does not, and why).
fn say_connected(options: &ServeOptions, no_ocr: Option<&watch::Receiver<Option<FailedStart>>>) {
    let failed = no_ocr.and_then(|f| f.borrow().clone());
    let broken = failed.as_ref().map(|f| f.error.as_str());
    write_status(
        &options.config.processor.storage,
        broken.map_or(State::Connected, |_| State::NoOcr),
        &options.config.library.url,
        Some(&options.config.processor.name),
        broken,
    );
    if let Some(c) = &options.control {
        c.set_no_ocr(broken.map(|why| bunko_control::Problem {
            severity: bunko_control::Severity::Fail,
            text: format!("This processor's OCR does not start: {why}"),
            hint: Some(
                "It takes no work until it does, and goes on trying. See the processor log.".into(),
            ),
            kind: None,
        }));
    }
}

/// A registration and its socket, and the worker the machine registered with.
struct Connected {
    reply: RegisterReply,
    ws: WebSocket,
    worker: Worker,
    /// The install state the registration went with: the connection must say otherwise
    /// once the install is over.
    install: Option<OcrInstall>,
    /// The availability it went with.
    availability: Option<Availability>,
    /// No worker starts: it is not available while this connection lasts, and why (as it
    /// is now: the next try may fail for another reason).
    no_ocr: Option<watch::Receiver<Option<FailedStart>>>,
}

/// The host of one connection's workers.
struct Worker {
    link: HostLink,
    /// The pause its workers obey ([`in_force`]).
    pause: watch::Sender<Option<PauseState>>,
    library: watch::Sender<Option<LibraryLink>>,
    /// Why the connection must end ([`Library::lost`]).
    lost: mpsc::UnboundedReceiver<Gone>,
    /// What the install said before it started, which its machine registers with: an
    /// install that ended since is a change to `pump`, which registers again with what
    /// runs then, however long this one was [`Prepared`].
    install: Option<OcrInstall>,
}

/// What starts the workers of every connection.
#[derive(Clone)]
struct Starter {
    spawner: Arc<dyn Spawn>,
    host: HostOptions,
    control: Option<bunko_control::Control>,
    install: Option<watch::Receiver<Option<OcrInstall>>>,
    shutdown: CancellationToken,
    /// The wait after a first start that failed; doubled up to [`BACKOFF_MAX`].
    retry: Duration,
    /// The last start failed: why, and when the next is due (None: none is owed). Not a
    /// connection's: a socket that drops brings no start forward.
    failed: watch::Sender<Option<FailedStart>>,
}

/// A worker that did not start, until one does.
#[derive(Clone, Debug)]
struct FailedStart {
    error: String,
    /// It will not start by itself ([`Gone::Unstartable`]).
    permanent: bool,
    /// The wait it was given, and when that is over.
    wait: Duration,
    again_at: Instant,
}

impl FailedStart {
    fn availability(&self) -> Availability {
        Availability::no_ocr(self.error.clone(), self.permanent)
    }
}

/// Why no worker started.
enum NotStarted {
    /// The program on disk is this version now ([`Gone::Replaced`]).
    Replaced(String),
    /// [`Starter::failed`] says why.
    Failed,
}

/// Why there is no connection.
enum NotConnected {
    Refused(ClientError),
    /// The program on disk is this version now ([`Gone::Replaced`]).
    Replaced(String),
}

impl From<ClientError> for NotConnected {
    fn from(e: ClientError) -> NotConnected {
        NotConnected::Refused(e)
    }
}

/// The program was replaced under this process: it restarts into the new one, whose
/// workers it can use.
fn restart_into(version: String) -> ServeExit {
    tracing::warn!("The mokuro-bunko on disk is {version} now: restarting into it");
    ServeExit::Updated(version)
}

impl Starter {
    fn of(options: &ServeOptions) -> Starter {
        Starter {
            spawner: options.engines.spawner(options),
            host: options.worker.clone(),
            control: options.control.clone(),
            install: options.install.clone(),
            shutdown: options.shutdown.clone(),
            retry: options.backoff_start,
            failed: watch::channel(None).0,
        }
    }

    /// What the install says now.
    fn installed(&self) -> Option<OcrInstall> {
        self.install.as_ref().and_then(|rx| rx.borrow().clone())
    }

    /// How long until the next start is due (None: now).
    fn not_before(&self) -> Option<Duration> {
        let failed = self.failed.borrow();
        let left = failed
            .as_ref()?
            .again_at
            .saturating_duration_since(Instant::now());
        (!left.is_zero()).then_some(left)
    }

    /// What a worker loads has changed: the next start is not one more of the same.
    fn start_afresh(&self) {
        self.failed.send_replace(None);
    }

    /// A start failed: the next one is due after a longer wait than the last.
    fn note_failure(&self, error: String, permanent: bool) {
        let last = self.failed.borrow().as_ref().map(|f| f.wait);
        let wait = match last {
            _ if permanent => BACKOFF_MAX,
            Some(wait) => (wait * 2).min(BACKOFF_MAX),
            None => self.retry,
        };
        if permanent {
            tracing::error!(
                "This processor's OCR cannot start, and will not by itself: install mokuro-bunko again on this machine, or update it. Trying again in {} min",
                wait.as_secs().div_ceil(60)
            );
        } else {
            tracing::warn!(
                "This processor's OCR does not start; trying again in {}s",
                wait.as_secs()
            );
        }
        self.failed.send_replace(Some(FailedStart {
            error,
            permanent,
            wait,
            again_at: Instant::now() + wait,
        }));
    }

    /// Start the host and its first worker, which says what this machine can run.
    async fn start(&self, cancel: CancellationToken) -> Result<Worker, NotStarted> {
        let (pause, pause_rx) = watch::channel(owner_pause(self.control.as_ref()));
        let (library, link) = watch::channel(None);
        let (lost_tx, mut lost) = mpsc::unbounded_channel();
        let mut host = self.host.clone();
        host.pause = Some(pause_rx);
        host.activity = self.control.as_ref().and_then(|c| c.activity().cloned());
        host.library = Some(Library {
            link,
            lost: lost_tx,
        });
        let called_off = cancel.clone();
        let install = self.installed();
        match worker::start(self.spawner.clone(), host, cancel).await {
            Ok(link) => {
                self.failed.send_replace(None);
                Ok(Worker {
                    link,
                    pause,
                    library,
                    lost,
                    install,
                })
            }
            Err(error) => Err(match lost.try_recv() {
                Ok(Gone::Replaced(version)) => NotStarted::Replaced(version),
                gone => {
                    // (A start called off is no failure of the worker's.)
                    if !called_off.is_cancelled() {
                        self.note_failure(error, matches!(gone, Ok(Gone::Unstartable(_))));
                    }
                    NotStarted::Failed
                }
            }),
        }
    }

    /// Stand in for a worker that did not start: it has nothing to run and refuses what
    /// it is given, and goes on trying to start one. That one is `prepared` for the next
    /// registration, which [`Gone::Started`] asks for. `install`: what the install said
    /// before the start that failed.
    fn keep_trying(&self, prepared: &Prepared, install: Option<OcrInstall>) -> Worker {
        let (pause, _) = watch::channel(None);
        let (library, _) = watch::channel(None);
        let (lost_tx, lost) = mpsc::unbounded_channel();
        let (ops, ops_rx) = mpsc::channel(OPS_WAITING);
        let (events_tx, events) = mpsc::channel(OPS_WAITING);
        let (changed_tx, changed) = watch::channel(0);
        let (starter, prepared) = (self.clone(), prepared.clone());
        let finished = tokio::spawn(async move {
            let _changed = changed_tx;
            let gone = starter.tries(ops_rx, events_tx, prepared).await;
            if let Some(gone) = gone {
                let _ = lost_tx.send(gone);
            }
        });
        Worker {
            link: HostLink {
                ops,
                events,
                hello: worker::wire::Hello {
                    protocol: worker::wire::WORKER_PROTOCOL,
                    version: worker::VERSION.into(),
                    pid: 0,
                    catalog: Default::default(),
                    host: Default::default(),
                    report: serde_json::Value::Null,
                },
                finished,
                changed,
                // Never replaced: there is none.
                replacements: watch::channel(0).1,
            },
            pause,
            library,
            lost,
            install,
        }
    }

    /// Try until a worker starts, or the connection ends (None).
    async fn tries(
        self,
        mut ops: mpsc::Receiver<Op>,
        events: mpsc::Sender<Event>,
        prepared: Prepared,
    ) -> Option<Gone> {
        let cancel = self.shutdown.child_token();
        loop {
            let attempt = async {
                if let Some(wait) = self.not_before()
                    && !pause(&cancel, wait).await
                {
                    return None;
                }
                Some(self.start(cancel.clone()).await)
            };
            tokio::pin!(attempt);
            let tried = loop {
                tokio::select! {
                    tried = &mut attempt => break tried,
                    op = ops.recv() => match op {
                        Some(op) => {
                            for event in refused(&op, NO_OCR).into_iter().flatten() {
                                let _ = events.send(event).await;
                            }
                        }
                        // The connection is over: one starting now is not left behind.
                        None => {
                            cancel.cancel();
                            if let Some(Ok(worker)) = attempt.await {
                                worker.retire().await;
                            }
                            return None;
                        }
                    },
                }
            };
            match tried? {
                Ok(worker) => {
                    *prepared.lock() = Some(worker);
                    return Some(Gone::Started);
                }
                Err(NotStarted::Replaced(version)) => return Some(Gone::Replaced(version)),
                Err(NotStarted::Failed) if cancel.is_cancelled() => return None,
                Err(NotStarted::Failed) => {}
            }
        }
    }
}

impl Worker {
    /// Everything it does stops without a word, and its worker is gone (killed, if it
    /// must be) when this returns: the next connection's never starts beside it.
    async fn retire(self) {
        let HostLink {
            ops,
            events,
            finished,
            ..
        } = self.link;
        drop(ops);
        // A host waiting to pass an event on is let go at once.
        drop(events);
        let _ = finished.await;
    }
}

/// The owner's pause as it is now.
fn owner_pause(control: Option<&bunko_control::Control>) -> Option<PauseState> {
    control
        .and_then(|c| c.pause_ctl())
        .and_then(|p| p.current())
}

/// Start a worker (or take the one `prepared`), register with what it can run, open the
/// socket. Where none starts, the registration says so.
async fn connect(
    options: &ServeOptions,
    starter: &Starter,
    prepared: &Prepared,
) -> Result<Connected, NotConnected> {
    let config = &options.config;
    let client = LibraryClient::new(&config.library, &config.processor.name)?;
    let stopping = || ClientError::Library("stopping".into());
    // The login first: no worker is started (a GPU runtime's load) for a library that
    // cannot be reached or refuses the account.
    tokio::select! {
        _ = options.shutdown.cancelled() => return Err(stopping().into()),
        r = client.issue_token() => r?,
    };
    let install = starter.installed();
    // Its own at every registration: models that finished downloading, or another
    // backend, show up.
    let ready = prepared.lock().take();
    let started = match (ready, starter.not_before()) {
        (Some(worker), _) => Ok(worker),
        // It is not time to try again: what failed last still holds.
        (None, Some(wait)) => {
            tracing::info!(
                "This processor's OCR did not start last time; the next try is due in {}s",
                wait.as_secs()
            );
            Err(NotStarted::Failed)
        }
        (None, None) => starter.start(options.shutdown.clone()).await,
    };
    let (worker, no_ocr) = match started {
        Ok(worker) => (worker, None),
        Err(NotStarted::Replaced(version)) => return Err(NotConnected::Replaced(version)),
        Err(NotStarted::Failed) if options.shutdown.is_cancelled() => {
            return Err(stopping().into());
        }
        Err(NotStarted::Failed) => {
            let failed = starter.failed.subscribe();
            (starter.keep_trying(prepared, install), Some(failed))
        }
    };
    let broken = no_ocr
        .as_ref()
        .and_then(|f| f.borrow().as_ref().map(FailedStart::availability));
    match register(
        options,
        &client,
        &worker.link.hello,
        worker.install.clone(),
        broken.as_ref(),
    )
    .await
    {
        Ok((reply, ws, install, availability)) => {
            worker.library.send_replace(Some(LibraryLink {
                library: config.library.clone(),
                name: config.processor.name.clone(),
                token: client.credentials().token(),
                results: reply.results.clone(),
            }));
            Ok(Connected {
                reply,
                ws,
                worker,
                install,
                availability,
                no_ocr,
            })
        }
        Err(e) => {
            worker.retire().await;
            Err(e.into())
        }
    }
}

type Registered = (
    RegisterReply,
    WebSocket,
    Option<OcrInstall>,
    Option<Availability>,
);

async fn register(
    options: &ServeOptions,
    client: &LibraryClient,
    machine: &worker::wire::Hello,
    install: Option<OcrInstall>,
    no_ocr: Option<&Availability>,
) -> Result<Registered, ClientError> {
    let config = &options.config;
    let mut host = machine.host.clone();
    if host.version.is_empty() {
        host.version = env!("CARGO_PKG_VERSION").to_string();
    }
    if let Some(c) = &options.control {
        c.set_devices(&machine.catalog.devices);
    }
    // A paused processor (or one still installing its OCR backend) says so in its
    // registration: it is offered nothing at all.
    let availability = availability_for(
        owner_pause(options.control.as_ref()).map(|s| s.availability()),
        install.as_ref(),
    )
    .or_else(|| no_ocr.cloned());
    let request = RegisterRequest {
        protocol: PROTOCOL_VERSION,
        name: Some(config.processor.name.clone()),
        public_name: config.processor.public_name.clone(),
        host,
        catalog: machine.catalog.clone(),
        max_sessions: config.processor.max_sessions,
        availability: availability.clone(),
    };
    let reply = tokio::select! {
        _ = options.shutdown.cancelled() => return Err(ClientError::Library("stopping".into())),
        r = client.register(&request) => r?,
    };
    let ws = client.connect_socket(&reply.socket).await?;
    Ok((reply, ws, install, availability))
}

enum Ended {
    Shutdown,
    Lost(String),
    Closed(String),
    /// The OCR backend install finished: register again (a fresh catalog).
    Installed,
    /// A worker started at last ([`Gone::Started`]).
    Started,
    /// The automatic update installed this version.
    Updated(String),
    /// The program on disk is this version now ([`Gone::Replaced`]).
    Replaced(String),
}

impl From<Gone> for Ended {
    fn from(gone: Gone) -> Ended {
        match gone {
            Gone::Lost(reason) => Ended::Lost(reason),
            Gone::Replaced(version) => Ended::Replaced(version),
            Gone::Unstartable(error) => {
                Ended::Lost(format!("this processor's OCR worker cannot start: {error}"))
            }
            Gone::Started => Ended::Started,
        }
    }
}

/// The pause the worker obeys: the update's drain (after the running volumes) whatever
/// the owner's says, but that a `now` pause goes further.
fn in_force(owner: Option<PauseState>, drain: Option<&PauseState>) -> Option<PauseState> {
    match (owner, drain) {
        (Some(owner), _) if owner.mode == PauseMode::Now => Some(owner),
        (_, Some(drain)) => Some(drain.clone()),
        (owner, None) => owner,
    }
}

/// What the library handed out over this connection and has not heard the end of.
#[derive(Default)]
struct Running {
    sessions: HashSet<String>,
    /// Claim → session.
    claims: HashMap<String, String>,
    benches: HashSet<String>,
}

impl Running {
    /// An op passed on (one the worker drops for its ids is not counted).
    fn op(&mut self, op: &Op) {
        if !worker::host::valid_ids(op) {
            return;
        }
        match op {
            Op::OpenSession { sid, .. } => {
                self.sessions.insert(sid.clone());
            }
            Op::Volume(v) if self.sessions.contains(&v.sid) => {
                self.claims.insert(v.claim.clone(), v.sid.clone());
            }
            Op::Bench(b) => {
                self.benches.insert(b.bid.clone());
            }
            _ => {}
        }
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::VolumeDone { id, .. }
            | Event::VolumeFailed { id, .. }
            | Event::VolumeReturned { id, .. } => {
                self.claims.remove(id);
            }
            Event::Released { claims } => {
                for id in claims {
                    self.claims.remove(id);
                }
            }
            Event::Exit { sid, .. } => {
                self.sessions.remove(sid);
                self.benches.remove(sid);
                self.claims.retain(|_, of| of != sid);
            }
            _ => {}
        }
    }

    /// Volumes and benchmarks: what an update waits for.
    fn in_flight(&self) -> usize {
        self.claims.len() + self.benches.len()
    }
}

/// What `op` is answered while no worker may have it, for `why` (the OCR backend
/// installs, and what a worker loads is being replaced; no worker starts). None: nothing
/// is said to it.
fn refused(op: &Op, why: &str) -> Option<Vec<Event>> {
    match op {
        Op::Volume(v) => {
            tracing::info!("volume {}: {why}, giving it back", v.claim);
            Some(vec![Event::Released {
                claims: vec![v.claim.clone()],
            }])
        }
        Op::OpenSession { sid, .. } => {
            tracing::info!("session {sid}: {why}, not opening it");
            Some(vec![Event::Exit {
                sid: sid.clone(),
                returncode: None,
                unfinished: Some(Vec::new()),
            }])
        }
        Op::Bench(b) => {
            tracing::info!("benchmark {}: {why}, not running it", b.bid);
            Some(vec![
                Event::Fatal {
                    sid: b.bid.clone(),
                    error: why.to_string(),
                },
                Event::Exit {
                    sid: b.bid.clone(),
                    returncode: None,
                    unfinished: None,
                },
            ])
        }
        _ => None,
    }
}

/// The automatic update within one connection.
enum Phase {
    Idle,
    /// Drained; waiting for the running volumes to finish.
    Draining(String),
    /// [`UpdateTrack::installing`].
    Installing,
}

/// One event to the library, over the socket.
async fn tell(ws: &mut WebSocket, event: &Event, last_sent: &mut Instant) -> Result<(), Ended> {
    let text = match serde_json::to_string(event) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("could not encode an event: {e}");
            return Ok(());
        }
    };
    ws.send(Message::Text(text.into()))
        .await
        .map_err(|e| Ended::Closed(format!("the socket failed: {e}")))?;
    *last_sent = Instant::now();
    Ok(())
}

async fn changed_opt<T>(rx: Option<&mut watch::Receiver<T>>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

/// The most ops that wait for the worker's host before no more are read off the socket.
const OPS_WAITING: usize = 256;

async fn run_connection(
    options: &ServeOptions,
    connected: Connected,
    track: &mut UpdateTrack,
    update: Option<String>,
) -> Ended {
    let Connected {
        reply,
        mut ws,
        mut worker,
        install,
        availability,
        no_ocr,
    } = connected;
    let mut running = Running::default();
    let ended = pump(
        options,
        &reply,
        &mut ws,
        &mut worker,
        &mut running,
        track,
        update,
        install,
        availability,
        no_ocr,
    )
    .await
    .unwrap_or_else(|ended| ended);
    // Nothing more is said from here on: no event of the teardown may reach the library,
    // or a processor switched off would read as a runner that crashed.
    let sessions = running.sessions.len();
    worker.retire().await;
    if sessions > 0 {
        tracing::info!(
            "{sessions} session(s) ended with the connection; the library returns their volumes"
        );
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
    ended
}

/// Pass ops and events between the library and the worker until the connection ends
/// (either way of the result says how).
#[allow(clippy::too_many_arguments)]
async fn pump(
    options: &ServeOptions,
    reply: &RegisterReply,
    ws: &mut WebSocket,
    worker: &mut Worker,
    running: &mut Running,
    track: &mut UpdateTrack,
    update: Option<String>,
    registered_install: Option<OcrInstall>,
    registered_availability: Option<Availability>,
    mut no_ocr: Option<watch::Receiver<Option<FailedStart>>>,
) -> Result<Ended, Ended> {
    let mut last_heard = Instant::now();
    let mut last_sent = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // Ops the worker's host had no room for yet, oldest first: this never waits for it,
    // since it may be waiting to pass an event on here.
    let mut waiting: VecDeque<Op> = VecDeque::new();

    // The availability: the pause in force and the install, told whenever it changes,
    // before the worker acts on it (it gives volumes back).
    let mut owner = options
        .control
        .as_ref()
        .and_then(|c| c.pause_ctl())
        .map(|p| p.subscribe());
    if let Some(rx) = &mut owner {
        rx.mark_unchanged();
    }
    let mut drain: Option<PauseState> = None;
    let failed = no_ocr.clone();
    // The worker is being replaced: a hold of its own beside the owner's pause, the
    // update's, the install's. It begins with the watch, whatever hides it, and ends with
    // the host's own word for its end (`replaced`), counted here, and no other: what it
    // said of the owner's pause may be read late, with events of the old worker still
    // behind it.
    let begun = worker.link.replacements.clone();
    let mut replaced = 0;
    let available = |drain: Option<&PauseState>, replaced: u64| {
        availability_for(
            in_force(owner_pause(options.control.as_ref()), drain)
                .or_else(|| (*begun.borrow() != replaced).then(worker::host::replacing_pause))
                .map(|s| s.availability()),
            options
                .install
                .as_ref()
                .and_then(|rx| rx.borrow().clone())
                .as_ref(),
        )
        .or_else(|| {
            let failed = failed.as_ref()?.borrow();
            failed.as_ref().map(FailedStart::availability)
        })
    };
    let now = available(None, replaced);
    // What the registration said is over is taken back; what holds is said once more.
    let mut announced = Announced::of(registered_availability.filter(|_| now.is_none()));
    if let Some(event) = announced.tell(now, true) {
        tell(ws, &event, &mut last_sent).await?;
    }
    worker
        .pause
        .send_replace(owner_pause(options.control.as_ref()));

    // The library hears where the update stands (and an older processor's state).
    // Only a library that reported the mismatch hears about the update (an older one
    // would log every report as an unknown event).
    let tells = reply.version_mismatch.is_some();
    macro_rules! say_update {
        ($report:expr) => {
            if tells {
                tell(ws, &Event::UpdateStatus($report), &mut last_sent).await?;
            }
        };
    }
    // The pause in force changed: the library first, then the worker.
    macro_rules! apply_pause {
        () => {
            if let Some(event) = announced.tell(available(drain.as_ref(), replaced), true) {
                tell(ws, &event, &mut last_sent).await?;
            }
            worker.pause.send_replace(in_force(
                owner_pause(options.control.as_ref()),
                drain.as_ref(),
            ));
        };
    }
    if let Some(r) = &track.report {
        say_update!(r.clone());
    }
    let mut phase = Phase::Idle;
    // The version to follow and when to try (now, or after a failure's wait).
    let target = update.or_else(|| {
        // A failed earlier attempt at the library's version: try again when due.
        let (m, from_library) = mismatch_of(reply);
        let auto =
            options.config.processor.auto_update && from_library && options.installer.is_some();
        match bunko_update::auto::processor_action(m.as_ref(), auto) {
            ProcessorAction::Update(v)
                if !bunko_update::auto::Blocked::read(&options.config.processor.storage)
                    .is_some_and(|b| b.blocks(&v)) =>
            {
                Some(v)
            }
            _ => None,
        }
    });
    // The install's end re-registers (done, or a failure that cleared) or says the
    // processor is available after all (failed). It may have changed since the
    // registration. A watch keeps only the latest value, so a failure that cleared
    // quickly can look like running straight to none: that is an end too.
    let failed_view =
        |v: Option<&OcrInstall>| v.is_some_and(|i| i.failed() || i.state == OcrInstall::MISSING);
    let is_done = |v: Option<&OcrInstall>| v.is_some_and(|i| i.state == OcrInstall::DONE);
    let is_running = |v: Option<&OcrInstall>| v.is_some_and(|i| i.running());
    let mut install = options.install.clone();
    let now = install
        .as_mut()
        .and_then(|rx| rx.borrow_and_update().clone());
    let mut install_running = is_running(registered_install.as_ref());
    let mut install_failed = failed_view(registered_install.as_ref());
    if now != registered_install {
        if is_done(now.as_ref()) || ((install_failed || install_running) && now.is_none()) {
            return Ok(Ended::Installed);
        }
        install_running = install_running && is_running(now.as_ref());
        install_failed = failed_view(now.as_ref());
    }
    loop {
        // Start draining when an update is due.
        if let (Phase::Idle, Some(v)) = (&phase, &target)
            && track.retry.may_try(v, Instant::now())
        {
            tracing::info!(
                "Automatic update: the library runs mokuro-bunko {v}; finishing the running volume(s), then updating"
            );
            drain = Some(PauseState {
                mode: PauseMode::AfterVolume,
                until: None,
                reason: "update".into(),
                since: chrono::Utc::now(),
            });
            apply_pause!();
            let r = report(
                "waiting",
                Some(v),
                Some("finishing the running volume(s) first".into()),
                None,
            );
            track.set(options, r.clone(), Vec::new());
            say_update!(r);
            phase = Phase::Draining(v.clone());
        }
        // Quiet: nothing running, and every event of the finished volumes is out.
        if let Phase::Draining(v) = &phase
            && running.in_flight() == 0
            && waiting.is_empty()
        {
            let v = v.clone();
            tracing::info!("Automatic update: nothing running; installing mokuro-bunko {v}");
            let r = report(
                "installing",
                Some(&v),
                Some("downloading and checking the release".into()),
                None,
            );
            track.set(options, r.clone(), Vec::new());
            say_update!(r);
            let installer = options.installer.clone();
            let version = v.clone();
            let task = tokio::spawn(async move {
                match installer {
                    Some(i) => i.install(version).await,
                    None => Err(InstallFailure::retry("no installer")),
                }
            });
            track.installing = Some((v, AbortOnDrop(task)));
            phase = Phase::Installing;
        }
        let installing = matches!(phase, Phase::Installing);
        tokio::select! {
            result = track.install_over(), if installing => {
                phase = Phase::Idle;
                let (installed, r) = track.install_ended(options, result);
                if let Some(installed) = installed {
                    // Installed: this version goes whatever becomes of the socket.
                    let updated = Ended::Updated(installed);
                    if tells && tell(ws, &Event::UpdateStatus(r), &mut last_sent).await.is_err() {
                        return Ok(updated);
                    }
                    // Let the report reach the library before the socket closes.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    while let Ok(event) = worker.link.events.try_recv() {
                        if !matches!(event, Event::Availability(_)) {
                            let _ = tell(ws, &event, &mut last_sent).await;
                        }
                    }
                    return Ok(updated);
                }
                drain = None;
                apply_pause!();
                say_update!(r);
            }
            alive = changed_opt(owner.as_mut()) => {
                if !alive {
                    owner = None;
                    continue;
                }
                if let Some(rx) = &mut owner {
                    rx.mark_unchanged();
                }
                apply_pause!();
            }
            alive = changed_opt(install.as_mut()) => {
                if !alive {
                    install = None;
                    continue;
                }
                let now = install.as_mut().and_then(|rx| rx.borrow_and_update().clone());
                let running = is_running(now.as_ref());
                // Installed (whether or not the registration said "installing"), or a
                // failure cleared (seen, or skipped over: running straight to none):
                // register again with what this processor runs now.
                if is_done(now.as_ref()) || ((install_failed || install_running) && now.is_none()) {
                    return Ok(Ended::Installed);
                }
                // Its progress; or it failed: available again with what it has.
                if let Some(event) = announced.tell(available(drain.as_ref(), replaced), !running) {
                    tell(ws, &event, &mut last_sent).await?;
                }
                install_running = running;
                install_failed = failed_view(now.as_ref());
            }
            // Another try to start a worker failed: maybe for another reason. (One that
            // started ends the connection; it is available then, not before.)
            true = changed_opt(no_ocr.as_mut()) => {
                let failed = no_ocr.as_mut().is_some_and(|f| f.borrow_and_update().is_some());
                if failed {
                    if let Some(event) = announced.tell(available(drain.as_ref(), replaced), true) {
                        tell(ws, &event, &mut last_sent).await?;
                    }
                    say_connected(options, no_ocr.as_ref());
                }
            }
            _ = options.shutdown.cancelled() => return Ok(Ended::Shutdown),
            // A later worker (after an idle time, or one that grew) runs other engines
            // or devices than this machine registered with.
            Ok(()) = worker.link.changed.changed() => return Ok(Ended::Installed),
            Some(gone) = worker.lost.recv() => {
                // What it said before that is still the library's to hear.
                while let Ok(event) = worker.link.events.try_recv() {
                    if !matches!(event, Event::Availability(_)) {
                        running.event(&event);
                        tell(ws, &event, &mut last_sent).await?;
                    }
                }
                return Ok(gone.into());
            }
            room = worker.link.ops.reserve(), if !waiting.is_empty() => {
                // A host that ended says why through `lost`, or its events end.
                if let (Ok(room), Some(op)) = (room, waiting.pop_front()) {
                    room.send(op);
                }
            }
            event = worker.link.events.recv() => {
                let Some(event) = event else {
                    return Ok(match worker.lost.try_recv() {
                        Ok(gone) => gone.into(),
                        // A stop ended it.
                        Err(_) if options.shutdown.is_cancelled() => Ended::Shutdown,
                        Err(_) => Ended::Lost("this processor's OCR worker is gone".into()),
                    });
                };
                running.event(&event);
                // The availability is said here, whole: the worker's part of it is that it
                // is being replaced, or no longer.
                let event = match event {
                    Event::Availability(a) => {
                        replaced += u64::from(a == worker::host::replaced());
                        announced.tell(available(drain.as_ref(), replaced), true)
                    }
                    event => Some(event),
                };
                if let Some(event) = event {
                    tell(ws, &event, &mut last_sent).await?;
                }
            }
            message = ws.next(), if waiting.len() < OPS_WAITING => match message {
                None => return Ok(Ended::Closed("the library closed the socket".into())),
                Some(Err(e)) => return Ok(Ended::Closed(format!("the socket failed: {e}"))),
                Some(Ok(Message::Close(_))) => return Ok(Ended::Closed("the library closed the socket".into())),
                Some(Ok(Message::Text(text))) => {
                    last_heard = Instant::now();
                    match serde_json::from_str::<Op>(text.as_str()) {
                        Ok(op) => {
                            if options.verbose {
                                tracing::debug!("op {}", text.as_str().chars().take(200).collect::<String>());
                            }
                            let paused = in_force(owner_pause(options.control.as_ref()), drain.as_ref()).is_some();
                            let installing = options.install.as_ref().is_some_and(|rx| is_running(rx.borrow().as_ref()));
                            let refused = (installing && !paused && worker::host::valid_ids(&op))
                                .then(|| refused(&op, INSTALLING))
                                .flatten();
                            match refused {
                                Some(answers) => {
                                    for event in &answers {
                                        tell(ws, event, &mut last_sent).await?;
                                    }
                                }
                                None => {
                                    running.op(&op);
                                    waiting.push_back(op);
                                }
                            }
                        }
                        Err(e) => tracing::warn!("unreadable op from the library ({e}): {}", text.as_str().chars().take(200).collect::<String>()),
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    last_heard = Instant::now();
                    // The pong is queued by the read; send it now.
                    if let Err(e) = ws.flush().await {
                        return Ok(Ended::Closed(format!("the socket failed: {e}")));
                    }
                }
                Some(Ok(_)) => last_heard = Instant::now(),
            },
            _ = tick.tick() => {
                if waiting.len() < OPS_WAITING && last_heard.elapsed() > SOCKET_SILENCE {
                    return Ok(Ended::Closed(format!("the library sent nothing for {}s", SOCKET_SILENCE.as_secs())));
                }
                if last_sent.elapsed() >= KEEPALIVE {
                    tell(ws, &Event::Ping, &mut last_sent).await?;
                }
            }
        }
    }
}

/// The install of an update, given up when the processor stops.
struct AbortOnDrop(tokio::task::JoinHandle<Result<String, InstallFailure>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use bunko_control::{Control, ControlConfig, Role};
    use tokio_tungstenite::tungstenite::protocol::Role as Side;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    use super::*;
    use crate::config::{LibrarySettings, ProcessorSettings, TlsVerify};
    use crate::fake::FakePipeline;
    use crate::worker::wire::{Hello, WORKER_PROTOCOL};

    /// The next event the library hears.
    async fn heard(library: &mut WebSocketStream<tokio::net::TcpStream>) -> Event {
        loop {
            let next = tokio::time::timeout(Duration::from_secs(10), library.next()).await;
            match next.expect("nothing was said").unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
                Message::Ping(_) | Message::Pong(_) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    fn pause_said(reason: Option<&str>) -> Event {
        Event::Availability(Availability {
            paused: reason.is_some(),
            reason: reason.map(str::to_string),
            ..Default::default()
        })
    }

    /// The owner pauses and resumes while the old worker leaves, and the connection hears
    /// of it only once that worker is gone: what the host said of the owner's pause is
    /// read then, with no pause of the owner's and no replacement left, and the last of
    /// the old worker's events still to come. Work is not taken before those are told.
    #[tokio::test]
    async fn work_is_taken_again_only_behind_the_old_workers_last_event() {
        let dir = tempfile::tempdir().unwrap();
        let config = ProcessorConfig {
            library: LibrarySettings {
                url: "http://localhost".into(),
                username: "gpu".into(),
                password: "pw".into(),
                tls_verify: TlsVerify::Yes,
            },
            processor: ProcessorSettings {
                name: "tower".into(),
                public_name: None,
                max_sessions: 1,
                storage: dir.path().to_path_buf(),
                archive_memory_mb: 0,
                worker_memory_mb: None,
                auto_update: false,
            },
            update: Default::default(),
        };
        let mut options = ServeOptions::new(config, Arc::new(FakePipeline::default()));
        let control = Control::new(ControlConfig::new(
            Role::Processor,
            "tower",
            "0.8.0-test",
            dir.path(),
        ));
        options.control = Some(control.clone());

        // The socket, and the worker's host, whose part the test plays.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (ours, theirs) = tokio::join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let plain = MaybeTlsStream::Plain(ours.unwrap());
        let mut ws = WebSocketStream::from_raw_socket(plain, Side::Client, None).await;
        let theirs = theirs.unwrap().0;
        let mut library = WebSocketStream::from_raw_socket(theirs, Side::Server, None).await;
        let (ops, _ops) = mpsc::channel(8);
        let (say, events) = mpsc::channel(8);
        let (_changed, changed) = watch::channel(0);
        let (begun, replacements) = watch::channel(0);
        let (_lost, lost) = mpsc::unbounded_channel();
        let machine = FakePipeline::default().describe();
        let mut worker = Worker {
            link: HostLink {
                ops,
                events,
                hello: Hello {
                    protocol: WORKER_PROTOCOL,
                    version: worker::VERSION.into(),
                    pid: 1,
                    catalog: machine.catalog,
                    host: machine.host,
                    report: serde_json::Value::Null,
                },
                finished: tokio::spawn(async {}),
                changed,
                replacements,
            },
            pause: watch::channel(None).0,
            library: watch::channel(None).0,
            lost,
            install: None,
        };
        let reply = RegisterReply {
            protocol: 3,
            processor_id: "p1".into(),
            socket: String::new(),
            results: String::new(),
            archives: String::new(),
            version: String::new(),
            version_mismatch: None,
            engines: None,
        };
        let mut track = UpdateTrack {
            retry: Retry::with_first(Duration::from_secs(600)),
            report: None,
            installing: None,
        };
        let mut running = Running::default();
        let connection = pump(
            &options,
            &reply,
            &mut ws,
            &mut worker,
            &mut running,
            &mut track,
            None,
            None,
            None,
            None,
        );
        let exit = Event::Exit {
            sid: "s1".into(),
            returncode: Some(0),
            unfinished: Some(Vec::new()),
        };
        let test = async {
            begun.send_replace(1);
            say.send(pause_said(Some(Availability::REPLACING)))
                .await
                .unwrap();
            let replacing = pause_said(Some(Availability::REPLACING));
            assert_eq!(heard(&mut library).await, replacing);
            // All of this before the connection is looked at again (nothing here waits).
            control.pause_mode(PauseMode::AfterVolume, None).unwrap();
            control.resume().unwrap();
            for event in [
                pause_said(Some("user")),
                replacing.clone(),
                exit.clone(),
                Event::Availability(worker::host::replaced()),
            ] {
                say.try_send(event).unwrap();
            }
            assert_eq!(heard(&mut library).await, exit);
            assert_eq!(heard(&mut library).await, pause_said(None));
            // The owner's pause was said before the worker is replaced, so nothing tells
            // the library of that. The owner resumes with the host's word of the pause
            // still to be read: with the old worker at work, or with all of its
            // replacement behind that word. (Each a few times: which of the two is looked
            // at first is chance.)
            for n in 0..16 {
                control.pause_mode(PauseMode::AfterVolume, None).unwrap();
                assert_eq!(heard(&mut library).await, pause_said(Some("user")));
                begun.send_replace(2 + n);
                control.resume().unwrap();
                say.try_send(pause_said(Some("user"))).unwrap();
                let rest = [exit.clone(), Event::Availability(worker::host::replaced())];
                if n % 2 == 0 {
                    assert_eq!(heard(&mut library).await, replacing);
                    for event in rest {
                        say.send(event).await.unwrap();
                    }
                } else {
                    for event in rest {
                        say.try_send(event).unwrap();
                    }
                    assert_eq!(heard(&mut library).await, replacing);
                }
                assert_eq!(heard(&mut library).await, exit);
                assert_eq!(heard(&mut library).await, pause_said(None));
            }
        };
        tokio::select! {
            ended = connection => panic!("the connection ended: {}", ended.is_ok()),
            () = test => {}
        }
    }
}
