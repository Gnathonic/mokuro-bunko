//! The scheduler: the single owner of every piece of OCR scheduling state (0.5.2
//! `OCRWorker`'s ~40 lock-guarded fields), driven one message at a time.
//!
//! [`Scheduler::handle`] is synchronous and deterministic given its clock; the actor
//! (`actor.rs`) runs it on a dedicated OS thread and feeds it messages and a 1 s tick.
//! Blocking side work that would stall it (the library walk, installing a sidecar,
//! reading the library's own copy of an archive) runs on helper threads and comes back
//! as a message; tests run that work inline ([`Exec::Inline`]) so a whole round trip is
//! reproducible under a [`bunko_sched::rate::ManualClock`].
//!
//! Lanes hold no state of their own beyond "which session is open on me": every claim,
//! drain, strike, backoff, collection and cancellation is decided here.

mod availability;
mod bench;
pub mod bench_verify;
mod by_volume;
mod claim;
mod quick;
mod registry;
pub mod run_order;
pub mod search_again;
mod session;
mod settle;
mod status;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use bunko_core::StorageLayout;
use bunko_core::config::UpgradeConfig;
use bunko_core::generations::Generation;
use bunko_db::Database;
use bunko_proto::{Catalog, Event, HostInfo, Op};
use bunko_sched::breaker::{DownloadBreaker, JobReturns, StartBackoff};
use bunko_sched::congestion::CongestionHistory;
use bunko_sched::eft::EftDeadlines;
use bunko_sched::failures::FailureStore;
use bunko_sched::rate::{Clock, FilePriors, RateModel};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::info;

use super::owed::{OwedIndex, OwedVolume, PageSuffixes};
use super::profiles::Profiles;
use super::types::{Job, LibraryFacts, PathLocks};

pub use availability::availability_of;
pub use bench::{
    BENCH_BUDGET_SECONDS, BENCH_PARK_SECONDS, BENCH_SLACK_SECONDS, BenchRequest, BenchState,
    Parked, cpu_label, physical_cores,
};
pub use by_volume::{OWNER_PATIENCE_SECONDS, VolumeOwner};
pub use claim::{SUFFIX_BATCH, catalog_can_run, supported_for};
pub use quick::{QUICK_MEASURE_LIMIT_SECONDS, QuickEnd, QuickState};
pub use registry::{
    FailedLogin, Machine, PublicNames, RegisterInput, RegisterOutcome, SocketRefusal, TransferStats,
};
pub use status::RawStatus;

/// Claims a session holds at once (`SESSION_LOOKAHEAD`).
pub const SESSION_LOOKAHEAD: usize = bunko_proto::MAX_OUTSTANDING_VOLUMES;
/// No event at all from a session for this long: wedged.
pub const SESSION_WEDGE_SECONDS: f64 = bunko_proto::SESSION_WEDGE_SECONDS as f64;
/// Consecutive sessions dying with nothing finished: the row stops on that machine.
pub const SESSION_CRASH_LIMIT: u32 = 2;
/// A processor silent this long is gone (wedge judgement).
pub const SILENCE_SECONDS: f64 = bunko_proto::SILENCE_SECONDS as f64;
/// A closing session that has not said `exit` after this long is killed.
pub const CLOSE_GRACE_SECONDS: f64 = 30.0;
/// `PRECISION_REFUSAL`: a runner that refused the row's forced precision.
pub const PRECISION_REFUSAL: &str = "precision not available here";
/// The release reason of a result whose archive changed under it.
pub const DISCARDED: &str =
    "the archive was replaced or deleted while it was being read, so the result was discarded";

/// How long a remote arrival's judgement may take ([`Scheduler::arrival_judging`])
/// before its volume is answered from what the scheduler knows again (a helper that
/// never answered).
pub const JUDGE_PATIENCE_SECONDS: f64 = 300.0;

/// Live settings (`apply_settings`).
#[derive(Clone, Debug)]
pub struct Settings {
    pub rows: Vec<Generation>,
    pub poll_interval: f64,
    /// This process runs OCR of its own (full build, `ocr.local_processing`).
    pub local_processing: bool,
    pub concurrency: u32,
    pub autobench: bool,
    pub upgrade: UpgradeConfig,
    /// Take work by volume (`ocr.queue_order`, [`bunko_core::Config::queue_order`]):
    /// one lane runs every job of a volume it can, back to back, from one copy of its
    /// archive.
    pub by_volume: bool,
    /// `ocr.preset` as saved: what [`run_order`] reads to decide whether the rows may
    /// run fastest first (a named preset the list still holds) or as configured.
    pub preset: String,
}

/// Where helper-thread work runs.
#[derive(Clone)]
pub enum Exec {
    /// Run it now and queue its answer (tests).
    Inline,
    /// A helper thread per job; the answer goes back on the actor's channel.
    Threads(std::sync::mpsc::Sender<Msg>),
}

/// Everything the scheduler is handed at construction.
#[derive(Clone)]
pub struct SchedDeps {
    pub layout: StorageLayout,
    pub db: Option<Arc<Database>>,
    pub facts: Arc<dyn LibraryFacts>,
    pub locks: PathLocks,
    pub clock: Arc<dyn Clock>,
    pub exec: Exec,
    /// Generation upgrades (census, swap), when configured.
    pub upgrade: Option<Arc<super::upgrade::Upgrade>>,
    /// `mokuro-bunko <version>`.
    pub generator: String,
    pub version: String,
}

/// A reply a query sends back.
pub type Reply<T> = oneshot::Sender<T>;

/// Between two direct replaces of the generation upgrade.
const DIRECT_PACE: Duration = Duration::from_millis(50);

/// A closure run on the scheduler with full access (status reads, admin calls).
pub type Query = Box<dyn FnOnce(&mut Scheduler) + Send>;

