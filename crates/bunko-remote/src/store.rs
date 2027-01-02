//! [`RemoteStore`]: a library on a cloud provider behind [`bunko_store::LibraryStore`]
//! (spec §3.1, §3.3, §5).
//!
//! **Threads.** The store owns a 2-worker tokio runtime (threads `bunko-store`) that
//! runs the [`Feed`] and every backend call. Metadata methods (`metadata`,
//! `read_dir`, `canonicalize`, `case_winner`, …) read `index.sqlite` only and never
//! touch the network, so they are safe from any thread. Content methods (`open`,
//! reads of an opened file, `local_path`, `content_sha256`, `wait_steady`) run their
//! network part with `Handle::block_on` on the store runtime: legal from std threads
//! and `spawn_blocking` threads, never from inside an async task (tokio panics there;
//! the store turns that into a clear message) and never from a store runtime thread
//! (a thread-local flag set at thread start; `debug_assert`). Watch sinks and the
//! [`CloudHooks`] run on a dedicated `bunko-store-events` std thread, so they may call
//! back into the shim.
//!
//! **Reads (D24).** Every byte that enters a cache comes from a read pinned to the
//! indexed version: the provider's pin token where it has one, else a re-stat after
//! the read whose `cver` must still match. A mismatch is an
//! `io::Error(Other, BErr::PreconditionFailed)`; nothing is cached and the feed is
//! asked to poll. Files up to [`SMALL_MAX`] come from the [`BlobCache`] (one pinned
//! read per version, provider hash verified); larger ones open as an
//! [`ArchiveFile`] (tail from the [`ZipDirCache`], other ranges from the spool or
//! pinned ranged reads through the [`BlockCache`]). `local_path` spools the whole
//! file once, however many callers ask at the same time.
//!
//! **Writes** go through the outbox (`outbox.rs`, spec §5.7): `open_with` hands out a
//! local staging file under `<dir>/staging/` (published only by an explicit
//! `publish` or `rename`, never on drop), `publish` stages the bytes and runs a Sync
//! op inline or queues a Deferred one, and `rename`, `remove_*` and `create_dir*`
//! are Sync ops. `state.sqlite` holds the outbox, the ledger and the lease (D7).
//! The lease ([`crate::status::Lease`]) starts after the first sync; its fence gates
//! Deferred ops and Sync writes alike.
//!
//! **Governor (§5.11).** The feed, the outbox, the lease and every read reach the
//! driver through one [`Governor`] ([`Governed`]): content calls made inside
//! `bunko_store::interactive` run in the interactive class and fail with
//! `bunko_store::unavailable_for` instead of waiting out a pause longer than 2 s;
//! bridge writes (`Origin::Dav`) wait up to 60 s. `health()` reports the governor's
//! `NeedsReauth`, `Blocked(..)` and `Degraded{retry_at}` first;
//! [`RemoteStore::claims_held`] adds the `outbox_hold_mb` threshold and the disk's
//! free-space floor (the OCR scheduler holds new claims on either), and a
//! Deferred write past `outbox_max_gb` fails with `StorageFull`.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::thread::ThreadId;
use std::time::{Duration, SystemTime};

use bunko_core::local_names::local_name;
use bunko_store::{
    Caps, DirEntry, File, FoldedChild, Health, LibraryStore, LocalPath, Meta, OpenOptions,
    Published, ReadDir, RemoteEntry, RemoteMeta, Version, WatchEvent, WatchGuard, WatchSink,
    WriteIntent,
};
use futures_util::StreamExt;
use parking_lot::Mutex;
use tokio::runtime::{Handle, Runtime};

use crate::backend::{BErr, Backend, BackendCaps, HashKind, Pid, read_to_vec_max};
use crate::cache::{
    BlobCache, BlockCache, CacheDb, CacheStats, Hasher, SMALL_MAX, Spool, SpoolPinGuard,
    ZipDirCache,
};
use crate::feed::{
    CloudHooks, EngineState, Feed, FeedConfig, FeedHandle, FeedState, SubmissionResult,
};
use crate::file::{ArchiveFile, CachedFile};
use crate::governor::{self, ApiClass, ApiStats, Governed, Governor, Limits};
use crate::index::{Entry, Index, RelPath};
use crate::outbox::{Failpoint, Gate, Op, OpSummary};
use crate::series_queue::{SeriesQueueSink, SeriesQueueSource, SeriesQueueTiming};
use crate::state::StateDb;
use crate::status::{
    DEFAULT_TTL, Fence, Lease, LeaseConfig, LeaseEvent, LeaseFault, LeaseHandle, LeaseRecord,
    LeaseStore, MEGA_TTL, SqliteLeaseStore,
};

thread_local! {
    /// Set on every thread of a store runtime (workers and its blocking pool).
    static ON_STORE_RUNTIME: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread belongs to a RemoteStore runtime.
pub fn on_store_runtime() -> bool {
    ON_STORE_RUNTIME.with(Cell::get)
}

/// The name of a store's events thread, which runs its cloud hooks in order.
pub const EVENTS_THREAD: &str = "bunko-store-events";

/// Whether the current thread is a store's events thread: a cloud hook is running, and
/// must not wait for anything that may wait for that thread (a write to the store).
pub fn on_events_thread() -> bool {
    std::thread::current().name() == Some(EVENTS_THREAD)
}

/// The message for a content method called from inside an async task.
const IN_ASYNC_TASK: &str = "called from inside an async task: RemoteStore content methods block on \
     the network; call them from a std thread or bunko_core::mem::spawn_blocking";

/// Settings of one RemoteStore.
#[derive(Debug, Clone)]
pub struct RemoteStoreConfig {
    /// The synthetic library root (`<base>/cloud/<store-id>/library`); never on disk.
    pub root: PathBuf,
    /// The store's own directory (`<base>/cloud/<store-id>`): `index.sqlite`,
    /// `blobs/`, `spool/`.
    pub dir: PathBuf,
    /// The cloud root folder name (`mokuro-reader`).
    pub folder: String,
    /// Create the root folder when the provider has none.
    pub create_root: bool,
    /// The small-file cache budget (`cache_mb`, §5.5), bytes; `None`: sized to the
    /// disk ([`crate::room::Budgets::resolve`]).
    pub cache_bytes: Option<u64>,
    /// The archive spool budget (`spool_gb`, §5.6), bytes; `None`: sized to the disk.
    pub spool_bytes: Option<u64>,
    /// How long `local_path` waits for spool budget before `StorageFull`.
    pub spool_wait: Duration,
    /// How often a `local_path` waiting for room looks at the free space again, even
    /// when nothing in the store freed any (default 15 s).
    pub room_recheck: Duration,
    /// The in-memory 256 KiB block cache budget, bytes.
    pub block_cache_bytes: u64,
    /// `quiet_s` (§5.4).
    pub quiet: Duration,
    pub poll_active: Duration,
    pub poll_idle: Duration,
    /// `Meta::dev` of every entry: two paths are the same file iff `(dev, ino)` match.
    pub mount_id: u64,
    /// D19: fewer removed files than this never make the feed suspect.
    pub suspect_min_removals: u64,
    /// Run the marker lease (§9.2) after the first sync. Off: Deferred ops run
    /// whenever the gate of [`RemoteStore::set_lease_gate`] (if any) allows.
    pub lease: bool,
    /// `instance_name` of the marker ("Another Bunko (nas) manages this library").
    pub instance_name: String,
    /// `bunko_version` of the marker.
    pub bunko_version: String,
    /// `per_user_files` of the marker (the server's `reader_tree::advertised()`).
    pub per_user_files: Vec<String>,
    /// `ttl_s` of the marker; `None`: 900 s, 3600 s on MEGA-like providers.
    pub lease_ttl: Option<Duration>,
    /// This computer's other store folders: the fresh markers they wrote are not
    /// another Bunko's ([`crate::status::LeaseConfig::also_ours`]).
    pub also_ours: Vec<crate::status::OtherStore>,
    /// The first retry delay of an outbox op (doubles per attempt, capped at 5 min).
    pub retry_base: Duration,
    /// The series queue files' batch window W (queue file v2 §6.4); `None`: per
    /// provider (a local folder 15 s, WebDAV 30 s, Drive and OneDrive 120 s, MEGA
    /// 300 s).
    pub queue_floor: Option<Duration>,
    /// `status_files`: the lease holder writes each series' OCR queue file into the
    /// store and the queue's block into its marker (queue file v2 §6.10; default on).
    pub status_files: bool,
    /// The series-file sink's early heartbeat and refit timings (tests shorten them).
    pub series_queue_timing: SeriesQueueTiming,
    /// Local folders a file published (or copied) into the store from outside it
    /// may come from: the OCR result spool, upload temp files, scratch copies. A
    /// source anywhere else, a symlink, a hard-linked file, a file of another user,
    /// or one under the cloud state folder (credentials, other stores) apart from
    /// this store's `staging/` is refused, so no crafted path can carry an arbitrary
    /// local file into the cloud. Default: the storage base (`dir`'s grandparent,
    /// `<base>` of `<base>/cloud/<store-id>`) and the OS temp folder.
    pub local_sources: Vec<PathBuf>,
    /// The governor's limits; `None`: the provider's defaults
    /// ([`Backend::limits`], §5.11).
    pub limits: Option<Limits>,
    /// `drive_background_units_per_min`: the background budget in provider units per
    /// minute, for providers that have one (Drive: 20,000).
    pub background_units_per_min: Option<u64>,
    /// `outbox_hold_mb`: above this many bytes of Deferred writes waiting in the
    /// outbox, [`RemoteStore::accepting_claims`] says no; `None`: sized to the disk.
    pub outbox_hold_bytes: Option<u64>,
    /// `outbox_max_gb`: a Deferred write that would take the outbox above this fails
    /// with `StorageFull` (507); `None`: sized to the disk.
    pub outbox_max_bytes: Option<u64>,
    /// Merge case variants automatically (§5.9, owner decision; default on). Merges
    /// run only once a [`crate::merge::CaseMergePolicy`] is installed.
    pub case_merge: bool,
    /// How often the case merge looks for variant sets (default 30 s).
    pub merge_interval: Duration,
    /// Merge same-named folders on providers that allow them (D5 rev., §5.9
    /// "Duplicates"; default on), as Mokuro Reader does. Merges run only once a
    /// [`crate::merge::CaseMergePolicy`] is installed; the marker says so (`dedup`).
    pub dedup: bool,
    /// The size and free space of `dir`'s filesystem (tests inject their own).
    pub disk: crate::disk::DiskProbe,
    /// Run the index upkeep ([`crate::upkeep`]) in the background from the start
    /// (default on; tests drive it with [`RemoteStore::upkeep_now`]).
    pub upkeep: bool,
    /// How long the background upkeep waits after an attempt that could not finish
    /// (a full disk, no room to compact) before the next (default 10 min).
    pub upkeep_retry: Duration,
    /// A test's injected "no space" at open (the store's folders, the index) and
    /// clearing a pending op.
    #[doc(hidden)]
    pub index_fault: Option<crate::index::IndexFault>,
}

impl RemoteStoreConfig {
    /// The defaults: the disk budgets sized to the disk (at most a 1 GiB small-file
    /// cache, a 4 GiB spool with a 10 min admission wait, an 8 GiB outbox), a 64 MiB
    /// block cache, the feed's WebDAV cadence and quiet period.
    pub fn new(
        root: impl Into<PathBuf>,
        dir: impl Into<PathBuf>,
        folder: impl Into<String>,
    ) -> RemoteStoreConfig {
        let root = root.into();
        let folder = folder.into();
        let dir: PathBuf = dir.into();
        let feed = FeedConfig::new(root.clone(), folder.clone());
        let local_sources = dir
            .parent()
            .and_then(Path::parent)
            .filter(|b| !b.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .into_iter()
            .chain([std::env::temp_dir()])
            .collect();
        RemoteStoreConfig {
            root,
            dir,
            folder,
            create_root: false,
            cache_bytes: None,
            spool_bytes: None,
            spool_wait: Duration::from_secs(600),
            room_recheck: Duration::from_secs(15),
            block_cache_bytes: 64 << 20,
            quiet: feed.quiet,
            poll_active: feed.poll_active,
            poll_idle: feed.poll_idle,
            mount_id: 0,
            suspect_min_removals: feed.suspect_min_removals,
            lease: true,
            instance_name: "bunko".into(),
            bunko_version: env!("CARGO_PKG_VERSION").into(),
            per_user_files: Vec::new(),
            lease_ttl: None,
            also_ours: Vec::new(),
            retry_base: Duration::from_secs(1),
            queue_floor: None,
            status_files: true,
            series_queue_timing: SeriesQueueTiming::default(),
            local_sources,
            limits: None,
            background_units_per_min: None,
            outbox_hold_bytes: None,
            outbox_max_bytes: None,
            case_merge: true,
            merge_interval: Duration::from_secs(30),
            dedup: true,
            disk: crate::disk::DiskProbe::default(),
            upkeep: true,
            upkeep_retry: Duration::from_secs(600),
            index_fault: None,
        }
    }

    /// The feed engine's settings.
    pub fn feed_config(&self) -> FeedConfig {
        let mut f = FeedConfig::new(self.root.clone(), self.folder.clone());
        f.create_if_missing = self.create_root;
        f.poll_active = self.poll_active;
        f.poll_idle = self.poll_idle;
        f.quiet = self.quiet;
        f.suspect_min_removals = self.suspect_min_removals;
        f
    }
}

/// A backend error as the `io::Error` the shim's callers see: `NotFound` keeps its
/// kind, `StorageFull` too; throttling, a daily limit and a transfer quota are
/// `bunko_store::unavailable_for` with the provider's delay (spec §3.5: 503 with
/// `Retry-After`); everything else is `Other`, wrapping the [`BErr`].
pub fn berr_to_io(e: BErr) -> io::Error {
    match e {
        BErr::NotFound => io::Error::new(io::ErrorKind::NotFound, e),
        BErr::StorageFull => io::Error::new(io::ErrorKind::StorageFull, e),
        BErr::Unsupported => io::Error::new(io::ErrorKind::Unsupported, e),
        BErr::Throttled(d) | BErr::DailyLimit(d) | BErr::TransferQuota(d) => {
            bunko_store::unavailable_for(e.to_string(), d.unwrap_or(Duration::from_secs(30)))
        }
        e => io::Error::other(e),
    }
}

fn not_found(p: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "{}: no such file or directory in the remote library",
            p.display()
        ),
    )
}

/// The indexed version of one file, everything a pinned read needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ver {
    pub pid: Pid,
    pub cver: String,
    pub pin: Option<String>,
    pub size: u64,
    pub hash: Option<(HashKind, String)>,
}

impl Ver {
    pub(crate) fn key(&self) -> (String, String) {
        (self.pid.clone(), self.cver.clone())
    }
}

// ---- the store-events thread --------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;

/// One std thread that runs watch sinks and cloud hooks in order.
struct Events {
    tx: Mutex<Option<mpsc::Sender<Job>>>,
    thread: ThreadId,
}

impl Events {
    fn start() -> io::Result<Arc<Events>> {
        let (tx, rx) = mpsc::channel::<Job>();
        let t = std::thread::Builder::new()
            .name(EVENTS_THREAD.into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        tracing::error!("a store event handler panicked");
                    }
                }
            })?;
        Ok(Arc::new(Events {
            tx: Mutex::new(Some(tx)),
            thread: t.thread().id(),
        }))
    }

    fn post(&self, job: Job) {
        if let Some(tx) = &*self.tx.lock() {
            let _ = tx.send(job);
        }
    }

    /// Run `f` on the events thread and wait for its answer (`None`: stopped).
    fn call<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        if std::thread::current().id() == self.thread {
            return Some(f());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(Box::new(move || {
            let _ = tx.send(f());
        }));
        // On a store runtime thread, hand the worker back while waiting; anywhere
        // else (a std thread, possibly inside `block_on`) just wait.
        if on_store_runtime() {
            bunko_core::mem::block_in_place(|| rx.recv().ok())
        } else {
            rx.recv().ok()
        }
    }

    fn close(&self) {
        self.tx.lock().take();
    }
}

/// The store's watch sinks.
#[derive(Default)]
struct SinkList {
    next: AtomicU64,
    list: Mutex<Vec<(u64, WatchSink)>>,
}

impl SinkList {
    fn emit(&self, e: &WatchEvent) {
        let list = self.list.lock().clone();
        for (_, s) in &list {
            s(e.clone());
        }
    }
}

struct SinkReg {
    sinks: Weak<SinkList>,
    id: u64,
}

impl Drop for SinkReg {
    fn drop(&mut self) {
        if let Some(s) = self.sinks.upgrade() {
            s.list.lock().retain(|(i, _)| *i != self.id);
        }
    }
}

// ---- cloud hooks, installed late ----------------------------------------------------

enum Pending {
    Moved(PathBuf, PathBuf, bool),
    Merged(PathBuf, PathBuf, bool),
    Removed(Vec<(PathBuf, bool)>),
    Unlisted(PathBuf, bool),
    Sidecar(PathBuf),
    Discarded(PathBuf),
}

impl Pending {
    fn run(self, h: &dyn CloudHooks) {
        match self {
            Pending::Moved(a, b, d) => h.moved(&a, &b, d),
            Pending::Merged(a, b, d) => h.merged(&a, &b, d),
            Pending::Removed(gone) => h.all_removed(&gone),
            Pending::Unlisted(a, d) => h.unlisted(&a, d),
            Pending::Sidecar(a) => h.sidecar_overwritten(&a),
            Pending::Discarded(a) => h.ocr_discarded(&a),
        }
    }
}

#[derive(Default)]
struct SlotState {
    hooks: Option<Arc<dyn CloudHooks>>,
    pending: Vec<Pending>,
}

/// The feed's [`CloudHooks`]: forwards to the server's hooks on the events thread.
/// Notifications that arrive before [`RemoteStore::set_hooks`] are kept and replayed
/// in order when the hooks are installed.
struct HookSlot {
    events: Arc<Events>,
    state: Mutex<SlotState>,
    /// The pending moves ([`LibraryStore::moving`]). Not in `state`, which is locked while
    /// the pending ones run.
    moving: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
    /// Set once the server installed its hooks (submissions wait for it).
    installed: Arc<AtomicBool>,
    installed_notify: Arc<tokio::sync::Notify>,
}

impl HookSlot {
    fn dispatch(&self, p: Pending) {
        let mut g = self.state.lock();
        match g.hooks.clone() {
            Some(h) => {
                drop(g);
                self.events.call(move || p.run(h.as_ref()));
            }
            None => {
                if let Pending::Moved(from, to, _) = &p {
                    self.moving.lock().push((from.clone(), to.clone()));
                }
                g.pending.push(p);
            }
        }
    }

    fn set(&self, h: Arc<dyn CloudHooks>) {
        let mut g = self.state.lock();
        g.hooks = Some(h.clone());
        self.installed.store(true, Ordering::Release);
        self.installed_notify.notify_waiters();
        let pending = std::mem::take(&mut g.pending);
        if !pending.is_empty() {
            // Under the lock, so a concurrent notification cannot overtake these.
            let moving = self.moving.clone();
            self.events.call(move || {
                for p in pending {
                    if let Pending::Moved(..) = &p {
                        moving.lock().remove(0);
                    }
                    p.run(h.as_ref());
                }
            });
        }
    }

    fn hooks(&self) -> Option<Arc<dyn CloudHooks>> {
        self.state.lock().hooks.clone()
    }
}

impl CloudHooks for HookSlot {
    fn moved(&self, from: &Path, to: &Path, is_dir: bool) {
        self.dispatch(Pending::Moved(from.into(), to.into(), is_dir));
    }

    fn removed(&self, path: &Path, is_dir: bool) {
        self.all_removed(&[(path.into(), is_dir)]);
    }

    fn all_removed(&self, gone: &[(PathBuf, bool)]) {
        self.dispatch(Pending::Removed(gone.to_vec()));
    }

    fn unlisted(&self, path: &Path, is_dir: bool) {
        self.dispatch(Pending::Unlisted(path.into(), is_dir));
    }

    fn merged(&self, from: &Path, to: &Path, is_dir: bool) {
        self.dispatch(Pending::Merged(from.into(), to.into(), is_dir));
    }

    fn sidecar_overwritten(&self, path: &Path) {
        self.dispatch(Pending::Sidecar(path.into()));
    }

    fn series_submission(&self, series_dir: &Path, bytes: &[u8]) -> SubmissionResult {
        let Some(h) = self.hooks() else {
            return SubmissionResult::Later("the cloud hooks are not installed yet".into());
        };
        let (dir, bytes) = (series_dir.to_path_buf(), bytes.to_vec());
        self.events
            .call(move || h.series_submission(&dir, &bytes))
            .unwrap_or_else(|| SubmissionResult::Later("the store is shutting down".into()))
    }

    fn ocr_discarded(&self, path: &Path) {
        self.dispatch(Pending::Discarded(path.into()));
    }

    fn has_series_facts(&self, series_dir: &Path) -> bool {
        let Some(h) = self.hooks() else {
            return true;
        };
        let dir = series_dir.to_path_buf();
        self.events
            .call(move || h.has_series_facts(&dir))
            .unwrap_or(true)
    }
}

// ---- the shared core ----------------------------------------------------------------