/// The scheduler's inbox.
pub enum Msg {
    /// The 1 s timer.
    Tick,
    /// A complete cloud listing is now available.
    LibraryReady,
    /// A full library walk finished (`epoch` guards against a settings change during it).
    Walked {
        epoch: u64,
        index: OwedIndex,
    },
    /// What a running walk has judged so far ([`crate::ocr::owed::walk_in_parts`]).
    WalkedPart {
        epoch: u64,
        part: OwedIndex,
    },
    /// The paced direct-replace job finished ([`crate::ocr::upgrade::Upgrade::run_direct`]).
    DirectUpgraded {
        done: u64,
        failed: u64,
    },
    /// The paced sweep of numbered `_n` sidecars finished ([`crate::ocr::orphans::sweep`]).
    OrphansSwept(crate::ocr::orphans::SweepReport),
    /// A frame from a processor (remote socket or local channel).
    Event {
        pid: String,
        event: Event,
    },
    /// Any frame at all from a remote processor (liveness).
    Seen {
        pid: String,
    },
    /// A remote processor's registration.
    Register {
        input: RegisterInput,
        reply: Reply<RegisterOutcome>,
    },
    /// A remote processor opened its socket.
    SocketOpen {
        pid: String,
        username: String,
        ops: mpsc::UnboundedSender<Op>,
        reply: Reply<Result<(), SocketRefusal>>,
    },
    /// The in-process processor is up.
    LocalUp {
        ops: mpsc::UnboundedSender<Op>,
        catalog: Catalog,
        host: HostInfo,
    },
    /// A processor is gone (socket closed, silent, account revoked, ...): `registry.drop`.
    Drop {
        pid: String,
        reason: String,
    },
    /// Drop every processor of an account (disabled, deleted, re-roled).
    DropAccount {
        username: String,
        reason: String,
    },
    /// A login on a processor path was refused.
    FailedLogin {
        username: String,
        reason: String,
    },
    /// A result upload landed: `<storage>/.processing/<sid>/<claim>/<name>`.
    ResultStored {
        pid: String,
        sid: String,
        claim: String,
        name: String,
        sha256: String,
    },
    /// A sidecar installation finished on a helper thread.
    Collected(Box<super::collect::CollectDone>),
    /// `read_own_copy` finished for a returned claim.
    OwnCopyRead {
        job: Job,
        error: Option<String>,
        then: Box<settle::ReturnContext>,
    },
    ArchiveArrived(PathBuf),
    ArchiveRemoved(PathBuf),
    /// A remote store's arrival, judged on a helper thread (spec §8): what it is owed
    /// when it had the version `stamp`.
    ArrivalJudged {
        rel: String,
        stamp: Option<super::types::Stamp>,
        entry: Option<OwedVolume>,
    },
    /// Page suffixes read on a helper thread for `machine_reads` (spec §8: on a remote
    /// store the actor reads no archive): per volume, its version when read and what
    /// the read gave (`Err`: could not be read now; tried again after the next walk).
    PageSuffixesRead(
        Vec<(
            String,
            Option<super::types::Stamp>,
            Result<PageSuffixes, String>,
        )>,
    ),
    /// A local claim's archive was spooled from a remote store (spec §8, `spooling`).
    Spooled {
        sid: String,
        job: Job,
        result: Result<SpoolHold, String>,
    },
    /// A benchmark's sample was packed on a helper thread: `(pages, volumes)`.
    BenchSample {
        machine: String,
        bid: String,
        result: Result<(i64, i64), String>,
    },
    Apply {
        settings: Box<Settings>,
        reply: Option<Reply<()>>,
    },
    Query(Query),
    Stop,
}

impl Msg {
    pub(crate) fn kind_name(&self) -> &'static str {
        match self {
            Msg::Tick => "Tick",
            Msg::LibraryReady => "LibraryReady",
            Msg::Walked { .. } => "Walked",
            Msg::WalkedPart { .. } => "WalkedPart",
            Msg::DirectUpgraded { .. } => "DirectUpgraded",
            Msg::OrphansSwept(_) => "OrphansSwept",
            Msg::Event { .. } => "Event",
            Msg::Seen { .. } => "Seen",
            Msg::Register { .. } => "Register",
            Msg::SocketOpen { .. } => "SocketOpen",
            Msg::LocalUp { .. } => "LocalUp",
            Msg::Drop { .. } => "Drop",
            Msg::DropAccount { .. } => "DropAccount",
            Msg::FailedLogin { .. } => "FailedLogin",
            Msg::ResultStored { .. } => "ResultStored",
            Msg::Collected(_) => "Collected",
            Msg::OwnCopyRead { .. } => "OwnCopyRead",
            Msg::ArchiveArrived(_) => "ArchiveArrived",
            Msg::ArchiveRemoved(_) => "ArchiveRemoved",
            Msg::ArrivalJudged { .. } => "ArrivalJudged",
            Msg::PageSuffixesRead(_) => "PageSuffixesRead",
            Msg::Spooled { .. } => "Spooled",
            Msg::BenchSample { .. } => "BenchSample",
            Msg::Apply { .. } => "Apply",
            Msg::Query(_) => "Query",
            Msg::Stop => "Stop",
        }
    }
}

impl std::fmt::Debug for Msg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.kind_name())
    }
}

/// One slot that may run a session.
#[derive(Clone, Debug)]
pub struct Lane {
    /// Stable for the life of the process; the cards' `slot`.
    pub id: u64,
    pub pid: String,
    pub session: Option<String>,
    /// The EFT walk left volumes to faster lanes: stay in the scan, retry soon.
    pub waiting_for_faster: bool,
    /// The queue generation at which this lane last found nothing to claim.
    pub idle_at: Option<u64>,
}

/// A job some lane holds.
#[derive(Clone, Debug)]
pub struct Claimed {
    pub lane: u64,
    pub pid: String,
    pub machine: String,
    /// The session it was sent to; a local claim on a remote store names its session
    /// already while its archive is fetched ([`Msg::Spooled`]).
    pub sid: Option<String>,
    pub claim: Option<String>,
    /// `(size, mtime_ns)` at claim / submit: the file the result must match.
    pub stamp: Option<super::types::Stamp>,
    /// Its result is being installed: a disconnect must not take it back.
    pub settling: bool,
    pub row: Generation,
    /// A local claim on a remote store: the spooled archive the runner reads, pinned
    /// until the claim settles or is returned (dropped with the claim).
    pub spool: Option<SpoolHold>,
}

/// A pinned local copy of a remote archive ([`bunko_store::LocalPath`]).
#[derive(Clone)]
pub struct SpoolHold(pub Arc<bunko_store::LocalPath>);

impl SpoolHold {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl std::fmt::Debug for SpoolHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SpoolHold({})", self.path().display())
    }
}

/// Autobench bookkeeping (§14.2).
#[derive(Default, Debug)]
pub struct AutobenchState {
    pub asked: HashSet<(String, String)>,
    /// The pairs whose last automatic benchmark failed or was not kept: asked again
    /// once their backoff has passed ([`AutobenchRetry`]).
    pub failed: HashMap<(String, String), AutobenchRetry>,
    pub inflight: HashSet<(String, String)>,
    pub wanted: Vec<(String, String)>,
    /// The quick first estimates, per pair ([`QuickState`]): in memory only.
    pub quick: HashMap<(String, String), QuickState>,
    /// Volumes each machine (by profile key) finished in this process: one finished
    /// since its estimate, and the full search is asked for.
    pub volumes_done: HashMap<String, u64>,
    /// When each idle machine (by profile key) was last looked at for a refresh
    /// ([`search_again`]), on the monotonic clock.
    pub refresh_checked: HashMap<String, f64>,
    /// The pairs whose refresh was asked for and is not settled yet ([`search_again`]):
    /// the full search is owed for them meanwhile.
    pub refresh: HashSet<(String, String)>,
    /// What each pair's machine was when its automatic benchmark was asked for: its
    /// lanes and processor version. A completed ask counts as asked only while the
    /// machine is still that (a lane change owes a new search, [`search_again`]).
    pub asked_for: HashMap<(String, String), (Option<u64>, String)>,
}

/// The first wait before an automatic benchmark that failed (or whose result was not
/// kept) is asked for again; it doubles with each failure in a row, up to
/// [`AUTOBENCH_RETRY_MAX_SECONDS`].
pub const AUTOBENCH_RETRY_SECONDS: f64 = 600.0;
pub const AUTOBENCH_RETRY_MAX_SECONDS: f64 = 6.0 * 3600.0;