/// What the store, its open files and its download tasks share. Holds no runtime, so a
/// task that owns the last reference never drops the runtime it runs on.
pub(crate) struct Core<B: Backend> {
    /// The driver behind the governor: every call is budgeted, prioritised and logged.
    pub backend: Arc<Governed<B>>,
    pub gov: Arc<Governor>,
    /// Deferred writes above this many outbox bytes fail with `StorageFull`.
    pub outbox_max: u64,
    pub index: Arc<Mutex<Index>>,
    pub blobs: Arc<BlobCache>,
    pub zipdir: Arc<ZipDirCache>,
    /// The disk budgets in force.
    pub(crate) budgets: crate::room::Budgets,
    /// The free space the store keeps.
    pub(crate) room: Arc<crate::room::Room>,
    /// The index upkeep: old archive directories moved (trimmed, deflated), the file
    /// compacted.
    pub(crate) upkeep: Arc<crate::upkeep::Upkeep>,
    pub blocks: BlockCache,
    pub spool: Arc<Spool>,
    pub feed: FeedHandle,
    /// Striped locks so one small file version is fetched once at a time.
    fills: Vec<Mutex<()>>,
    // ---- the write side (outbox.rs) ----
    pub state: Arc<StateDb>,
    /// The store's own directory.
    pub dir: PathBuf,
    /// The synthetic library root.
    pub root: PathBuf,
    pub ops: Arc<Mutex<BTreeMap<u64, Op>>>,
    pub seq: AtomicU64,
    /// The id of the op the worker took (0: none); set and read under `ops`, so a
    /// newer write never supersedes the op being sent (outbox.rs `stage_deferred`).
    pub running: AtomicU64,
    /// Deferred ops staged but not yet shown in the index ([`Core::save_staged`]): the
    /// worker leaves them alone. Lock order: the index, `ops`, this.
    pub unshown: Mutex<HashSet<u64>>,
    /// One op runs at a time: the worker's, or a Sync caller's (the barrier).
    pub exec: tokio::sync::Mutex<()>,
    /// The commit window, shared with the feed ([`Feed::with_commit_gate`]): an op
    /// holds it shared from just before the provider call that changes a node until
    /// its COMMITTED ledger and index rewrite (`commit_window`), so no feed page that
    /// shows the change applies before the ledger knows it. Lock order: `exec`, then
    /// this, then the index.
    pub commit_gate: Arc<tokio::sync::RwLock<()>>,
    pub wake: tokio::sync::Notify,
    /// `(pid, cver)`, as the ledger has it, of the echoes the feed delivered
    /// (COMMITTED → CONFIRMED).
    pub echoed: Arc<Mutex<HashSet<(String, String)>>>,
    pub gate: Mutex<Option<Gate>>,
    pub fence: OnceLock<Fence>,
    pub lease_on: bool,
    pub failpoint: Mutex<Option<Failpoint>>,
    pub crashed: AtomicBool,
    /// The store is closing: its runtime cancels what runs, so an error may say no more
    /// than that, and no write is given up for one ([`Core::give_up`]).
    pub closing: AtomicBool,
    pub hooks: Arc<dyn CloudHooks>,
    pub emit: Arc<dyn Fn(WatchEvent) + Send + Sync>,
    pub retry_base: Duration,
    pub instance_id: String,
    /// The series queue files' window W.
    pub queue_floor: Duration,
    /// The series queue files' sink (queue file v2), unless `status_files` is off.
    pub series_queue: Option<Arc<SeriesQueueSink>>,
    /// Staging files by library path (never published on drop).
    pub staging: Mutex<HashMap<RelPath, PathBuf>>,
    // ---- submissions and adoption (submissions.rs) ----
    /// First adoption is done: Compiler ops may leave HELD, the lease may claim.
    pub adopted: AtomicBool,
    pub adopted_tx: tokio::sync::watch::Sender<bool>,
    /// INGEST_FACTS is running.
    pub adopting: AtomicBool,
    pub hooks_set: Arc<AtomicBool>,
    pub hooks_notify: Arc<tokio::sync::Notify>,
    /// One submission is fetched and applied at a time.
    pub subs_lock: tokio::sync::Mutex<()>,
}

/// Delivers the feed's foreign-JSON notifications to the core once it exists; the
/// ones that arrive before are kept and delivered then.
#[derive(Default)]
struct JsonRelay {
    target: OnceLock<crate::feed::ForeignJsonFn>,
    early: Mutex<Vec<(RelPath, String, String)>>,
}

impl JsonRelay {
    fn call(&self, rel: &RelPath, pid: &str, cver: &str) {
        if let Some(f) = self.target.get() {
            return f(rel, pid, cver);
        }
        let mut early = self.early.lock();
        match self.target.get() {
            Some(f) => {
                drop(early);
                f(rel, pid, cver)
            }
            None => early.push((rel.clone(), pid.to_string(), cver.to_string())),
        }
    }

    fn set(&self, f: crate::feed::ForeignJsonFn) {
        let mut early = self.early.lock();
        let _ = self.target.set(f.clone());
        for (rel, pid, cver) in early.drain(..) {
            f(&rel, &pid, &cver);
        }
    }
}

/// The ledger's answers to the feed (D20).
struct LedgerFeed {
    state: Arc<StateDb>,
    echoed: Arc<Mutex<HashSet<(String, String)>>>,
    ops: Arc<Mutex<BTreeMap<u64, Op>>>,
}

impl FeedState for LedgerFeed {
    fn keep_on_sweep(&self, pid: &str) -> bool {
        let live = self.ops.lock().values().any(|o| {
            o.state.live()
                && (o.target_pid.as_deref() == Some(pid) || o.result_pid.as_deref() == Some(pid))
        });
        live || self.state.ledger_recent(pid, Duration::from_secs(3600))
    }

    fn is_own_echo(&self, pid: &str, parent_pid: Option<&str>, name: &str, cver: &str) -> bool {
        let rows = self.state.echo_of(pid, parent_pid, name, cver);
        if rows.is_empty() {
            return false;
        }
        // As the write recorded it: its op waits for that version.
        self.echoed
            .lock()
            .extend(rows.into_iter().map(|cver| (pid.to_string(), cver)));
        true
    }

    fn is_own_of_before(&self, pid: &str, cver: &str) -> bool {
        self.state.is_own_of_before(pid, cver)
    }

    fn is_own_delete(&self, pid: &str, cver: &str) -> bool {
        self.state.is_own_delete(pid, cver)
    }
}

/// The lease's state in `state.sqlite`, with marker writes ledgered so their echoes
/// are own echoes.
struct StateLease {
    inner: SqliteLeaseStore,
    state: Arc<StateDb>,
}

impl LeaseStore for StateLease {
    fn load(&self) -> Option<LeaseRecord> {
        self.inner.load()
    }

    fn save(&self, rec: &LeaseRecord) -> Result<(), crate::status::LeaseError> {
        self.inner.save(rec)
    }

    fn marker_written(&self, node: &crate::backend::RNode) {
        let _ = self.state.ledger_put(&crate::state::LedgerRow {
            pid: node.pid.clone(),
            cver: node.cver.clone(),
            parent_pid: node.parent.clone(),
            name: crate::names::nfc(&node.name_raw),
            sha256: None,
            op_id: Some("lease".into()),
            trashed: false,
            echo_only: false,
        });
    }

    fn marker_deleted(&self, pid: &str) {
        let _ = self.state.ledger_trash(pid);
    }
}

impl<B: Backend> Core<B> {
    /// What the provider can do, as the driver knows it now.
    pub(crate) fn caps(&self) -> BackendCaps {
        self.backend.caps()
    }

    /// One read of `v` pinned to the indexed version (D24): `range` is inclusive.
    pub(crate) async fn read_pinned(
        &self,
        v: &Ver,
        range: Option<(u64, u64)>,
    ) -> Result<Vec<u8>, BErr> {
        let pinned = self.caps().pinned_read && v.pin.is_some();
        let pin = if pinned { v.pin.as_deref() } else { None };
        // The bound comes first: never ask for, or buffer, more than the indexed
        // version holds.
        let want = match range {
            None => v.size,
            Some((a, b)) if a <= b && b < v.size => b - a + 1,
            Some((a, b)) => {
                return Err(BErr::Fatal(format!(
                    "range {a}-{b} is outside the indexed {} bytes",
                    v.size
                )));
            }
        };
        let r = async {
            let body = self
                .backend
                .read(&v.pid, pin, range.map(|(a, b)| (a, Some(b))))
                .await?;
            let data = read_to_vec_max(body, want)
                .await
                .map_err(|e| BErr::Transient(format!("read body: {e}")));
            // Unpinned: the re-stat decides first (another version is a likelier
            // cause of a wrong length than a broken transfer).
            if !pinned {
                self.check_version(v).await?;
            }
            let data = data?;
            if data.len() as u64 != want {
                return Err(BErr::Transient(format!(
                    "read returned {} of {want} bytes",
                    data.len()
                )));
            }
            Ok(data)
        }
        .await;
        if r.as_ref().is_err_and(|e| *e == BErr::PreconditionFailed) {
            self.feed.poll_now();
        }
        r
    }

    /// The pin of a read the provider could not pin: `v` must still be current.
    pub(crate) async fn check_version(&self, v: &Ver) -> Result<(), BErr> {
        match self.backend.stat(&v.pid).await? {
            Some(n) if !n.trashed && n.cver == v.cver => Ok(()),
            _ => Err(BErr::PreconditionFailed),
        }
    }

    fn fill_lock(&self, v: &Ver) -> parking_lot::MutexGuard<'_, ()> {
        let h = crate::names::version_salt(&v.pid, &v.cver) as usize;
        self.fills[h % self.fills.len()].lock()
    }

    /// Download `entry` (a new spool file for `v`) once, for every reader.
    pub(crate) async fn download(self: Arc<Self>, entry: SpoolPinGuard, v: Ver) {
        let e = entry.entry.clone();
        let mut r = self.download_inner(&e, &v).await;
        let pinned = self.caps().pinned_read && v.pin.is_some();
        if !pinned && matches!(r, Err(BErr::Transient(_))) && self.check_version(&v).await.is_err()
        {
            r = Err(BErr::PreconditionFailed);
        }
        match r {
            Ok(sha) => {
                let _ = e.sha256.set(sha);
                // The download's own pin goes before the file is announced: a reader
                // that waited for it and then let go of its pin finds it evictable,
                // not still pinned by a download that is over. Unfinished, nothing
                // evicts it meanwhile; `complete` wakes those waiting for room.
                drop(entry);
                self.spool.complete(&e);
            }
            Err(err) => {
                tracing::warn!(pid = %v.pid, "spool download failed: {err}");
                if err == BErr::PreconditionFailed {
                    self.feed.poll_now();
                }
                self.spool.fail(&e, err);
                drop(entry);
            }
        }
    }

    async fn download_inner(
        &self,
        e: &crate::cache::SpoolEntry,
        v: &Ver,
    ) -> Result<[u8; 32], BErr> {
        use std::io::{Seek, SeekFrom, Write};
        // No room even after evicting: `StorageFull` (a `local_path` caller gets 507,
        // an archive reader goes on by ranged reads).
        let local = |err: io::Error| {
            if crate::disk::no_space(&err) {
                tracing::warn!("spool file {}: {err}", e.path.display());
                BErr::StorageFull
            } else {
                BErr::Transient(format!("spool file {}: {err}", e.path.display()))
            }
        };
        let mut f = self
            .room
            .attempt("spool create", v.size, || std::fs::File::create(&e.path))
            .map_err(local)?;
        let pinned = self.caps().pinned_read && v.pin.is_some();
        let pin = if pinned { v.pin.as_deref() } else { None };
        let mut body = self.backend.read(&v.pid, pin, None).await?;
        let mut h = Hasher::new(v.hash.as_ref().map(|x| x.0));
        let mut n: u64 = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|err| BErr::Transient(format!("read body: {err}")))?;
            n += chunk.len() as u64;
            if n > v.size {
                return Err(BErr::Transient(format!(
                    "the download is longer than the indexed {} bytes",
                    v.size
                )));
            }
            // A try that failed half-way is written again from the chunk's start.
            let at = n - chunk.len() as u64;
            self.room
                .attempt("spool write", v.size - at, || {
                    f.seek(SeekFrom::Start(at))?;
                    f.write_all(&chunk)
                })
                .map_err(local)?;
            h.update(&chunk);
            // An unpinned read's bytes are not the indexed version until the re-stat
            // below: readers see them only once it passes.
            if pinned {
                e.set_filled(n);
            }
        }
        if n != v.size {
            return Err(BErr::Transient(format!(
                "the download ended at {n} of {} bytes",
                v.size
            )));
        }
        let sha = h.finish(v.hash.as_ref())?;
        if !pinned {
            self.check_version(v).await?;
        }
        Ok(sha)
    }
}

/// The store's databases: `state.sqlite`, the index, the cache tables' connection.
type Databases = (Arc<StateDb>, Arc<Mutex<Index>>, Arc<CacheDb>);

/// Make the store's folders, then open its databases: `state.sqlite`, then
/// `index.sqlite` (the index and the cache tables' connection). No room for them is
/// `StorageFull`. Tries again for a few seconds when an `-shm` file cannot be used yet:
/// on Windows a server that is still ending may have them mapped.
fn open_databases(dir: &Path, fault: Option<&crate::index::IndexFault>) -> io::Result<Databases> {
    bunko_core::open_retry::retry_open(dir, crate::disk::sqlite_code, || {
        open_databases_once(dir, fault)
    })
}

fn open_databases_once(
    dir: &Path,
    fault: Option<&crate::index::IndexFault>,
) -> io::Result<Databases> {
    if fault.is_some_and(|f| (f.0)("store folders")) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "making the store's folders: no space left on device (injected)",
        ));
    }
    for d in ["outbox", "staging", "submissions", "lease"] {
        std::fs::create_dir_all(dir.join(d))?;
    }
    let state = Arc::new(StateDb::open(&dir.join("state.sqlite"))?);
    let index_path = dir.join("index.sqlite");
    let index = Index::open_with(&index_path, fault).map_err(crate::disk::sql_io)?;
    let db = Arc::new(CacheDb::open(&index_path)?);
    Ok((state, Arc::new(Mutex::new(index)), db))
}

/// Delete every file in the spool folder (`why`: logged). Their rows go when the spool
/// opens and finds the files missing.
fn purge_spool(dir: &Path, why: &str) {
    let mut freed = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for f in rd.flatten() {
            let len = f
                .metadata()
                .map_or(0, |m| if m.is_file() { m.len() } else { 0 });
            if f.file_type().is_ok_and(|t| t.is_file()) && std::fs::remove_file(f.path()).is_ok() {
                freed += len;
            }
        }
    }
    tracing::warn!("{why}: spool files removed, {freed} bytes freed");
}

// ---- the store ----------------------------------------------------------------------

/// A library on a cloud provider (spec §5). Open it with [`RemoteStore::open`], mount
/// it with `bunko_store::mount`.
pub struct RemoteStore<B: Backend> {
    me: Weak<RemoteStore<B>>,
    pub(crate) cfg: RemoteStoreConfig,
    pub(crate) core: Arc<Core<B>>,
    rt: Option<Runtime>,
    handle: Handle,
    events: Arc<Events>,
    sinks: Arc<SinkList>,
    hooks: Arc<HookSlot>,
    lease: Arc<OnceLock<LeaseHandle>>,
    /// The case merge (§5.9, `merge.rs`).
    pub(crate) merge: Arc<crate::merge::MergeState>,
}

impl<B: Backend> RemoteStore<B> {
    /// Create `cfg.dir`, open its `index.sqlite` and `state.sqlite`, replay the
    /// outbox (§5.10), start the store runtime, the feed, the outbox worker and (after
    /// the first sync) the lease.
    pub fn open(cfg: RemoteStoreConfig, backend: B) -> io::Result<Arc<RemoteStore<B>>> {
        Self::open_shared(cfg, Arc::new(backend))
    }