/// A pair's failed automatic benchmarks in a row, and when it may be asked again (the
/// scheduler's monotonic clock).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutobenchRetry {
    pub failures: u32,
    pub not_before: f64,
}

impl AutobenchRetry {
    /// The wait after `failures` in a row: 10 minutes, doubling, at most 6 hours.
    pub fn backoff(failures: u32) -> f64 {
        let doublings = failures.saturating_sub(1).min(16);
        (AUTOBENCH_RETRY_SECONDS * f64::from(1u32 << doublings)).min(AUTOBENCH_RETRY_MAX_SECONDS)
    }
}

/// The cached pending list and the queue generation it was computed at.
pub type PendingCache = Option<(u64, Arc<Vec<Map<String, Value>>>)>;

pub struct Scheduler {
    pub deps: SchedDeps,
    pub settings: Settings,
    /// The order the rows run in and the rates it was decided from ([`run_order`]).
    pub run_order: run_order::RunOrder,
    pub rates: Arc<RateModel>,
    pub profiles: Profiles,
    pub congestion: CongestionHistory,
    pub failure_store: FailureStore,
    pub failures: Map<String, Value>,
    pub owed: OwedIndex,
    pub walk_epoch: u64,
    walk_cancel: CancellationToken,
    pub walking: bool,
    pub waiting_for_library: bool,
    /// The paced direct-replace job is running.
    pub direct_running: bool,
    /// The paced `_n` sweep is running.
    pub orphan_sweeping: bool,
    /// Numbered `_n` sidecars the last sweep left: not provably Bunko's.
    pub orphans_unproven: u64,
    /// Numbered `_n` sidecars the last sweep left because their name is listed in
    /// another spelling, or a case-variant group freezes them.
    pub orphans_left: u64,
    /// Those, with the stat they were judged at: not read again while unchanged.
    pub orphans_seen: Arc<crate::ocr::orphans::Unproven>,
    /// What arrived since the running walk began: it can have missed them.
    arrived_since: HashSet<String>,
    pub last_walk_at: Option<f64>,
    /// Full walks finished (a testing build shows its admin: the interop rig waits for
    /// passes by it).
    pub walks: u64,
    pub machines: IndexMap<String, Machine>,
    pub lanes: Vec<Lane>,
    pub next_lane_id: u64,
    pub sessions: HashMap<String, session::Session>,
    pub claims: HashMap<Job, Claimed>,
    pub attempted: HashSet<Job>,
    pub cancelled: HashSet<Job>,
    pub last_served: HashMap<String, String>,
    pub holds: HashMap<String, u32>,
    pub stopped: HashSet<(String, String)>,
    pub strikes: HashMap<(String, String), u32>,
    pub start_backoff: HashMap<(String, String), StartBackoff>,
    pub breakers: HashMap<String, DownloadBreaker>,
    pub download_returns: HashMap<Job, JobReturns>,
    pub returned_by: HashMap<Job, HashSet<String>>,
    pub eft_deadlines: EftDeadlines<Job>,
    pub left_logged: HashSet<(Job, String)>,
    /// Volumes whose page suffixes `machine_reads` wants read on a helper thread (a
    /// remote store; they are kept on the owed volume, [`OwedVolume::page_suffixes`]),
    /// in the order asked (claim priority), at most [`SUFFIX_BATCH`].
    pub suffixes_wanted: indexmap::IndexSet<String>,
    /// A helper is reading page suffixes ([`Msg::PageSuffixesRead`]).
    pub suffixes_reading: bool,
    /// Volumes whose suffixes could not be read; asked again after the next walk.
    pub suffixes_failed: HashSet<String>,
    /// `(job, machine)` already logged as a volume that machine's release cannot read.
    pub unreadable_logged: HashSet<(Job, String)>,
    pub cards: IndexMap<Job, Map<String, Value>>,
    /// Invalidates the cached pending list (`_queue_generation`).
    pub queue_generation: u64,
    /// The queue page's state version (`QueueStateVersion`).
    pub page_version: u64,
    pub scan_active: bool,
    pub started_at: f64,
    pub last_disconnect: Option<(String, f64)>,
    pub failed_logins: VecDeque<FailedLogin>,
    pub public_names: PublicNames,
    pub claim_seq: u64,
    pub autobench: AutobenchState,
    pub bench: BenchState,
    /// The window every trial a kept benchmark result rests on must span
    /// ([`bunko_sched::bench::BENCH_MIN_WINDOW_SECONDS`]); tests that run a real
    /// processor on short windows lower it.
    pub bench_min_window: f64,
    pub internal: VecDeque<Msg>,
    pub stopping: bool,
    pub pending_cache: PendingCache,
    /// Uploaded results waiting for their `volume_done`: `(sid, claim)` → (path, sha256).
    pub results: HashMap<(String, String), (PathBuf, String)>,
    /// Ended sessions per processor, for late events: sid → when.
    pub ended_sessions: HashMap<String, f64>,
    pub hold_logged: bool,
    /// The disk that holds the storage folder is full ([`crate::full_disk`]).
    pub disk_full: Arc<std::sync::atomic::AtomicBool>,
    /// The last [`Scheduler::storage_hold`] the tick saw (logged on change).
    pub storage_held: Option<&'static str>,
    /// The last [`Scheduler::upgrade_hold`] the tick saw: why upgrade jobs wait while
    /// the rest of the queue runs (logged when it begins and ends).
    pub upgrade_held: Option<String>,
    /// This server's own OCR has come up at least once (`LocalUp`).
    pub local_was_up: bool,
    /// An automatic update is waiting for a quiet moment: no machine gets a new claim
    /// (`held` is true everywhere); what is in flight finishes.
    pub update_drain: bool,
    pub last_poll_tick: f64,
    /// When the per-scan state (attempted, strikes, stopped rows...) was last reset.
    pub scan_reset_at: f64,
    /// By volume: the machines (lanes) running each volume ([`by_volume`]), in order:
    /// the one that started it (its owner), then each that took a job no earlier one
    /// can run.
    pub volume_owners: HashMap<Arc<str>, Vec<VolumeOwner>>,
    /// By volume: volumes a job of which was claimed and that are still owed; they go
    /// before volumes nobody started once their owner lets them go.
    pub volumes_started: HashSet<Arc<str>>,
    /// Remote arrivals being judged on a helper thread: rel → (how many, when the
    /// last was sent). Until the judgement is in, the volume's manifest is busy.
    pub judging: HashMap<String, (u32, f64)>,
    /// Arrivals taken into the owed index (or judged) since the actor last took this
    /// list: the actor's owed board, built after it took them, knows them.
    pub settled_arrivals: Vec<String>,
    /// Volumes whose last owed job ended lately (finished, or found done at claim),
    /// with when (the wall clock), oldest first: the queue file v2 names them `done`
    /// even when no series file ever showed them (`series_queue_snapshot`). At most
    /// [`RECENT_FINISHED_MAX`], none older than a day.
    pub recent_finished: IndexMap<String, f64>,
    /// Sessions of this server's own OCR that were dropped while its processor may still
    /// write into their `.processing/<sid>` (a runner winding down, a result it finished
    /// as it was stopped): swept once it has wound down
    /// ([`Scheduler::sweep_local_scratch`]).
    pub local_scratch: HashSet<String>,
}