    /// [`RemoteStore::open`] over a backend the caller keeps a handle to.
    pub fn open_shared(cfg: RemoteStoreConfig, backend: Arc<B>) -> io::Result<Arc<RemoteStore<B>>> {
        // The store's folder only: its disk is measured, and the spool purged when it
        // is under the floor, before anything else is made in it.
        std::fs::create_dir_all(&cfg.dir)?;
        // The disk's size (a failed probe, or a total under `SIZED_MIN`: unknown; the
        // budgets are then the former defaults and no floor is kept).
        let space = match cfg.disk.space(&cfg.dir) {
            Ok(s) if s.total >= crate::room::SIZED_MIN => Some(s),
            Ok(s) => {
                tracing::warn!(
                    "{}'s disk reports a size of {} bytes: the former default budgets, no free-space floor",
                    cfg.dir.display(),
                    s.total
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    "the size of {}'s disk: {e}; the former default budgets, no free-space floor",
                    cfg.dir.display()
                );
                None
            }
        };
        let budgets = crate::room::Budgets::resolve(
            crate::room::Explicit {
                cache: cfg.cache_bytes,
                spool: cfg.spool_bytes,
                outbox_hold: cfg.outbox_hold_bytes,
                outbox_max: cfg.outbox_max_bytes,
            },
            space.map(|s| s.total),
        );
        tracing::info!(?budgets, "cloud store disk budgets");
        // A disk already under the floor, or too full to make the store's folders or
        // open its databases: the spool
        // (whole archives, downloads under way, all of it fetchable again) goes before
        // anything else. Never the outbox, staging or a database.
        let spool_dir = cfg.dir.join("spool");
        let mut purged = false;
        if let Some(s) = space
            && s.available < budgets.floor
        {
            purge_spool(
                &spool_dir,
                "the disk is under the free-space floor at start",
            );
            purged = true;
        }
        let fault = cfg.index_fault.as_ref();
        let (state, index, db) = match open_databases(&cfg.dir, fault) {
            Err(e) if crate::disk::no_space(&e) && !purged => {
                purge_spool(&spool_dir, &format!("opening the databases: {e}"));
                open_databases(&cfg.dir, fault)?
            }
            r => r?,
        };
        let instance_id = state.instance_id()?;
        let ops: Arc<Mutex<BTreeMap<u64, Op>>> = Arc::default();
        let echoed: Arc<Mutex<HashSet<(String, String)>>> = Arc::default();
        let index_path = cfg.dir.join("index.sqlite");
        let room = Arc::new(crate::room::Room::new(
            cfg.disk.clone(),
            cfg.dir.clone(),
            budgets.floor,
            space.is_some(),
        ));
        let blobs = Arc::new(BlobCache::open(
            cfg.dir.join("blobs"),
            db.clone(),
            budgets.cache,
            room.clone(),
        )?);
        let spool = Arc::new(Spool::open(
            cfg.dir.join("spool"),
            db.clone(),
            budgets.spool,
            cfg.spool_wait,
            cfg.room_recheck,
            room.clone(),
        )?);
        room.attach(&spool, &blobs);
        let zipdir = Arc::new(ZipDirCache::new(db.clone(), budgets.zipdir, room.clone()));
        // Under the floor now (the caches fit their budgets, the disk is still short):
        // one pass, spool then blobs.
        room.make(0, None);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("bunko-store")
            .on_thread_start(|| ON_STORE_RUNTIME.with(|f| f.set(true)))
            .enable_all()
            .build()?;
        let events = Events::start()?;
        let sinks = Arc::new(SinkList::default());
        let merge = Arc::new(crate::merge::MergeState::new(
            cfg.root.clone(),
            cfg.quiet,
            cfg.merge_interval,
        ));
        {
            // Every change the store shows, for the merge's quiet period.
            let m = merge.clone();
            sinks.list.lock().push((
                sinks.next.fetch_add(1, Ordering::Relaxed),
                Arc::new(move |ev: WatchEvent| m.note(&ev)),
            ));
        }
        let hooks_set = Arc::new(AtomicBool::new(false));
        let hooks_notify = Arc::new(tokio::sync::Notify::new());
        let hooks = Arc::new(HookSlot {
            events: events.clone(),
            state: Mutex::new(SlotState::default()),
            moving: Arc::default(),
            installed: hooks_set.clone(),
            installed_notify: hooks_notify.clone(),
        });
        // Foreign series.json versions, from the feed to the submissions (§9.3).
        let json = Arc::new(JsonRelay::default());
        let caps = backend.caps();
        let mut limits = cfg.limits.clone().unwrap_or_else(|| backend.limits());
        if let Some(u) = cfg.background_units_per_min
            && limits.background_units_per_min.is_some()
        {
            limits.background_units_per_min = Some(u);
        }
        // Its clock follows the store runtime's.
        let gov = {
            let _g = rt.handle().enter();
            Governor::new(limits)
        };
        if let Err(e) = gov.attach_log(&index_path) {
            tracing::warn!("api log: {e}");
        }
        let backend = Arc::new(Governed::new(backend, gov.clone()));
        let commit_gate = Arc::new(tokio::sync::RwLock::new(()));
        // The marker lease, once it starts (after the first sync).
        let lease: Arc<OnceLock<LeaseHandle>> = Arc::default();
        let feed = Feed::new(backend.clone(), index.clone(), cfg.feed_config())
            .with_hooks(hooks.clone() as Arc<dyn CloudHooks>)
            .with_commit_gate(commit_gate.clone())
            .with_state(Arc::new(LedgerFeed {
                state: state.clone(),
                echoed: echoed.clone(),
                ops: ops.clone(),
            }))
            .on_foreign_json({
                let json = json.clone();
                Arc::new(move |rel: &RelPath, pid: &str, cver: &str| json.call(rel, pid, cver))
            })
            .on_foreign_marker({
                let lease = lease.clone();
                Arc::new(move || {
                    if let Some(l) = lease.get() {
                        l.check_now();
                    }
                })
            })
            .on_disk_full({
                let room = Arc::downgrade(&room);
                Arc::new(move || {
                    if let Some(r) = room.upgrade() {
                        r.hit_full("feed: index write");
                    }
                })
            });
        {
            let (events, sinks) = (Arc::downgrade(&events), Arc::downgrade(&sinks));
            feed.add_sink(Arc::new(move |ev: WatchEvent| {
                if let (Some(events), Some(sinks)) = (events.upgrade(), sinks.upgrade()) {
                    events.post(Box::new(move || sinks.emit(&ev)));
                }
            }));
        }
        let emit: Arc<dyn Fn(WatchEvent) + Send + Sync> = {
            let (events, sinks) = (Arc::downgrade(&events), Arc::downgrade(&sinks));
            Arc::new(move |ev: WatchEvent| {
                if let (Some(events), Some(sinks)) = (events.upgrade(), sinks.upgrade()) {
                    events.post(Box::new(move || sinks.emit(&ev)));
                }
            })
        };
        let (window, cap) = crate::series_queue::pacing(&caps);
        let queue_floor = cfg.queue_floor.unwrap_or(window);
        let series_queue = cfg.status_files.then(|| {
            Arc::new(SeriesQueueSink::new(
                queue_floor,
                cap,
                cfg.series_queue_timing,
                instance_id.clone(),
                cfg.lease,
                state.clone(),
            ))
        });
        let handle = rt.handle().clone();
        let feed = feed.spawn(&handle);
        {
            // The api log reaches index.sqlite every 30 s.
            let g = Arc::downgrade(&gov);
            handle.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let Some(g) = g.upgrade() else { return };
                    bunko_core::mem::block_in_place(|| g.flush_log());
                }
            });
        }
        let core = Arc::new(Core {
            backend,
            gov,
            outbox_max: budgets.outbox_max,
            index,
            blobs,
            zipdir: zipdir.clone(),
            budgets,
            room,
            upkeep: Arc::new(
                crate::upkeep::Upkeep::new(db.clone(), index_path.clone(), cfg.disk.clone(), {
                    let z = Arc::downgrade(&zipdir);
                    Box::new(move |rule_done, guard| {
                        z.upgrade().map_or(Ok(true), |z| z.settle(rule_done, guard))
                    })
                })
                .with_moved({
                    let z = Arc::downgrade(&zipdir);
                    Box::new(move |rows, bytes| {
                        if let Some(z) = z.upgrade() {
                            z.moved(rows, bytes);
                        }
                    })
                }),
            ),
            blocks: BlockCache::new(cfg.block_cache_bytes),
            spool,
            feed,
            fills: (0..64).map(|_| Mutex::new(())).collect(),
            state,
            dir: cfg.dir.clone(),
            root: cfg.root.clone(),
            ops,
            seq: AtomicU64::new(0),
            running: AtomicU64::new(0),
            unshown: Mutex::new(HashSet::new()),
            exec: tokio::sync::Mutex::new(()),
            commit_gate,
            wake: tokio::sync::Notify::new(),
            echoed,
            gate: Mutex::new(None),
            fence: OnceLock::new(),
            lease_on: cfg.lease,
            failpoint: Mutex::new(None),
            crashed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            hooks: hooks.clone() as Arc<dyn CloudHooks>,
            emit,
            retry_base: cfg.retry_base,
            instance_id,
            queue_floor,
            series_queue,
            staging: Mutex::new(HashMap::new()),
            adopted: AtomicBool::new(false),
            adopted_tx: tokio::sync::watch::channel(false).0,
            adopting: AtomicBool::new(false),
            hooks_set,
            hooks_notify,
            subs_lock: tokio::sync::Mutex::new(()),
        });
        core.seq.store(core.max_seq(), Ordering::Release);
        if cfg.upkeep {
            // One step per blocking task, so dropping the store never waits on more
            // than one batch.
            let up = core.upkeep.clone();
            let retry = cfg.upkeep_retry;
            handle.spawn(async move {
                loop {
                    let u = up.clone();
                    match bunko_core::mem::spawn_blocking(move || u.step()).await {
                        Ok(crate::upkeep::Step::More) => {}
                        Ok(crate::upkeep::Step::Done) | Err(_) => return,
                        Ok(crate::upkeep::Step::Later) => tokio::time::sleep(retry).await,
                        Ok(crate::upkeep::Step::Wait) => {
                            tokio::time::sleep(Duration::from_secs(1)).await
                        }
                    }
                }
            });
        }
        core.replay();
        crate::write::load_staging(&core);
        {
            let weak = Arc::downgrade(&core);
            let h = handle.clone();
            json.set(Arc::new(move |rel: &RelPath, pid: &str, cver: &str| {
                if let Some(core) = weak.upgrade() {
                    let _g = h.enter();
                    core.foreign_json(rel, pid, cver);
                }
            }));
        }
        handle.spawn(core.clone().adopt());
        handle.spawn(core.clone().worker());
        if let Some(sink) = core.series_queue.clone() {
            handle.spawn(crate::series_queue::run(Arc::downgrade(&core), sink));
        }
        if cfg.lease {
            handle.spawn(start_lease(core.clone(), cfg.clone(), lease.clone()));
        }
        // The merge thread also runs duplicate merges where the provider has them.
        let merges = cfg.case_merge || (cfg.dedup && core.caps().duplicate_names);
        let store = Arc::new_cyclic(|me| RemoteStore {
            me: me.clone(),
            cfg,
            core,
            rt: Some(rt),
            handle,
            events,
            sinks,
            hooks,
            lease,
            merge: merge.clone(),
        });
        // Groups a crash left open are busy at once; they resume after the lease.
        store.load_open_groups();
        if merges {
            crate::merge::spawn(Arc::downgrade(&store), merge);
        }
        Ok(store)
    }

    /// The marker lease, once it started (after the first sync).
    pub fn lease(&self) -> Option<&LeaseHandle> {
        self.lease.get()
    }

    /// The OCR queue the series-file sink writes from (queue file v2): until one is
    /// installed, no series file is written and the marker carries no queue block.
    /// Nothing happens with `status_files` off.
    pub fn set_series_queue_source(&self, src: Arc<dyn SeriesQueueSource>) {
        if let Some(sink) = &self.core.series_queue {
            sink.set_source(src);
        }
    }

    /// The series-file sink, unless `status_files` is off.
    pub fn series_queue(&self) -> Option<&Arc<SeriesQueueSink>> {
        self.core.series_queue.as_ref()
    }

    /// Gate Deferred ops on `gate` in addition to the lease fence: while it answers
    /// `false`, Deferred ops stay HELD (startup replay included). Sync writes follow
    /// the lease fence only, and fail with `storage-lease` while it is shut.
    pub fn set_lease_gate(&self, gate: Gate) {
        *self.core.gate.lock() = Some(gate);
        self.core.wake.notify_one();
    }

    /// Test-only crash injection (see [`Failpoint`]).
    #[cfg(feature = "testing")]
    pub fn set_failpoint(&self, f: Option<Failpoint>) {
        *self.core.failpoint.lock() = f;
    }

    /// The library paths of this store's local staging files, as `state.sqlite`
    /// records them (unpublished writes; empty when nothing is being written).
    pub fn staging_rows(&self) -> Vec<String> {
        self.core
            .state
            .local_rows("staging")
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    /// The store stopped at a failpoint.
    pub fn crashed(&self) -> bool {
        self.core.crashed.load(Ordering::Acquire)
    }

    /// Every op in the outbox, by `seq`.
    pub fn outbox(&self) -> Vec<OpSummary> {
        self.core.ops.lock().values().map(OpSummary::from).collect()
    }

    /// Wait (blocking) until no op is waiting to commit; `false` on timeout.
    pub fn wait_outbox_idle(&self, timeout: Duration) -> bool {
        let core = self.core.clone();
        self.block_on("wait_outbox_idle", async move {
            let end = tokio::time::Instant::now() + timeout;
            loop {
                let busy = core
                    .ops
                    .lock()
                    .values()
                    .any(|o| o.state.live() || o.state == crate::outbox::OpState::SupersedeOld);
                if !busy {
                    return true;
                }
                if tokio::time::Instant::now() >= end {
                    return false;
                }
                core.wake.notify_one();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }

    /// Unresolved conflict rows `(kind, path, detail)`.
    pub fn conflicts(&self) -> Vec<(String, String, String)> {
        self.core.state.conflicts()
    }

    /// Submission rows `(path, cver, state)`.
    pub fn submissions(&self) -> Vec<(String, String, String)> {
        self.core.state.submissions()
    }

    /// Disconnect step 1, "Export to a folder" (§7): copy the bytes of every op that
    /// still owes its write (HELD and FAILED ones included) to `<to>/<library path>`,
    /// each name as this disk takes it ([`bunko_core::local_names`]). A name already
    /// taken in `to` gets ` (<op id>)` before its extension. Moves and trashes carry no
    /// bytes and are skipped. Returns the files written.
    pub fn export_outbox(&self, to: &Path) -> io::Result<Vec<PathBuf>> {
        let ops: Vec<Op> = self
            .core
            .ops
            .lock()
            .values()
            .filter(|o| {
                o.group.is_none()
                    && (o.state.live()
                        || matches!(
                            o.state,
                            crate::outbox::OpState::Failed | crate::outbox::OpState::Prepared
                        ))
            })
            .cloned()
            .collect();
        let mut written = Vec::new();
        for op in ops {
            let Some(src) = self.core.staged_path(&op) else {
                continue;
            };
            if !src.is_file() {
                continue;
            }
            let rel = op.dest.to_string();
            let mut dest = to.to_path_buf();
            dest.extend(rel.split('/').map(|s| local_name(s).into_owned()));
            if dest.exists() {
                let name = Path::new(rel.rsplit('/').next().unwrap_or_default());
                let stem = name.file_stem().unwrap_or_default().to_string_lossy();
                let ext = name
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                dest.set_file_name(&*local_name(&format!("{stem} ({}){ext}", op.id)));
            }
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&src, &dest)?;
            written.push(dest);
        }
        Ok(written)
    }

    /// Quit, and Disconnect step 2 (§7): write `state: "released"` into this
    /// install's marker and stop heartbeating. The fence shuts first and the op in
    /// flight (if any) finishes, so nothing this Bunko writes lands after the marker
    /// hands the library on; nothing is written from then on. `Ok(false)` when no
    /// lease runs (off, or the first sync never finished).
    pub fn release_lease(&self, timeout: Duration) -> io::Result<bool> {
        let Some(lease) = self.lease.get() else {
            return Ok(false);
        };
        let core = self.core.clone();
        self.block_on("release_lease", async {
            tokio::time::timeout(timeout, async {
                lease.fence().shut();
                // The op barrier: an upload, move or merge step already running ends
                // before the marker says the library is free.
                drop(core.exec.lock().await);
                lease.release().await
            })
            .await
        })
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "releasing the lease timed out"))?
        .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(true)
    }

    /// The instance id the admin chose to leave the library to ("Leave it to …"), so
    /// the question about it is not asked again. Kept in `state.sqlite`.
    pub fn lease_left_to(&self) -> Option<String> {
        self.core
            .state
            .meta_get("lease_left_to")
            .filter(|v| !v.is_empty())
    }

    /// Remember (`Some`) or forget (`None`) the instance the admin left the library to.
    pub fn set_lease_left_to(&self, instance_id: Option<&str>) -> io::Result<()> {
        self.core
            .state
            .meta_set("lease_left_to", instance_id.unwrap_or(""))
    }

    /// The admin's [Take over] (§9.2): bump the epoch and hold the lease. Fails when no
    /// lease runs yet (it starts after the first sync).
    pub fn take_over_lease(&self, timeout: Duration) -> io::Result<()> {
        let Some(lease) = self.lease.get() else {
            return Err(io::Error::other(
                "the lease has not started yet (it starts after the first sync)",
            ));
        };
        self.block_on("take_over_lease", async {
            tokio::time::timeout(timeout, lease.take_over()).await
        })
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "taking over timed out"))?
        .map(|_| ())
        .map_err(|e| io::Error::other(e.to_string()))
    }

    /// The provider's storage quota, asked once (`None`: the provider reports none).
    pub fn quota(&self, timeout: Duration) -> io::Result<Option<bunko_store::Capacity>> {
        let backend = self.core.backend.clone();
        self.block_on("quota", async move {
            tokio::time::timeout(timeout, backend.quota()).await
        })
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the quota request timed out"))?
        .map_err(berr_to_io)
    }

    /// This install's id (`state.sqlite`).
    pub fn instance_id(&self) -> &str {
        &self.core.instance_id
    }

    /// The server's cloud hooks (D20); notifications from before are replayed now.
    pub fn set_hooks(&self, hooks: Arc<dyn CloudHooks>) {
        self.hooks.set(hooks);
        // Submissions that waited for the hooks are answered now.
        self.handle.spawn(self.core.clone().resume_submissions());
    }

    /// First adoption (INGEST_FACTS, §9.4) is done: every `series.json` and the
    /// `catalog.json` facts were handed to the server's hooks.
    pub fn adopted(&self) -> bool {
        self.core.adopted()
    }

    /// The change feed.
    pub fn feed(&self) -> &FeedHandle {
        &self.core.feed
    }

    pub fn engine_state(&self) -> EngineState {
        self.core.feed.state()
    }

    /// The change feed's poll cadence now (§5.3).
    pub fn poll_cadence(&self) -> crate::feed::PollCadence {
        self.core.feed.cadence()
    }

    /// Wait (blocking: a content-kind call) until the feed is steady; `false` on
    /// timeout.
    pub fn wait_steady(&self, timeout: Duration) -> bool {
        self.block_on("wait_steady", self.core.feed.wait_steady(timeout))
            .is_ok()
    }

    /// Wait (as [`Self::wait_steady`]) until the first sync of this run is over. The index
    /// is whole then, also while removals from before are held back.
    pub fn wait_synced(&self, timeout: Duration) -> bool {
        self.block_on("wait_synced", async {
            let synced = self.core.feed.wait_synced();
            matches!(tokio::time::timeout(timeout, synced).await, Ok(Ok(())))
        })
    }

    pub fn config(&self) -> &RemoteStoreConfig {
        &self.cfg
    }

    /// The provider driver.
    pub fn backend(&self) -> &Arc<B> {
        self.core.backend.inner()
    }

    /// The governor between the store and the provider (§5.11).
    pub fn governor(&self) -> &Arc<Governor> {
        &self.core.gov
    }

    /// The api log per class over the last hour and day (admin: per-install units
    /// and egress, §5.11).
    pub fn api_stats(&self) -> ApiStats {
        self.core.gov.stats()
    }

    /// Bytes of Deferred writes waiting in the outbox.
    pub fn outbox_bytes(&self) -> u64 {
        self.core.outbox_bytes()
    }

    /// Whether the scheduler may claim new OCR work (§5.11): the store is `Online`
    /// (not paused, blocked, offline, suspect, in standby or unauthorized) and the
    /// outbox holds no more than `outbox_hold_mb`. Running jobs finish into the outbox
    /// either way.
    pub fn accepting_claims(&self) -> bool {
        self.health() == Health::Online && self.claims_held().is_none()
    }

    /// Why new OCR work waits though the store is reachable (the scheduler's hold
    /// reason): the disk is under the free-space floor and evicting the spool and the
    /// blobs could not lift it (`storage-disk-low`), another Bunko holds the library,
    /// whatever the change feed's state (`storage-lease`), the library did not take this
    /// Bunko's marker, so no result could land ([`Self::claim_refused`],
    /// `storage-not-writable`), its markers could not be read ([`Self::claim_unread`],
    /// `storage-offline`), or Deferred writes waiting in the outbox exceed
    /// `outbox_hold_mb` (`storage-outbox-full`). Evicts nothing (the
    /// floor acts when the store writes: a claim's spool does). Checked on every
    /// scheduler tick, so claims resume within a second of space returning.
    pub fn claims_held(&self) -> Option<&'static str> {
        if !self.core.room.could_clear_floor() {
            Some("storage-disk-low")
        } else if matches!(
            self.lease.get().map(LeaseHandle::event),
            Some(LeaseEvent::Standby { .. } | LeaseEvent::Lost { .. })
        ) {
            Some("storage-lease")
        } else if self.claim_refused().is_some() {
            Some("storage-not-writable")
        } else if self.claim_unread().is_some() {
            Some("storage-offline")
        } else if self.outbox_bytes() > self.core.budgets.outbox_hold {
            Some("storage-outbox-full")
        } else {
            None
        }
    }

    /// The error the library gave this Bunko's marker, while nothing may be written
    /// because of it: the last claim (or heartbeat, once its lease ran out) was not
    /// taken, whoever held the library before. The lease tries again by itself. A claim
    /// that failed on a lost sign-in or a throttle does not count: the store's health
    /// says so while it lasts. Nor does a library this Bunko releases.
    pub fn claim_refused(&self) -> Option<String> {
        self.claim_failed(LeaseFault::NotWritten)
    }

    /// The error of the last look at the library's markers, while nothing may be written
    /// because of it: whether another Bunko uses the library is not known. The lease
    /// looks again by itself.
    pub fn claim_unread(&self) -> Option<String> {
        self.claim_failed(LeaseFault::NotRead)
    }

    fn claim_failed(&self, by: LeaseFault) -> Option<String> {
        let lease = self.lease.get()?;
        match lease.event() {
            LeaseEvent::HeartbeatFailed { error, fault }
                if fault == by && !self.core.fence_open() && !lease.fence().is_shut() =>
            {
                Some(error)
            }
            _ => None,
        }
    }

    /// New credentials are in place after `NeedsReauth`: provider calls resume, the
    /// feed polls again and the outbox drains.
    pub fn reauthorized(&self) {
        self.core.gov.reauthorized();
        self.core.feed.resume();
        self.core.wake.notify_one();
    }

    /// Debug builds: fail a content method called from inside an async task at once,
    /// even when its answer is cached and it would not block this time.
    fn guard(&self, what: &'static str) {
        if cfg!(debug_assertions) {
            self.block_on(what, async {});
        }
    }

    /// `index.sqlite`: its size, the part a compaction would give back, the upkeep.
    pub fn index_stats(&self) -> crate::upkeep::IndexStats {
        self.core.upkeep.stats()
    }

    /// Run the index upkeep now, until it is done or must wait (tests; the
    /// background upkeep runs the same steps): `true` when nothing is left to do.
    pub fn upkeep_now(&self) -> bool {
        self.core.upkeep.run()
    }

    /// A test hook before each trimming batch of the index upkeep.
    pub fn set_upkeep_hook(&self, h: Option<crate::upkeep::UpkeepHook>) {
        self.core.upkeep.set_hook(h);
    }

    /// The disk budgets in force (explicit, or sized to the disk at open).
    pub fn budgets(&self) -> crate::room::Budgets {
        self.core.budgets
    }

    /// The store's disk: free space against the floor, the state (ok, low, full) and
    /// each part's bytes against its budget.
    pub fn disk_report(&self) -> crate::room::DiskReport {
        use crate::room::Part;
        let b = self.core.budgets;
        let (state, space) = self.core.room.state();
        let index_path = self.cfg.dir.join("index.sqlite");
        let len = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        let index_file = len(&index_path) + len(&self.cfg.dir.join("index.sqlite-wal"));
        let outbox = crate::room::files_bytes(&self.cfg.dir.join("outbox"));
        crate::room::DiskReport {
            total: space.map(|s| s.total),
            available: space.map(|s| s.available),
            floor: space.map(|_| b.floor),
            sized_to: b.disk_total,
            state,
            blobs: Part {
                bytes: self.core.blobs.stats().1,
                budget: Some(b.cache),
            },
            spool: Part {
                bytes: self.core.spool.stats().1,
                budget: Some(b.spool),
            },
            zipdir: Part {
                bytes: self.core.zipdir.stats().1,
                budget: Some(b.zipdir),
            },
            index_file: Part {
                bytes: index_file,
                budget: None,
            },
            outbox: Part {
                bytes: outbox.0,
                budget: Some(b.outbox_max),
            },
            outbox_listed: outbox.1,
            outbox_waiting: self.core.outbox_bytes(),
            outbox_hold: b.outbox_hold,
        }
    }

    /// A test's injected "no space" for the store's writes (`None`: off).
    #[doc(hidden)]
    pub fn set_disk_fault(&self, f: Option<crate::room::DiskFault>) {
        self.core.room.set_fault(f);
    }

    /// What the caches hold.
    pub fn cache_stats(&self) -> CacheStats {
        let (blobs, blob_bytes) = self.core.blobs.stats();
        let (blocks, block_bytes) = self.core.blocks.stats();
        let (spools, spool_bytes) = self.core.spool.stats();
        let (zipdirs, zipdir_bytes) = self.core.zipdir.stats();
        CacheStats {
            blobs,
            blob_bytes,
            zipdirs,
            zipdir_bytes,
            blocks,
            block_bytes,
            spools,
            spool_bytes,
        }
    }

    /// Run the network part of a content method on the store runtime.
    pub(crate) fn block_on<F: Future>(&self, what: &'static str, f: F) -> F::Output {
        self.block_on_as(what, None, f)
    }

    /// [`RemoteStore::block_on`] with the backend calls in `class` (`None`: the
    /// background class), or in the interactive class when the caller runs inside
    /// `bunko_store::interactive`.
    pub(crate) fn block_on_as<F: Future>(
        &self,
        what: &'static str,
        class: Option<ApiClass>,
        f: F,
    ) -> F::Output {
        debug_assert!(
            !on_store_runtime(),
            "RemoteStore::{what} called on a store runtime thread (re-entry)"
        );
        let class = if bunko_store::is_interactive() {
            Some(ApiClass::Interactive)
        } else {
            class
        };
        let f = async move {
            match class {
                Some(c) => governor::scoped(c, f).await,
                None => f.await,
            }
        };
        let h = &self.handle;
        match catch_unwind(AssertUnwindSafe(move || h.block_on(f))) {
            Ok(v) => v,
            Err(p) => {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_default();
                if msg.contains("runtime from within a runtime") {
                    panic!("RemoteStore::{what} {IN_ASYNC_TASK}");
                }
                resume_unwind(p)
            }
        }
    }

    pub(crate) fn arc(&self) -> Arc<RemoteStore<B>> {
        self.me
            .upgrade()
            .expect("a RemoteStore method runs while the store lives")
    }

    /// `p` as a library path: under the root, normal UTF-8 segments only.
    pub(crate) fn rel(&self, p: &Path) -> io::Result<RelPath> {
        let rest = p.strip_prefix(&self.cfg.root).map_err(|_| not_found(p))?;
        let mut rel = RelPath::root();
        for c in rest.components() {
            match c {
                Component::Normal(s) => {
                    let s = s.to_str().ok_or_else(|| not_found(p))?;
                    rel.push_checked(s).map_err(|_| not_found(p))?;
                }
                Component::CurDir => {}
                _ => return Err(not_found(p)),
            }
        }
        Ok(rel)
    }

    /// [`Self::rel`] of an entry about to be made at `p`: a name that no entry is shown
    /// under is one the storage does not take (400), not a missing file.
    pub(crate) fn new_rel(&self, p: &Path) -> io::Result<RelPath> {
        self.rel(p).map_err(|e| {
            if p.starts_with(&self.cfg.root) {
                berr_to_io(BErr::InvalidName)
            } else {
                e
            }
        })
    }

    pub(crate) fn lookup(&self, p: &Path) -> io::Result<Entry> {
        let rel = self.rel(p)?;
        self.core
            .index
            .lock()
            .lookup(&rel)
            .ok_or_else(|| not_found(p))
    }

    pub(crate) fn meta(&self, e: &Entry) -> Meta {
        // A pending Deferred write shows its staged bytes (§5.2 special cases).
        if let Some(op) = e.pending_op.as_deref().and_then(|id| self.pending(id)) {
            let sha = op.sha256.map(hex::encode).unwrap_or_default();
            return Meta::Remote(RemoteMeta {
                size: op.size,
                mtime_ns: crate::names::effective_mtime_ns(
                    op.created_at,
                    self.core.caps().mtime_granularity_ns,
                    &op.op_id(),
                    &sha,
                ),
                ctime_s: op.created_at.div_euclid(1000),
                is_dir: false,
                dev: self.cfg.mount_id,
                ino: e.eid as u64,
                cver: Some(Version::new(format!("pending:{}", op.id))),
                own: true,
                sha256: op.sha256.map(|s| hex::encode(s).into()),
            });
        }
        let own = match (&e.winner_pid, &e.cver) {
            (Some(p), Some(c)) => self.core.state.is_own(p, c),
            _ => false,
        };
        Meta::Remote(RemoteMeta {
            size: e.size,
            mtime_ns: e.mtime_ns,
            ctime_s: e.created_ms.div_euclid(1000),
            is_dir: e.is_dir,
            dev: self.cfg.mount_id,
            ino: e.eid as u64,
            cver: e.cver.clone().map(Version::new),
            own,
            sha256: e.sha256.as_deref().map(Into::into),
        })
    }

    /// The live Deferred op behind a pending marker.
    pub(crate) fn pending(&self, op_id: &str) -> Option<Op> {
        let id: u64 = op_id.parse().ok()?;
        self.core
            .ops
            .lock()
            .get(&id)
            .filter(|o| o.state.live())
            .cloned()
    }

    /// The file at `p` and its indexed version.
    fn file_ver(&self, p: &Path) -> io::Result<(Entry, Ver)> {
        let rel = self.rel(p)?;
        let idx = self.core.index.lock();
        let e = idx.lookup(&rel).ok_or_else(|| not_found(p))?;
        if e.is_dir {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", p.display()),
            ));
        }
        let Some(pid) = e.winner_pid.clone() else {
            return Err(not_found(p));
        };
        let n = idx.node(&pid).ok_or_else(|| not_found(p))?;
        drop(idx);
        let v = Ver {
            pid,
            cver: n.cver,
            pin: n.pin,
            size: n.size,
            hash: n.hash,
        };
        Ok((e, v))
    }

    /// The bytes of a small file version and their sha256: the blob cache, else one
    /// pinned read (provider hash verified) that fills it.
    pub(crate) fn small_bytes(&self, v: &Ver) -> io::Result<(Vec<u8>, [u8; 32])> {
        self.small_version(v).map_err(berr_to_io)
    }

    /// [`Self::small_bytes`] with the provider's own error.
    pub(crate) fn small_version(&self, v: &Ver) -> Result<(Vec<u8>, [u8; 32]), BErr> {
        let cached = |s: &Self| {
            let sha = s.core.blobs.lookup(&v.pid, &v.cver)?;
            s.core.blobs.read(&sha).map(|d| (d, sha))
        };
        if let Some(hit) = cached(self) {
            return Ok(hit);
        }
        let _fill = self.core.fill_lock(v);
        if let Some(hit) = cached(self) {
            return Ok(hit);
        }
        let data = self.block_on("open", self.core.read_pinned(v, None))?;
        let mut h = Hasher::new(v.hash.as_ref().map(|x| x.0));
        h.update(&data);
        let sha = h.finish(v.hash.as_ref())?;
        if let Err(e) = self.core.blobs.insert(&v.pid, &v.cver, &data, sha) {
            tracing::warn!("blob cache insert: {e}");
        }
        Ok((data, sha))
    }

    /// The spool entry of `v`, pinned, starting its download when new. `wait`: block
    /// for budget (else `None` when there is no room).
    pub(crate) fn spool_for(&self, v: &Ver, wait: bool) -> io::Result<Option<SpoolPinGuard>> {
        let key = v.key();
        let core = self.core.clone();
        // A whole-file spool for a waiting caller is OCR work (`local_path`); a
        // sequential archive read spools in the background.
        let class = if wait {
            ApiClass::Ocr
        } else {
            ApiClass::Background
        };
        self.block_on_as("spool", Some(class), async move {
            let Some((pin, new)) = core.spool.admit(&key, v.size, wait).await? else {
                return Ok(None);
            };
            if new {
                let task_pin = SpoolPinGuard::clone_pin(&pin);
                // The download runs in the class of the call that started it.
                let class = governor::current_class().unwrap_or(class);
                tokio::spawn(governor::scoped(
                    class,
                    core.clone().download(task_pin, v.clone()),
                ));
            }
            Ok(Some(pin))
        })
    }
}

/// Start the marker lease once the first sync is done (§9.2), and wake the outbox
/// worker on every lease event.
async fn start_lease<B: Backend>(
    core: Arc<Core<B>>,
    cfg: RemoteStoreConfig,
    slot: Arc<OnceLock<LeaseHandle>>,
) {
    // §5.3: … → FULL_SYNC → INGEST_FACTS → CLAIM_LEASE → replay → STEADY.
    let mut adopted = core.adopted_tx.subscribe();
    if adopted.wait_for(|a| *a).await.is_err() {
        return;
    }
    if core.feed.wait_synced().await.is_err() {
        return;
    }
    let root = loop {
        let r = core.index.lock().roots().first().cloned();
        match r {
            Some(r) => break r,
            None => tokio::time::sleep(Duration::from_secs(1)).await,
        }
    };
    let inner = match SqliteLeaseStore::new(core.state.conn().clone()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("lease: state store: {e}");
            return;
        }
    };
    let store = Arc::new(StateLease {
        inner,
        state: core.state.clone(),
    });
    let mut lc = LeaseConfig::new(
        core.instance_id.clone(),
        crate::state::random_id(),
        cfg.instance_name.clone(),
        cfg.bunko_version.clone(),
    );
    // The previous runs' boot ids come from the record `Lease::new` loads, before
    // anything of this run is written; the data folder ties that record to this copy.
    let home = std::fs::canonicalize(&cfg.dir).unwrap_or_else(|_| cfg.dir.clone());
    lc.home = Some(home.to_string_lossy().into_owned());
    // Our own id is not "another store's": a fresh marker with it and an unknown boot
    // id is a copied data folder, which waits as a standby.
    lc.also_ours = cfg
        .also_ours
        .iter()
        .filter(|o| o.instance_id != core.instance_id)
        .cloned()
        .collect();
    lc.per_user_files = cfg.per_user_files.clone();
    let mega = core.caps().push && !core.caps().atomic_replace;
    lc.ttl = cfg
        .lease_ttl
        .unwrap_or(if mega { MEGA_TTL } else { DEFAULT_TTL });
    lc.heartbeat_new_node = mega;
    lc.dedup = cfg.dedup && core.caps().duplicate_names;
    // The marker follows the canonical root: readers look in `roots()[0]`.
    let index = core.index.clone();
    let mut lease = Lease::new(core.backend.clone(), root, lc, store, cfg.dir.join("lease"))
        .following(Arc::new(move || index.lock().roots()));
    if let Some(sink) = &core.series_queue {
        // The marker carries the queue's hold and work clock (queue file v2 §6.8).
        lease = lease.with_marker_block(sink.clone());
    }
    let _ = core.fence.set(lease.fence());
    let handle = lease.spawn();
    if let (Some(sink), Some(fence)) = (&core.series_queue, core.fence.get()) {
        sink.set_lease(fence.clone(), handle.heartbeat_requester());
    }
    let mut events = handle.subscribe();
    let _ = slot.set(handle);
    core.wake.notify_one();
    // The other Bunko the log last named: one line per standby episode, not per retry.
    let mut named: Option<String> = None;
    while events.changed().await.is_ok() {
        let event = events.borrow().clone();
        match &event {
            LeaseEvent::Standby { holder } | LeaseEvent::Lost { holder } => {
                if named.as_deref() != Some(holder.instance_id.as_str()) {
                    named = Some(holder.instance_id.clone());
                    tracing::warn!(
                        "Another Bunko (\"{}\", last seen {}) is using this library; this one \
                         writes nothing to it. To use this one instead: admin page → Storage → \
                         Use this computer instead.",
                        if holder.instance_name.is_empty() {
                            &holder.instance_id
                        } else {
                            &holder.instance_name
                        },
                        holder.heartbeat_at
                    );
                }
            }
            LeaseEvent::Acquired => {
                named = None;
                // A choice to leave the library to another Bunko ends once this one
                // holds it again.
                if core
                    .state
                    .meta_get("lease_left_to")
                    .is_some_and(|v| !v.is_empty())
                {
                    let _ = core.state.meta_set("lease_left_to", "");
                }
            }
            _ => {}
        }
        let lost = matches!(event, LeaseEvent::Standby { .. } | LeaseEvent::Lost { .. });
        if lost {
            // Queued status-file ops are dropped on lease loss (§5.10).
            let status: Vec<Op> = core
                .ops
                .lock()
                .values()
                .filter(|o| o.origin == bunko_store::Origin::Status && o.state.live())
                .cloned()
                .collect();
            for mut o in status {
                core.finish(&mut o, crate::outbox::OpState::Superseded);
            }
        }
        core.wake.notify_one();
    }
}