/// How many lately finished volumes the scheduler keeps ([`Scheduler::recent_finished`]).
pub const RECENT_FINISHED_MAX: usize = 4096;

/// How long an ended session is remembered for its late events
/// ([`Scheduler::ended_sessions`]), in seconds. A processor's late `volume_done` or
/// result upload comes within seconds of the end; an hour is plenty.
pub const ENDED_SESSIONS_KEEP: f64 = 3600.0;
/// At most this many ended sessions are remembered, the newest kept.
pub const ENDED_SESSIONS_MAX: usize = 4096;

impl Scheduler {
    pub fn new(deps: SchedDeps, settings: Settings) -> Scheduler {
        let storage = deps.layout.base.clone();
        let priors = Arc::new(FilePriors::new(
            Some(&storage),
            bunko_sched::rate::CACHE_TTL_SECONDS,
            deps.clock.clone(),
        ));
        let rates = Arc::new(RateModel::new(
            deps.clock.clone(),
            priors,
            bunko_sched::rate::SESSION_ALPHA,
        ));
        let failure_store = FailureStore::new(&storage);
        let failures = failure_store.load();
        let started_at = deps.clock.time();
        let mut s = Scheduler {
            run_order: run_order::RunOrder::default(),
            profiles: Profiles::new(&storage),
            congestion: CongestionHistory::new(&storage),
            failure_store,
            failures,
            rates,
            settings,
            owed: OwedIndex::default(),
            walk_epoch: 0,
            walk_cancel: CancellationToken::new(),
            walking: false,
            waiting_for_library: false,
            direct_running: false,
            orphan_sweeping: false,
            orphans_unproven: 0,
            orphans_left: 0,
            orphans_seen: Arc::default(),
            arrived_since: HashSet::new(),
            last_walk_at: None,
            walks: 0,
            machines: IndexMap::new(),
            lanes: Vec::new(),
            next_lane_id: 0,
            sessions: HashMap::new(),
            claims: HashMap::new(),
            attempted: HashSet::new(),
            cancelled: HashSet::new(),
            last_served: HashMap::new(),
            holds: HashMap::new(),
            stopped: HashSet::new(),
            strikes: HashMap::new(),
            start_backoff: HashMap::new(),
            breakers: HashMap::new(),
            download_returns: HashMap::new(),
            returned_by: HashMap::new(),
            eft_deadlines: EftDeadlines::new(),
            left_logged: HashSet::new(),
            suffixes_wanted: indexmap::IndexSet::new(),
            suffixes_reading: false,
            suffixes_failed: HashSet::new(),
            unreadable_logged: HashSet::new(),
            cards: IndexMap::new(),
            queue_generation: 0,
            page_version: 1,
            scan_active: false,
            started_at,
            last_disconnect: None,
            failed_logins: VecDeque::new(),
            public_names: PublicNames::default(),
            claim_seq: 0,
            autobench: AutobenchState::default(),
            bench: BenchState::default(),
            bench_min_window: bunko_sched::bench::BENCH_MIN_WINDOW_SECONDS,
            internal: VecDeque::new(),
            stopping: false,
            pending_cache: None,
            results: HashMap::new(),
            ended_sessions: HashMap::new(),
            hold_logged: false,
            disk_full: Arc::default(),
            storage_held: None,
            upgrade_held: None,
            local_was_up: false,
            update_drain: false,
            last_poll_tick: f64::NEG_INFINITY,
            scan_reset_at: f64::NEG_INFINITY,
            volume_owners: HashMap::new(),
            volumes_started: HashSet::new(),
            judging: HashMap::new(),
            settled_arrivals: Vec::new(),
            recent_finished: IndexMap::new(),
            local_scratch: HashSet::new(),
            deps,
        };
        s.settle_run_order();
        s
    }

    // --- clocks and small helpers ----------------------------------------------------------

    pub fn now(&self) -> f64 {
        self.deps.clock.time()
    }

    pub fn mono(&self) -> f64 {
        self.deps.clock.monotonic()
    }

    pub fn library(&self) -> PathBuf {
        self.deps.layout.library()
    }

    /// The library is a remote store (spec §8): the actor never reads archive or
    /// sidecar bytes inline, and local runners read a spooled copy.
    pub fn remote_library(&self) -> bool {
        bunko_store::store_for(&self.library()).is_some_and(|s| s.caps().remote)
    }

    pub fn storage(&self) -> PathBuf {
        self.deps.layout.base.clone()
    }