impl<B: Backend> Drop for RemoteStore<B> {
    fn drop(&mut self) {
        // Safe in any context, async included; the feed is crash-safe.
        self.core.gov.flush_log();
        self.merge.stop();
        self.core.closing.store(true, Ordering::Release);
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
        self.events.close();
    }
}

impl<B: Backend> LibraryStore for RemoteStore<B> {
    fn root(&self) -> &Path {
        &self.cfg.root
    }

    fn caps(&self) -> Caps {
        Caps {
            remote: true,
            symlinks: false,
            local_paths: false,
            atomic_replace: self.core.caps().atomic_replace,
            server_copy: self.core.caps().server_copy,
            trash_on_delete: true,
            content_versions: self.core.caps().content_versions,
        }
    }

    fn health(&self) -> Health {
        // The governor's view first: no credentials, a hard stop, a pause.
        let gov = self.core.gov.health();
        if let Some(h @ (Health::NeedsReauth | Health::Blocked(_))) = &gov {
            return h.clone();
        }
        if self.core.feed.state() == EngineState::NeedsReauth {
            return Health::NeedsReauth;
        }
        if let Some(h) = gov {
            return h;
        }
        if self.core.adopting.load(Ordering::Acquire) {
            // INGEST_FACTS: part of the first sync.
            return Health::Syncing { done: 0, total: 0 };
        }
        if let Some(l) = self.lease.get()
            && let LeaseEvent::Standby { holder } | LeaseEvent::Lost { holder } = l.event()
            && self.core.feed.state() == EngineState::Steady
        {
            return Health::LeaseHeld {
                by: if holder.instance_name.is_empty() {
                    holder.instance_id.clone()
                } else {
                    holder.instance_name.clone()
                },
            };
        }
        match self.core.feed.state() {
            EngineState::Steady => Health::Online,
            EngineState::FullSync { done, total } => Health::Syncing {
                done,
                total: total.unwrap_or(0),
            },
            EngineState::Init | EngineState::LocateRoots => Health::Syncing { done: 0, total: 0 },
            EngineState::Suspect { .. } => Health::Suspect,
            EngineState::Offline => Health::Offline,
            EngineState::NeedsReauth => Health::NeedsReauth,
        }
    }

    fn metadata(&self, p: &Path) -> io::Result<Meta> {
        match self.lookup(p) {
            Ok(e) => Ok(self.meta(&e)),
            Err(e) => match self.staging_file(p) {
                Some(local) => std::fs::metadata(local).map(Meta::Std),
                None => Err(e),
            },
        }
    }

    fn symlink_metadata(&self, p: &Path) -> io::Result<Meta> {
        self.metadata(p)
    }

    fn read_dir(&self, p: &Path) -> io::Result<ReadDir> {
        let rel = self.rel(p)?;
        let children = {
            let idx = self.core.index.lock();
            let e = idx.lookup(&rel).ok_or_else(|| not_found(p))?;
            if !e.is_dir {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{} is not a directory", p.display()),
                ));
            }
            idx.children(e.eid)
        };
        let mut out: Vec<io::Result<DirEntry>> = children
            .iter()
            .map(|c| {
                Ok(DirEntry::Remote(RemoteEntry {
                    path: p.join(&c.name),
                    name: OsString::from(&c.name),
                    meta: self.meta(c),
                }))
            })
            .collect();
        // Staging files in this folder that are not (yet) published.
        let names: HashSet<&str> = children.iter().map(|c| c.name.as_str()).collect();
        let staged: Vec<(String, PathBuf)> = self
            .core
            .staging
            .lock()
            .iter()
            .filter(|(r, _)| {
                r.segments().len() == rel.segments().len() + 1
                    && r.segments().starts_with(rel.segments())
            })
            .map(|(r, f)| (r.segments().last().cloned().unwrap_or_default(), f.clone()))
            .collect();
        for (name, local) in staged {
            if names.contains(name.as_str()) {
                continue;
            }
            if let Ok(m) = std::fs::metadata(&local) {
                out.push(Ok(DirEntry::Remote(RemoteEntry {
                    path: p.join(&name),
                    name: OsString::from(&name),
                    meta: Meta::Std(m),
                })));
            }
        }
        Ok(ReadDir::Remote(out.into_iter()))
    }

    fn canonicalize(&self, p: &Path) -> io::Result<PathBuf> {
        let e = self.lookup(p)?;
        let rel = self
            .core
            .index
            .lock()
            .path_of(e.eid)
            .ok_or_else(|| not_found(p))?;
        let mut out = self.cfg.root.clone();
        for s in rel.segments() {
            out.push(s);
        }
        Ok(out)
    }

    fn read_link(&self, p: &Path) -> io::Result<PathBuf> {
        self.lookup(p)?;
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a remote library has no symlinks",
        ))
    }

    fn open(&self, p: &Path) -> io::Result<File> {
        self.guard("open");
        if let Some(f) = self.open_local(p)? {
            return Ok(f);
        }
        let (e, v) = self.file_ver(p)?;
        let meta = self.meta(&e);
        if v.size <= SMALL_MAX {
            let (data, _) = self.small_bytes(&v)?;
            Ok(File::Remote(Box::new(CachedFile::new(data, meta))))
        } else {
            Ok(File::Remote(Box::new(ArchiveFile::new(
                self.arc(),
                v,
                meta,
            ))))
        }
    }

    fn local_path(&self, p: &Path, expect: Option<&Version>) -> io::Result<LocalPath> {
        self.guard("local_path");
        if let Some(local) = self.local_bytes(p)? {
            return Ok(LocalPath::InPlace(local));
        }
        let (_, v) = self.file_ver(p)?;
        if let Some(want) = expect
            && want.as_str() != v.cver
        {
            return Err(io::Error::other(BErr::PreconditionFailed));
        }
        let pin = self.spool_for(&v, true)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::StorageFull, "the spool budget is full")
        })?;
        let entry = pin.entry.clone();
        // Until the download ended and was verified.
        let fill = self.block_on("local_path", entry.wait(u64::MAX));
        match fill.done {
            Some(Ok(())) => Ok(LocalPath::Spooled(Arc::new(pin))),
            Some(Err(e)) => Err(berr_to_io(e)),
            None => Err(io::Error::other("the spool download stopped")),
        }
    }

    fn content_sha256(&self, p: &Path) -> io::Result<Option<[u8; 32]>> {
        self.guard("content_sha256");
        if let Ok(e) = self.lookup(p)
            && let Some(op) = e.pending_op.as_deref().and_then(|id| self.pending(id))
        {
            return Ok(op.sha256);
        }
        let (_, v) = self.file_ver(p)?;
        if v.size <= SMALL_MAX {
            return self.small_bytes(&v).map(|(_, sha)| Some(sha));
        }
        // A large file: known only once a verified spool computed it.
        Ok(self
            .core
            .spool
            .attach(&v.key())
            .and_then(|pin| pin.entry.sha256.get().copied()))
    }

    fn open_with(&self, p: &Path, o: &OpenOptions) -> io::Result<File> {
        self.open_with_impl(p, o)
    }

    fn publish(&self, staged: &Path, dest: &Path, w: &WriteIntent) -> io::Result<Published> {
        self.publish_impl(staged, dest, w)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.rename_impl(from, to)
    }

    fn copy(&self, from: &Path, to: &Path) -> io::Result<u64> {
        self.copy_impl(from, to)
    }

    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.remove_impl(p, crate::write::Remove::File, &[])
    }

    fn remove_dir(&self, p: &Path) -> io::Result<()> {
        self.remove_impl(p, crate::write::Remove::EmptyDir, &[])
    }

    fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
        self.remove_impl(p, crate::write::Remove::Tree, &[])
    }

    fn remove_dir_with(&self, p: &Path, archives: &[PathBuf]) -> io::Result<()> {
        self.remove_impl(p, crate::write::Remove::Tree, archives)
    }

    fn create_dir(&self, p: &Path) -> io::Result<()> {
        self.create_dir_impl(p, false)
    }

    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.create_dir_impl(p, true)
    }

    fn watch(&self, sink: WatchSink) -> io::Result<WatchGuard> {
        let id = self.sinks.next.fetch_add(1, Ordering::Relaxed);
        self.sinks.list.lock().push((id, sink));
        Ok(WatchGuard(Box::new(SinkReg {
            sinks: Arc::downgrade(&self.sinks),
            id,
        })))
    }

    fn recently_removed(&self, p: &Path) -> Option<SystemTime> {
        self.core.feed.recently_removed(p)
    }

    fn merge_busy(&self, p: &Path) -> bool {
        RemoteStore::merge_busy(self, p)
    }

    /// A Sync write needs the lease fence open (§9.2): otherwise the error its
    /// publish would give (this Bunko still claiming, or another one holding it). A
    /// new name must be one the provider takes ([`Self::check_new_name`]).
    fn writable(&self, p: &Path) -> io::Result<()> {
        let rel = self.new_rel(p)?;
        if self.core.fence_open() {
            self.check_new_name(&rel)
        } else {
            Err(self.core.fence_refusal())
        }
    }

    /// As [`Self::writable`], but a listed name is asked about too: the caller removes
    /// its entry next.
    fn takes_name(&self, p: &Path) -> io::Result<()> {
        let rel = self.new_rel(p)?;
        if self.core.fence_open() {
            self.check_name_anew(&rel)
        } else {
            Err(self.core.fence_refusal())
        }
    }

    /// A write that waits to be sent moves as it is; anything else the provider is asked for.
    fn still_there(&self, p: &Path) -> io::Result<()> {
        let (rel, e) = (self.rel(p)?, self.lookup(p)?);
        let Some(pid) = e.winner_pid else {
            return Ok(());
        };
        let core = self.core.clone();
        self.block_on("move", async move {
            core.still_there(&rel, &pid, e.is_dir).await
        })
    }

    /// Only what the storage has is asked for: the removal itself says what else there is.
    fn removable(&self, p: &Path) -> io::Result<()> {
        let Some(pid) = self.lookup(p).ok().and_then(|e| e.winner_pid) else {
            return Ok(());
        };
        self.block_on("removable", self.core.removable(&pid))
            .map_err(berr_to_io)
    }

    /// A name that no entry is shown under is no entry's.
    fn has_any(&self, paths: &[PathBuf]) -> io::Result<bool> {
        let rels: Vec<RelPath> = paths.iter().filter_map(|p| self.rel(p).ok()).collect();
        let core = self.core.clone();
        let has = self.block_on("has_any", async move { core.has_any(&rels).await });
        if !matches!(has, Ok(false)) {
            self.core.feed.look_again();
        }
        has.map_err(berr_to_io)
    }

    /// Room for `len` bytes above the free-space floor, after evicting the spool and
    /// the blobs: a PUT that states its length is refused (507) before its body. A
    /// length the disk could not hold above its floor even empty is refused before
    /// anything is evicted.
    fn room_for(&self, p: &Path, len: u64) -> io::Result<()> {
        self.rel(p)?;
        if !self.core.room.never_fits(len) && self.core.room.make(len, None) {
            Ok(())
        } else {
            Err(bunko_store::local_disk_full(format!(
                "not enough free disk space on the server for {len} bytes: it keeps {} bytes free",
                self.core.room.floor
            )))
        }
    }

    /// The fence is shut because this Bunko is still claiming the library (§9.2): its
    /// first sync, or the claim's marker write.
    fn claiming(&self) -> bool {
        self.core.claiming()
    }

    fn claims_held(&self) -> Option<&'static str> {
        RemoteStore::claims_held(self)
    }

    fn case_winner(&self, parent: &Path, fold: &str) -> Option<String> {
        let rel = self.rel(parent).ok()?;
        let idx = self.core.index.lock();
        let e = idx.lookup(&rel).filter(|e| e.is_dir)?;
        idx.variants(e.eid, &crate::names::fold(fold))
            .into_iter()
            .next()
            .map(|v| v.name)
    }

    fn folded_child(&self, parent: &Path, fold: &str, top_reserved: bool) -> FoldedChild {
        let Ok(rel) = self.rel(parent) else {
            return FoldedChild::Fallback;
        };
        let is_root = rel.is_root();
        if top_reserved && is_root && bunko_core::reader_tree::is_per_user_root_name(fold) {
            return FoldedChild::Missing;
        }
        let idx = self.core.index.lock();
        let Some(parent_eid) = idx.dir_eid(&rel) else {
            return FoldedChild::Fallback;
        };
        let Some(mut rows) = idx.folded_children_limited(parent_eid, fold, 2) else {
            return FoldedChild::Fallback;
        };
        if rows.len() > 1 || rows.first().is_some_and(|(_, _, has_pending)| *has_pending) {
            return FoldedChild::Fallback;
        }
        // Check staging under the same index lock so staged files neither disappear nor
        // mask a collision with an indexed entry.
        let staging = self.core.staging.lock();
        if !staging.is_empty() {
            let parent_segs = rel.segments();
            for r in staging.keys() {
                let segs = r.segments();
                if segs.len() == parent_segs.len() + 1 && segs.starts_with(parent_segs) {
                    let stage_name = &segs[parent_segs.len()];
                    if crate::names::fold(stage_name) == fold {
                        return FoldedChild::Fallback;
                    }
                }
            }
        }
        drop(staging);
        drop(idx);
        match rows.pop() {
            None => FoldedChild::Missing,
            Some((name, is_dir, _)) => FoldedChild::Unique { name, is_dir },
        }
    }

    /// The change feed's poll cadence (§5.3): a bridge request, OCR work or a
    /// reader's direct write keeps it at the active interval for five minutes.
    fn note_activity(&self, why: bunko_store::Activity) {
        self.core.feed.note_activity(why);
    }

    fn look_again(&self) {
        self.core.feed.look_again();
    }

    fn moving(&self) -> HashMap<PathBuf, PathBuf> {
        // Who is told of the changes, one after the other: the move that is told now is over.
        let told = std::thread::current().id() == self.events.thread;
        let mut moves = self.core.feed.moving(!told).unwrap_or_else(|e| {
            tracing::warn!("the moves in the storage that wait: {e}");
            // Nobody can say: it can be anything here.
            HashMap::from([(self.root().into(), self.root().into())])
        });
        // After the feed's queue: from there they come here.
        moves.extend(self.hooks.moving.lock().iter().cloned());
        if told {
            // And those behind it have not happened yet.
            moves.iter_mut().for_each(|(was, now)| now.clone_from(was));
        }
        moves
    }
}