    pub fn rates(&self) -> &Arc<RateModel> {
        &self.rates
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The live, enabled row with this id.
    pub fn row(&self, id: &str) -> Option<&Generation> {
        bunko_core::generations::enabled_generations(&self.settings.rows).find(|r| r.id == id)
    }

    pub fn enabled_rows(&self) -> Vec<Generation> {
        bunko_core::generations::enabled_generations(&self.settings.rows)
            .cloned()
            .collect()
    }

    pub fn primary(&self) -> Option<&Generation> {
        bunko_core::generations::primary_generation(&self.settings.rows)
    }

    pub fn bump(&mut self) {
        self.queue_generation += 1;
        self.pending_cache = None;
    }

    pub fn bump_page(&mut self) {
        self.page_version += 1;
    }

    pub fn page_version(&self) -> u64 {
        self.page_version
    }

    /// One scheduler line in the server log. Lines quote processors' own words (reasons,
    /// names), so control characters are escaped: a reason holding a newline must not
    /// forge a second log line.
    pub fn log(&self, line: impl AsRef<str>) {
        info!("{}", log_safe(line.as_ref()));
    }

    pub fn run_background(&mut self, job: Box<dyn FnOnce() -> Msg + Send>) {
        match &self.deps.exec {
            Exec::Inline => {
                let msg = job();
                self.internal.push_back(msg);
            }
            Exec::Threads(tx) => {
                let tx = tx.clone();
                let spawned =
                    std::thread::Builder::new()
                        .name("ocr-helper".into())
                        .spawn(move || {
                            let msg = job();
                            let _ = tx.send(msg);
                        });
                if let Err(e) = spawned {
                    tracing::error!("could not start an OCR helper thread: {e}");
                }
            }
        }
    }

    // --- the message loop ----------------------------------------------------------------

    /// Process one message, everything it caused, then fill whatever lanes can work.
    pub fn handle(&mut self, msg: Msg) {
        self.dispatch(msg);
        loop {
            while let Some(next) = self.internal.pop_front() {
                self.dispatch(next);
            }
            // One decision per message, before any lane takes work.
            self.settle_run_order();
            self.pump();
            if self.internal.is_empty() {
                break;
            }
        }
        self.publish_busy();
    }

    /// What the case merge must wait for (spec §5.9 "When"): the claims in flight (a
    /// claim holds its spooled archive, and an upgrade swap settles inside it).
    fn publish_busy(&self) {
        if !self.remote_library() {
            return;
        }
        let library = self.library();
        let claims = self.claims.keys().map(|j| j.path(&library)).collect();
        super::busy::set_claims(&library, claims);
    }

    fn dispatch(&mut self, msg: Msg) {
        match msg {
            Msg::Tick => self.tick(),
            Msg::LibraryReady => {
                if self.waiting_for_library && !self.stopping {
                    self.waiting_for_library = false;
                    self.bump_page();
                    self.start_walk();
                }
            }
            Msg::Walked { epoch, index } => self.walked(epoch, index),
            Msg::WalkedPart { epoch, part } => self.walked_part(epoch, part),
            Msg::DirectUpgraded { done, failed } => self.direct_upgraded(done, failed),
            Msg::OrphansSwept(report) => self.orphans_swept(report),
            Msg::Event { pid, event } => self.on_event(&pid, event),
            Msg::Seen { pid } => self.seen(&pid),
            Msg::Register { input, reply } => {
                let outcome = self.register(input);
                let _ = reply.send(outcome);
            }
            Msg::SocketOpen {
                pid,
                username,
                ops,
                reply,
            } => {
                let outcome = self.socket_open(&pid, &username, ops);
                let _ = reply.send(outcome);
            }
            Msg::LocalUp { ops, catalog, host } => self.local_up(ops, catalog, host),
            Msg::Drop { pid, reason } => self.drop_processor(&pid, &reason),
            Msg::DropAccount { username, reason } => self.drop_account(&username, &reason),
            Msg::FailedLogin { username, reason } => self.record_failed_login(&username, &reason),
            Msg::ResultStored {
                pid,
                sid,
                claim,
                name,
                sha256,
            } => self.result_stored(&pid, &sid, &claim, &name, sha256),
            Msg::Collected(done) => self.collected(*done),
            Msg::OwnCopyRead { job, error, then } => self.own_copy_read(job, error, *then),
            Msg::ArchiveArrived(path) => self.archive_arrived(&path),
            Msg::ArchiveRemoved(path) => self.archive_removed(&path),
            Msg::ArrivalJudged { rel, stamp, entry } => self.arrival_judged(rel, stamp, entry),
            Msg::PageSuffixesRead(read) => self.page_suffixes_read(read),
            Msg::Spooled { sid, job, result } => self.spooled(&sid, &job, result),
            Msg::BenchSample {
                machine,
                bid,
                result,
            } => self.bench_sample_built(&machine, &bid, result),
            Msg::Apply { settings, reply } => {
                self.apply_settings(*settings);
                if let Some(r) = reply {
                    let _ = r.send(());
                }
            }
            Msg::Query(f) => f(self),
            Msg::Stop => self.stop(),
        }
    }

    // --- scans --------------------------------------------------------------------------

    /// The 1 s timer: wedges, closing sessions, throttled top-ups, EFT waits, the poll.
    pub fn tick(&mut self) {
        if self.stopping {
            return;
        }
        self.check_sessions();
        self.prune_ended_sessions();
        self.check_storage_hold();
        self.check_upgrade_hold();
        self.note_ocr_activity();
        let now = self.mono();
        if now - self.last_poll_tick >= self.settings.poll_interval {
            self.last_poll_tick = now;
            self.start_walk();
            self.bench_tick();
        }
        // A waiting lane retries every tick: its left volume's deadline may have passed.
        for lane in &mut self.lanes {
            if lane.waiting_for_faster {
                lane.idle_at = None;
            }
        }
    }

    /// Forget ended sessions older than [`ENDED_SESSIONS_KEEP`], then the oldest past
    /// [`ENDED_SESSIONS_MAX`]: each end inserts one, and nothing else ever removed them.
    fn prune_ended_sessions(&mut self) {
        let cutoff = self.now() - ENDED_SESSIONS_KEEP;
        self.ended_sessions.retain(|_, at| *at >= cutoff);
        let over = self.ended_sessions.len().saturating_sub(ENDED_SESSIONS_MAX);
        if over == 0 {
            return;
        }
        let mut ages: Vec<(f64, String)> = self
            .ended_sessions
            .iter()
            .map(|(sid, at)| (*at, sid.clone()))
            .collect();
        ages.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (_, sid) in ages.into_iter().take(over) {
            self.ended_sessions.remove(&sid);
        }
    }

    /// OCR is running (§5.3 poll cadence): a claim is in flight on the library, so a
    /// cloud library's change feed polls at its active interval until five minutes
    /// after the last one ends. Waiting jobs alone do not count: a job a lane can run
    /// is claimed within a tick, and one that cannot run (no processor, a paused or
    /// held queue, a missing backend) never is, so a held queue never keeps the feed
    /// polling fast.
    fn note_ocr_activity(&self) {
        if !self.cards.is_empty() {
            bunko_store::note_activity(&self.library(), bunko_store::Activity::Ocr);
        }
    }

    /// A remote store's hold began or ended: log it once; on release, let every lane
    /// look for work again.
    fn check_storage_hold(&mut self) {
        let now = self.storage_hold();
        if now == self.storage_held {
            return;
        }
        let was = std::mem::replace(&mut self.storage_held, now);
        match now {
            Some(reason) => self.log(format!(
                "OCR holds new work: {} ({reason})",
                match reason {
                    "storage-outbox-full" =>
                        "too many results are still waiting to be uploaded to the library storage",
                    "storage-disk-low" => "the server's disk is short of free space",
                    "storage-not-writable" =>
                        "the library storage does not take this Bunko's writes",
                    _ => "the library storage is unavailable",
                }
            )),
            None => {
                self.log(format!(
                    "OCR takes new work again (the library storage is back from {})",
                    was.unwrap_or("a hold")
                ));
                for lane in &mut self.lanes {
                    lane.idle_at = None;
                }
                self.maybe_start_scan();
            }
        }
        self.bump();
        self.bump_page();
    }

    /// The upgrade hold began, changed (the time left) or ended: the queue page says
    /// why upgrade jobs wait; the log has a line when it begins and ends; on release
    /// every lane looks for work again (the upgrades run now).
    fn check_upgrade_hold(&mut self) {
        let now = self.upgrade_hold();
        if now == self.upgrade_held {
            return;
        }
        let was = std::mem::replace(&mut self.upgrade_held, now.clone());
        match (&was, &now) {
            (None, Some(reason)) => self.log(format!("OCR holds upgrade jobs: {reason}")),
            (Some(_), None) => {
                self.log("OCR runs upgrade jobs again (this Bunko holds the library now)");
                for lane in &mut self.lanes {
                    lane.idle_at = None;
                }
                self.maybe_start_scan();
                self.maybe_start_direct();
            }
            _ => {
                // Only the time left changed (each second in the last minute): the
                // queue page says so; the lanes have no new work to look for.
                self.pending_cache = None;
                self.bump_page();
                return;
            }
        }
        self.bump();
        self.bump_page();
    }

    /// Start a full walk on a helper thread (single-flight).
    pub fn start_walk(&mut self) {
        if self.waiting_for_library || self.walking {
            return;
        }
        self.walking = true;
        self.arrived_since.clear();
        self.owed.checked = 0;
        self.owed.total = 0;
        self.walk_cancel = CancellationToken::new();
        let cancel = self.walk_cancel.clone();
        let epoch = self.walk_epoch;
        let library = self.library();
        let rows = self.settings.rows.clone();
        let facts = self.deps.facts.clone();
        let probe = self.upgrade_probe();
        let known: super::owed::KnownPages = self
            .owed
            .volumes
            .iter()
            .map(|(rel, v)| (rel.clone(), (v.size, v.mtime_ns, v.pages)))
            .collect();
        // On helper threads the walk hands over its parts as it goes; inline (tests)
        // it answers once.
        let parts = match &self.deps.exec {
            Exec::Threads(tx) => Some(tx.clone()),
            Exec::Inline => None,
        };
        // After the walk, the facts of sidecars that are gone or changed go (now and then,
        // and only from a settled index: an unsettled one may not list them yet).
        let prune = self.deps.upgrade.clone().filter(|_| self.store_settled());
        self.run_background(Box::new(move || {
            let index = super::owed::walk_with_progress(
                &library,
                &rows,
                facts.as_ref(),
                probe
                    .as_deref()
                    .map(|p| p as &dyn super::owed::UpgradeProbe),
                &known,
                super::owed::WalkProgress {
                    every: super::owed::WALK_PART_EVERY,
                    cancel: cancel.clone(),
                    part: &mut |part| {
                        if let Some(tx) = &parts {
                            let _ = tx.send(Msg::WalkedPart { epoch, part });
                        }
                    },
                },
            );
            if !cancel.is_cancelled()
                && let Some(up) = prune
            {
                up.sidecar_facts()
                    .prune_every(super::sidecar_facts::PRUNE_EVERY);
            }
            Msg::Walked { epoch, index }
        }));
    }

    /// A part of the running walk: its volumes join the queue at once (the walk's end
    /// replaces the whole index as before). A large cloud library's first walk takes
    /// many minutes of provider reads; OCR starts on what is judged meanwhile instead of
    /// waiting for all of it.
    fn walked_part(&mut self, epoch: u64, part: OwedIndex) {
        if !self.walking || epoch != self.walk_epoch {
            return;
        }
        let work = !part.volumes.is_empty();
        self.owed.checked = part.checked;
        self.owed.total = part.total;
        if !work {
            if self.walks == 0 {
                self.bump_page();
            }
            return;
        }
        for (rel, mut v) in part.volumes {
            if self.arrived_since.contains(&rel) {
                continue;
            }
            if let Some(old) = self.owed.volumes.get(&rel)
                && let Some((stamp, read)) = &old.page_suffixes
                && *stamp == (v.size, v.mtime_ns)
            {
                v.page_suffixes = Some((*stamp, read.clone()));
            }
            self.owed.volumes.insert(rel, v);
        }
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
        self.bump();
        self.bump_page();
        self.maybe_start_scan();
    }

    fn walked(&mut self, epoch: u64, index: OwedIndex) {
        self.walking = false;
        if epoch != self.walk_epoch {
            // A cancelled walk is partial. Only the new settings can publish it.
            self.start_walk();
            return;
        }
        let mut index = index;
        // Page suffixes already read stay with their volume while its version does.
        for (rel, v) in &mut index.volumes {
            if let Some(old) = self.owed.volumes.get(rel)
                && let Some((stamp, read)) = &old.page_suffixes
                && *stamp == (v.size, v.mtime_ns)
            {
                v.page_suffixes = Some((*stamp, read.clone()));
            }
        }
        for rel in std::mem::take(&mut self.arrived_since) {
            match self.owed.volumes.remove(&rel) {
                Some(v) => index.volumes.insert(rel, v),
                None => index.volumes.remove(&rel),
            };
        }
        self.owed = index;
        let owed = &self.owed.volumes;
        self.volumes_started.retain(|rel| owed.contains_key(&**rel));
        self.suffixes_failed.clear();
        self.last_walk_at = Some(self.mono());
        self.walks += 1;
        self.bump();
        self.bump_page();
        self.maybe_start_scan();
        self.maybe_start_direct();
        self.maybe_start_orphan_sweep();
    }

    /// Sweep the numbered `_n` sidecars the walk found ([`crate::ocr::orphans`]), on a
    /// helper thread and paced like the direct replaces. Upgrades on or off: no 0.8
    /// collector writes one, and a reader never matches one. On a remote store only
    /// while its index is settled ([`index_settled`]).
    fn maybe_start_orphan_sweep(&mut self) {
        if self.orphan_sweeping || self.stopping || !self.store_settled() {
            return;
        }
        if self.owed.orphans.is_empty() {
            if std::mem::take(&mut self.orphans_unproven) > 0 {
                self.bump();
            }
            return;
        }
        self.orphan_sweeping = true;
        let (library, db, locks) = (
            self.library(),
            self.deps.db.clone(),
            self.deps.locks.clone(),
        );
        let orphans = self.owed.orphans.clone();
        let seen = self.orphans_seen.clone();
        let pace = match self.deps.exec {
            Exec::Inline => Duration::ZERO,
            Exec::Threads(_) => DIRECT_PACE,
        };
        self.run_background(Box::new(move || {
            Msg::OrphansSwept(crate::ocr::orphans::sweep_with(
                &library,
                db.as_deref(),
                &locks,
                &orphans,
                pace,
                &seen,
            ))
        }));
    }

    /// The library's store is local, or a remote one whose index is settled.
    fn store_settled(&self) -> bool {
        match bunko_store::store_for(&self.library()) {
            Some(store) => index_settled(store.caps().remote, &store.health()),
            None => true,
        }
    }

    fn orphans_swept(&mut self, report: crate::ocr::orphans::SweepReport) {
        self.orphan_sweeping = false;
        if report.moved + report.removed > 0 {
            self.log(format!(
                "Swept {} numbered OCR file(s) an older Bunko wrote: {} renamed to the name readers match, {} removed as a second copy",
                report.moved + report.removed,
                report.moved,
                report.removed
            ));
        }
        // Said once per change: the sweep runs after every walk while one is left.
        if report.unproven > 0 && report.unproven != self.orphans_unproven {
            self.log(format!(
                "Left {} numbered OCR file(s) (<volume>_<n>.mokuro) in place: nothing proves Bunko wrote them",
                report.unproven
            ));
        }
        self.orphans_unproven = report.unproven;
        if report.left > 0 && report.left != self.orphans_left {
            self.log(format!(
                "Left {} numbered OCR file(s) (<volume>_<n>.mokuro) in place: their name is listed in another spelling, or a case-variant group holds them (run doctor)",
                report.left
            ));
        }
        self.orphans_left = report.left;
        self.bump();
    }

    /// Swap in the layers the walk's census found ready, on a helper thread and paced, so
    /// the library changes they cause arrive as a steady trickle rather than a burst.
    fn maybe_start_direct(&mut self) {
        if self.direct_running || self.stopping {
            return;
        }
        let Some(up) = self.upgrade_probe() else {
            return;
        };
        // A swap is a Sync write: it waits until this Bunko holds the library.
        if self.upgrade_hold().is_some() {
            return;
        }
        let volumes = up.ready_volumes();
        if volumes.is_empty() {
            return;
        }
        self.direct_running = true;
        let library = self.library();
        super::busy::set_direct(&library, volumes.iter().map(|v| library.join(v)).collect());
        self.log(format!(
            "Upgrading {} volume(s) from layers already on disk (no OCR needed), one at a time",
            volumes.len()
        ));
        let pace = match self.deps.exec {
            Exec::Inline => Duration::ZERO,
            Exec::Threads(_) => DIRECT_PACE,
        };
        self.run_background(Box::new(move || {
            let (done, failed) = up.run_direct(volumes, pace);
            Msg::DirectUpgraded { done, failed }
        }));
    }

    fn direct_upgraded(&mut self, done: u64, failed: u64) {
        self.direct_running = false;
        super::busy::set_direct(&self.library(), Default::default());
        let tail = if failed > 0 {
            format!(", {failed} failed (retried after the next walk)")
        } else {
            String::new()
        };
        self.log(format!(
            "Upgraded {done} volume(s) from layers already on disk{tail}"
        ));
        self.bump();
        self.bump_page();
    }

    /// The OCR loop's "scan": unless every machine is held or nothing can run.
    pub fn maybe_start_scan(&mut self) {
        if self.waiting_for_library || self.scan_active || self.stopping {
            return;
        }
        if self.processing_hold().is_some() {
            if !self.hold_logged
                && let Some(line) = self.hold_notice()
            {
                self.hold_logged = true;
                self.log(line);
            }
            return;
        }
        self.hold_logged = false;
        if self.machines_held(true) {
            return;
        }
        self.start_scan();
    }

    /// A new scan. Its per-scan state (rows stopped on a machine, strikes, autobench
    /// asks) is reset once per poll interval: a processor connecting or an upload
    /// arriving between polls starts work at once without forgiving a row that just
    /// struck out twice (0.5.2 reset it only on its poll-paced scans).
    fn start_scan(&mut self) {
        self.prune_failures();
        self.attempted.clear();
        self.returned_by.clear();
        let now = self.mono();
        if now - self.scan_reset_at >= self.settings.poll_interval {
            self.scan_reset_at = now;
            self.left_logged.clear();
            self.unreadable_logged.clear();
            self.stopped.clear();
            self.strikes.clear();
            self.autobench.asked.clear();
            self.autobench.asked_for.clear();
        }
        self.bump();
        // The scan is said in the order it runs in: decided now if anything moved it.
        self.settle_run_order();
        let jobs = self.candidates(&HashSet::new(), true);
        if !jobs.is_empty() {
            let volumes: HashSet<&str> = jobs.iter().map(|j| &*j.rel).collect();
            let order: Vec<String> = self.run_rows().iter().map(|r| r.name.clone()).collect();
            let how = if self.settings.by_volume {
                "volume by volume, each through its generations in run order"
            } else {
                "generations in run order"
            };
            self.log(format!(
                "Found {} missing OCR sidecar(s) across {} CBZ file(s) ({how}: {}; each generation's upgrades after its missing files; within each, series take turns)",
                jobs.len(),
                volumes.len(),
                order.join(", ")
            ));
        }
        self.scan_active = true;
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
    }

    /// The scan is over when nothing is in flight, no lane waits for a faster one, no
    /// autobench is pending, no machine is held, and every lane found nothing.
    fn maybe_end_scan(&mut self) {
        if !self.scan_active {
            return;
        }
        if !self.claims.is_empty() || !self.autobench.inflight.is_empty() {
            return;
        }
        // A volume waits for its page suffixes: the lanes look again when they come.
        if self.suffixes_reading || !self.suffixes_wanted.is_empty() {
            return;
        }
        if self.holds.values().any(|n| *n > 0) {
            return;
        }
        let g = self.queue_generation;
        if self
            .lanes
            .iter()
            .any(|l| l.waiting_for_faster || l.session.is_some() || l.idle_at != Some(g))
        {
            return;
        }
        self.scan_active = false;
        self.attempted.clear();
        self.returned_by.clear();
        self.bump();
    }

    /// Fill every lane that can work, top up open sessions.
    pub fn pump(&mut self) {
        if self.stopping {
            return;
        }
        self.prune_volume_owners();
        // A machine's first volume since its quick estimate makes its full search due:
        // asked for before its lanes are topped up, so it waits for what is out and no
        // new work starts meanwhile (the idle trigger is looked at again below).
        self.quick_follow_up();
        self.drain_autobench_requests();
        self.bench_start_waiting();
        let lane_ids: Vec<u64> = self.lanes.iter().map(|l| l.id).collect();
        for id in lane_ids {
            let Some(lane) = self.lanes.iter().find(|l| l.id == id).cloned() else {
                continue;
            };
            if let Some(sid) = &lane.session {
                self.top_up(sid.clone());
                continue;
            }
            if !self.scan_active || lane.idle_at == Some(self.queue_generation) {
                continue;
            }
            let (job, _) = self.claim(id, None);
            match job {
                Some(job) => {
                    self.open_session(id, job);
                    // Fill the lookahead at once, as the session loop does.
                    if let Some(sid) = self
                        .lanes
                        .iter()
                        .find(|l| l.id == id)
                        .and_then(|l| l.session.clone())
                    {
                        self.top_up(sid);
                    }
                }
                None => {
                    let g = self.queue_generation;
                    if let Some(l) = self.lanes.iter_mut().find(|l| l.id == id) {
                        l.idle_at = Some(g);
                    }
                }
            }
        }
        self.quick_follow_up();
        self.drain_autobench_requests();
        // Last: a refresh only asks for an idle machine with nothing else owed.
        self.refresh_follow_up();
        self.start_suffix_reads();
        self.maybe_end_scan();
    }

    fn stop(&mut self) {
        self.stopping = true;
        self.walk_cancel.cancel();
        self.forget_volume_owners();
        // Everything in flight goes back untouched: a shutdown is nobody's failure.
        let sids: Vec<String> = self.sessions.keys().cloned().collect();
        for sid in sids {
            self.kill_session(&sid, None);
        }
        let pids: Vec<String> = self.machines.keys().cloned().collect();
        for pid in pids {
            self.drop_processor(&pid, "the server is stopping");
        }
        // Runs parked by processors that dropped off earlier: none returns to this
        // process.
        self.bench_unpark_all();
    }

    /// Restart-free reconfiguration (`OCRWorker.apply_settings`).
    pub fn apply_settings(&mut self, settings: Settings) {
        let local_changed = self.settings.local_processing != settings.local_processing;
        let by_volume_now = settings.by_volume && !self.settings.by_volume;
        if !settings.by_volume {
            // Claims in flight finish; nothing stays tied to a machine.
            self.forget_volume_owners();
        }
        self.settings = settings;
        if local_changed && !self.settings.local_processing {
            // This server's OCR stops now, not after what it holds (its session would
            // never drain): what it runs goes back to the queue.
            self.local_off("local processing was turned off");
        }
        if by_volume_now {
            self.hold_volumes_in_flight();
        }
        self.autobench.asked.clear();
        self.autobench.asked_for.clear();
        self.autobench.failed.clear();
        self.quick_settings_changed();
        self.decide_run_order_afresh();
        self.settle_run_order();
        self.bump();
        self.bump_page();
        // Cancel what a removed / disabled / recipe-changed row is running.
        let mut to_kill: Vec<(String, String)> = Vec::new();
        for (sid, s) in &self.sessions {
            if let Some(reason) = cancel_reason(&s.row, &self.settings.rows) {
                to_kill.push((sid.clone(), reason));
            }
        }
        for (sid, reason) in to_kill {
            let jobs: Vec<Job> = self
                .sessions
                .get(&sid)
                .map(|s| s.jobs.values().map(|j| j.job.clone()).collect())
                .unwrap_or_default();
            for j in jobs {
                self.cancelled.insert(j);
            }
            if let Some(s) = self.sessions.get(&sid) {
                self.log(format!("Stopping the {} session: {reason}", s.row.name));
            }
            self.kill_session(&sid, None);
        }
        let ids: Vec<String> = self.settings.rows.iter().map(|r| r.id.clone()).collect();
        if let Err(e) = self.congestion.prune(&ids) {
            tracing::warn!("could not prune the congestion history: {e}");
        }
        self.walk_epoch += 1;
        self.walk_cancel.cancel();
        self.prune_failures();
        self.start_walk();
        let order: Vec<String> = self.run_rows().iter().map(|r| r.name.clone()).collect();
        self.log(format!(
            "OCR settings applied (work taken {}; generations, in run order: {})",
            if self.settings.by_volume {
                "by volume"
            } else {
                "by generation"
            },
            order.join(", ")
        ));
        if local_changed {
            self.rebuild_lanes();
        }
    }

    /// `_prune_failure_records`. A record's archive is looked for through the store (an
    /// index read on a cloud library, whose root never exists on disk), in any letter
    /// case: a series or volume a record names in another case is the one the library
    /// lists, so its record stays on every host alike.
    pub fn prune_failures(&mut self) {
        let names: Vec<String> = self.settings.rows.iter().map(|r| r.name.clone()).collect();
        let library = self.library();
        let listed = AnyCase::default();
        let before = self.failures.len();
        let kept: Map<String, Value> = std::mem::take(&mut self.failures)
            .into_iter()
            .filter(|(_, v)| {
                v.as_object().is_some_and(|r| {
                    bunko_sched::failures::keep_record(r, &names, |s, v| {
                        bunko_sched::failures::archive_exists_with(&library, s, v, |p| {
                            bunko_store::fs::is_file(listed.spelled(&library, p))
                        })
                    })
                })
            })
            .collect();
        self.failures = kept;
        if self.failures.len() != before {
            self.save_failures();
        }
    }

    pub fn save_failures(&mut self) {
        if let Err(e) = self.failure_store.save(&self.failures) {
            tracing::error!("could not save the OCR failure records: {e}");
        }
        self.bump_page();
    }
}

/// Paths under a library in the spelling its folders list, each component in any
/// letter case (the byte-smallest or the store's case winner of several, as a request
/// reaches it). Each folder is listed once.
#[derive(Default)]
struct AnyCase(std::cell::RefCell<HashMap<PathBuf, Option<Vec<String>>>>);

impl AnyCase {
    /// `p` (under `library`) as listed; a component nothing folds like, or under a
    /// folder that cannot be listed, keeps its spelling.
    fn spelled(&self, library: &Path, p: &Path) -> PathBuf {
        let Ok(rel) = p.strip_prefix(library) else {
            return p.to_path_buf();
        };
        let mut at = library.to_path_buf();
        for part in rel.components() {
            let name = part.as_os_str().to_string_lossy();
            let listed = self.listed(&at, &name);
            at.push(listed.as_deref().unwrap_or(&name));
        }
        at
    }

    fn listed(&self, dir: &Path, name: &str) -> Option<String> {
        let mut cache = self.0.borrow_mut();
        let names = cache
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                bunko_library::fsutil::list_dir(dir)
                    .ok()
                    .map(|entries| entries.into_iter().map(|(n, _)| n).collect())
            })
            .as_ref()?;
        let folded = bunko_core::sidecar_names::fold(name);
        let variants: Vec<String> = names
            .iter()
            .filter(|n| *n == name || bunko_core::sidecar_names::fold(n) == folded)
            .cloned()
            .collect();
        bunko_library::fsutil::pick_winner(dir, &folded, variants)
    }
}

/// `_cancel_reason`: why a running row must stop after a settings change.
pub fn cancel_reason(running: &Generation, rows: &[Generation]) -> Option<String> {
    match rows.iter().find(|r| r.id == running.id) {
        None => Some("the generation was removed from settings".into()),
        Some(r) if !r.runnable() => Some("the generation was disabled".into()),
        Some(r) if r.output_affecting() != running.output_affecting() => {
            Some("its engine, detector or patch budget changed".into())
        }
        _ => None,
    }
}

/// `s` with control characters escaped (`\n`, `\u{1b}`, ...) so it stays one log line.
pub fn log_safe(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return std::borrow::Cow::Borrowed(s);
    }
    std::borrow::Cow::Owned(
        s.chars()
            .flat_map(|c| {
                if c.is_control() {
                    c.escape_default().collect::<Vec<_>>()
                } else {
                    vec![c]
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod log_safe_tests {
    use super::log_safe;

    #[test]
    fn control_characters_cannot_forge_log_lines() {
        assert_eq!(log_safe("busy: GPU full"), "busy: GPU full");
        assert_eq!(
            log_safe("x\nINFO forged line\r\u{1b}[31m"),
            "x\\nINFO forged line\\r\\u{1b}[31m"
        );
        assert_eq!(log_safe("日本語 ok"), "日本語 ok");
    }
}

/// Whether a store's index can be trusted for what is NOT there (plan X16): always on a
/// local store; on a remote one only when steady (not a full sync, not Suspect, not held
/// or offline). A sweep that publishes `CreateNew` at a name the index has not caught
/// up on would re-key a row onto a file it never wrote.
fn index_settled(remote: bool, health: &bunko_store::Health) -> bool {
    !remote || *health == bunko_store::Health::Online
}

#[cfg(test)]
mod orphan_gate_tests {
    use super::index_settled;
    use bunko_store::{Blocked, Health};

    /// The `_n` sweep moves and removes files by what the store's index says is there
    /// (plan X16): on a remote store only once it is steady.
    #[test]
    fn the_orphan_sweep_waits_for_a_settled_remote_index() {
        assert!(index_settled(false, &Health::Syncing { done: 0, total: 0 }));
        assert!(index_settled(true, &Health::Online));
        for h in [
            Health::Syncing { done: 3, total: 9 },
            Health::Suspect,
            Health::Offline,
            Health::Blocked(Blocked::StorageFull),
            Health::LeaseHeld { by: "x".into() },
        ] {
            assert!(!index_settled(true, &h), "{h:?}");
        }
    }
}
