//! The staged pipeline: bounded queues between pools of OS threads, with the counters
//! the congestion readout needs (0.5.2 `StageQueue` / `Pipeline._run_pooled`, spec
//! ocr-scheduling §21.1).
//!
//! Queues are `in-><first>`, `<stage>-><next>`, ..., `<last>->out`. A stage worker
//! loops: take an item (time spent waiting = *starved*), run the stage (= *busy*),
//! hand it on (time spent waiting for room = *blocked*). Each queue integrates its
//! depth over time, so `mean_depth = depth_seconds / elapsed`. Counters are
//! cumulative for the life of the pipeline (one session); a volume's window is
//! `report().since(mark)`.
//!
//! Capacity is memory: an item can hold a decoded page (~14 MB), so queues are a
//! handful of slots, not buffers.

use std::collections::{BTreeMap, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bunko_processor::{PipelineReport, QueueReport, StageReport};
use parking_lot::{Condvar, Mutex};

/// Monotonic clock for pipeline accounting and live tuning. Production uses
/// [`SystemClock`]; tests inject a fake clock for deterministic runs without sleeps.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// Real monotonic clock anchored at creation time.
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
        })
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

struct QState<T> {
    items: VecDeque<T>,
    finished: bool,
    closed: bool,
    max_depth: u32,
    puts: u64,
    gets: u64,
    blocked_seconds: f64,
    blocked_events: u64,
    starved_seconds: f64,
    starved_events: u64,
    depth_seconds: f64,
    last_change: Duration,
    #[cfg(test)]
    waiting_producers: usize,
    #[cfg(test)]
    waiting_consumers: usize,
}

impl<T> QState<T> {
    fn accrue(&mut self, now: Duration) {
        let dt = now.saturating_sub(self.last_change).as_secs_f64();
        if dt > 0.0 {
            self.depth_seconds += self.items.len() as f64 * dt;
            self.last_change = now;
        }
    }
}

/// A bounded FIFO with blocking put/get and congestion counters.
pub struct Queue<T> {
    name: String,
    capacity: usize,
    clock: Arc<dyn Clock>,
    state: Mutex<QState<T>>,
    /// Producers wait here for room, consumers for work: two conditions on one lock.
    room: Condvar,
    work: Condvar,
}

impl<T> Queue<T> {
    pub fn new(name: impl Into<String>, capacity: u32) -> Self {
        Self::with_clock(name, capacity, SystemClock::new())
    }

    pub fn with_clock(name: impl Into<String>, capacity: u32, clock: Arc<dyn Clock>) -> Self {
        let started = clock.now();
        Self {
            name: name.into(),
            capacity: capacity.max(1) as usize,
            clock,
            state: Mutex::new(QState {
                items: VecDeque::new(),
                finished: false,
                closed: false,
                max_depth: 0,
                puts: 0,
                gets: 0,
                blocked_seconds: 0.0,
                blocked_events: 0,
                starved_seconds: 0.0,
                starved_events: 0,
                depth_seconds: 0.0,
                last_change: started,
                #[cfg(test)]
                waiting_producers: 0,
                #[cfg(test)]
                waiting_consumers: 0,
            }),
            room: Condvar::new(),
            work: Condvar::new(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    #[cfg(test)]
    fn wait_waiting_consumers(&self, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if self.state.lock().waiting_consumers >= expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} waiting consumers on {}",
                self.name
            );
            std::thread::yield_now();
        }
    }

    #[cfg(test)]
    fn wait_waiting_producers(&self, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if self.state.lock().waiting_producers >= expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {expected} waiting producers on {}",
                self.name
            );
            std::thread::yield_now();
        }
    }

    /// Hand an item on, waiting for room. Gives it back once the queue is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        let mut s = self.state.lock();
        if s.items.len() >= self.capacity && !s.closed {
            let started = self.clock.now();
            #[cfg(test)]
            {
                s.waiting_producers += 1;
            }
            while s.items.len() >= self.capacity && !s.closed {
                self.room.wait(&mut s);
            }
            #[cfg(test)]
            {
                s.waiting_producers -= 1;
            }
            s.blocked_seconds += self.clock.now().saturating_sub(started).as_secs_f64();
            s.blocked_events += 1;
        }
        if s.closed {
            return Err(item);
        }
        s.accrue(self.clock.now());
        s.items.push_back(item);
        s.puts += 1;
        s.max_depth = s.max_depth.max(s.items.len() as u32);
        self.work.notify_one();
        Ok(())
    }

    /// Shared locked pop helper: accrues depth over the preceding interval BEFORE
    /// removing the head item so `depth_seconds` is never undercounted.
    fn pop_ready(&self, s: &mut QState<T>) -> Option<T> {
        if s.items.is_empty() {
            return None;
        }
        s.accrue(self.clock.now());
        let item = s.items.pop_front()?;
        s.gets += 1;
        self.room.notify_one();
        Some(item)
    }

    /// Wait on `work` while the queue is empty, open, and `admitted()` holds, then pop.
    /// Returns `(item, waited_seconds)` where `waited_seconds` is measured after any idle
    /// hook (matching trunk's wait boundary).
    fn wait_and_pop(
        &self,
        mut s: parking_lot::MutexGuard<'_, QState<T>>,
        admitted: &impl Fn() -> bool,
    ) -> Dequeue<T> {
        if s.closed {
            return Dequeue::Done;
        }
        if !admitted() {
            if !s.items.is_empty() {
                self.work.notify_one();
            }
            return Dequeue::Retired;
        }
        if let Some(item) = self.pop_ready(&mut s) {
            return Dequeue::Item(item, 0.0);
        }
        if s.finished {
            return Dequeue::Done;
        }
        let mut waited_seconds = 0.0;
        let mut waited = false;
        let mut started = Duration::ZERO;
        while s.items.is_empty() && !s.finished && !s.closed && admitted() {
            if !waited {
                started = self.clock.now();
                waited = true;
                #[cfg(test)]
                {
                    s.waiting_consumers += 1;
                }
            }
            self.work.wait(&mut s);
        }
        if waited {
            #[cfg(test)]
            {
                s.waiting_consumers -= 1;
            }
            waited_seconds = self.clock.now().saturating_sub(started).as_secs_f64();
            s.starved_seconds += waited_seconds;
            s.starved_events += 1;
        }
        if s.closed {
            return Dequeue::Done;
        }
        if !admitted() {
            if !s.items.is_empty() {
                self.work.notify_one();
            }
            return Dequeue::Retired;
        }
        match self.pop_ready(&mut s) {
            Some(item) => Dequeue::Item(item, waited_seconds),
            None => Dequeue::Done,
        }
    }

    /// Wake every waiting consumer so it can recheck admission or shutdown.
    fn wake_consumers(&self) {
        let _s = self.state.lock();
        self.work.notify_all();
    }

    /// The next item, waiting for one; `None` once finished and empty, or closed.
    pub fn get(&self) -> Option<T> {
        let s = self.state.lock();
        match self.wait_and_pop(s, &|| true) {
            Dequeue::Item(item, _) => Some(item),
            Dequeue::Retired | Dequeue::Done => None,
        }
    }

    /// Dequeue the next item while `admitted()` remains true, taking ready work under a
    /// single lock acquisition. Only when the queue is empty and open does this release
    /// the lock, run `on_before_wait` (e.g. thread-cache release), then reacquire and
    /// wait in the predicate loop.
    fn get_admitted_with_idle_hook(
        &self,
        admitted: impl Fn() -> bool,
        mut on_before_wait: impl FnMut(),
    ) -> Dequeue<T> {
        let mut s = self.state.lock();
        if s.closed {
            return Dequeue::Done;
        }
        if !admitted() {
            if !s.items.is_empty() {
                self.work.notify_one();
            }
            return Dequeue::Retired;
        }
        if let Some(item) = self.pop_ready(&mut s) {
            return Dequeue::Item(item, 0.0);
        }
        if s.finished {
            return Dequeue::Done;
        }
        drop(s);
        on_before_wait();
        let s = self.state.lock();
        self.wait_and_pop(s, &admitted)
    }

    /// No more items will be put; consumers leave once it is empty.
    pub fn finish(&self) {
        self.state.lock().finished = true;
        self.work.notify_all();
    }

    /// Tear down: drop what is held (outside the queue lock) and wake every waiter.
    pub fn close(&self) {
        let dropped = {
            let mut s = self.state.lock();
            s.closed = true;
            s.accrue(self.clock.now());
            let dropped = std::mem::take(&mut s.items);
            self.room.notify_all();
            self.work.notify_all();
            dropped
        };
        drop(dropped);
    }

    pub fn report(&self, elapsed: f64) -> QueueReport {
        let mut s = self.state.lock();
        let now = self.clock.now();
        self.report_locked(&mut s, now, elapsed)
    }

    fn report_locked(&self, s: &mut QState<T>, now: Duration, elapsed: f64) -> QueueReport {
        s.accrue(now);
        QueueReport {
            name: self.name.clone(),
            capacity: self.capacity as u32,
            depth: s.items.len() as u32,
            max_depth: s.max_depth,
            mean_depth: if elapsed > 0.0 {
                s.depth_seconds / elapsed
            } else {
                0.0
            },
            depth_seconds: s.depth_seconds,
            puts: s.puts,
            gets: s.gets,
            blocked_seconds: s.blocked_seconds,
            blocked_events: s.blocked_events,
            starved_seconds: s.starved_seconds,
            starved_events: s.starved_events,
        }
    }
}

#[derive(Debug)]
enum Dequeue<T> {
    Item(T, f64),
    Retired,
    Done,
}

/// A stage function: one item in, one item out. Failures travel inside the item.
pub type StageFn<T> = Arc<dyn Fn(T) -> T + Send + Sync>;

/// What a stage function does when it panics: turn the item into a failed one.
pub type PanicFn<T> = Arc<dyn Fn(String) -> Option<T> + Send + Sync>;

/// Injectable worker thread spawner (defaults to `std::thread::Builder`).
pub type SpawnFn = Arc<
    dyn Fn(String, Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<JoinHandle<()>>
        + Send
        + Sync,
>;

/// A stage to run.
pub struct StageDef<T> {
    pub key: String,
    pub name: String,
    pub device: String,
    pub device_bound: bool,
    pub workers: u32,
    /// Maximum live workers this stage may scale up to when `auto_tune` is true.
    pub ceiling: u32,
    /// Enable live online adaptive concurrency tuning for this stage.
    pub auto_tune: bool,
    /// Capacity of the queue this stage fills.
    pub capacity: u32,
    pub run: StageFn<T>,
}

/// Tuning cadence for the online adaptive concurrency controller.
#[derive(Debug, Clone, Copy)]
pub struct TuneConfig {
    /// Minimum useful items completed in a window before evaluating a tuning step.
    pub min_items: u64,
    /// Minimum elapsed seconds in a window before evaluating a tuning step.
    pub min_secs: f64,
    /// Maximum idle gap (seconds) between consecutive outputs before resetting a window.
    pub max_idle_gap: f64,
}

impl Default for TuneConfig {
    fn default() -> Self {
        Self {
            min_items: 16,
            min_secs: 4.0,
            max_idle_gap: 4.0,
        }
    }
}

/// Process-scoped host CPU and memory pressure reading consulted before widening a stage.
///
/// Every field is required to allow widening: missing, non-finite or stale readings fail
/// closed so platforms or containers without trusted scoped metrics stay fixed-width.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResourceSnapshot {
    /// Scoped CPU pressure (0.0..=1.0; max of host and process cgroup PSI `some avg10`).
    pub cpu_pressure: Option<f64>,
    /// Effective available memory in MiB (min of host `MemAvailable` and all limiting
    /// process cgroup ancestors' remaining headroom).
    pub available_memory_mb: Option<f64>,
    /// Process resident memory (RSS) in MiB.
    pub rss_mb: Option<f64>,
    /// Effective memory ceiling in MiB (min of host `MemTotal` and all limiting process
    /// cgroup ancestors' memory limits).
    pub total_memory_mb: Option<f64>,
    /// Pipeline monotonic clock timestamp when this reading was captured (`None` fails
    /// closed).
    pub captured_at: Option<Duration>,
}

/// Limits that prevent live tuning from widening when the host or container is under CPU
/// or memory pressure, or when scoped pressure readings are unavailable or stale.
#[derive(Debug, Clone, Copy)]
pub struct ResourceLimits {
    /// Do not widen when CPU pressure is at or above this share (0.0..=1.0).
    pub max_cpu_pressure: f64,
    /// Minimum effective available memory (MiB) required before widening.
    pub min_available_memory_mb: f64,
    /// Optional hard cap on process RSS (MiB) before widening.
    pub max_rss_mb: Option<f64>,
    /// Do not widen when `rss_mb / total_memory_mb` is at or above this share.
    pub max_rss_fraction: f64,
    /// Maximum age of a pressure sample before it is treated as stale and fails closed.
    pub max_sample_age: Duration,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_cpu_pressure: 0.6,
            min_available_memory_mb: 512.0,
            max_rss_mb: None,
            max_rss_fraction: 0.75,
            max_sample_age: Duration::from_secs(10),
        }
    }
}

impl ResourceLimits {
    /// Return `true` only when every required scoped reading is present, finite, fresh
    /// relative to `now`, and strictly within all CPU and memory bounds.
    pub fn allows_widen(&self, snap: &ResourceSnapshot, now: Duration) -> bool {
        let (Some(psi), Some(avail), Some(rss), Some(total), Some(captured_at)) = (
            snap.cpu_pressure,
            snap.available_memory_mb,
            snap.rss_mb,
            snap.total_memory_mb,
            snap.captured_at,
        ) else {
            return false;
        };
        if !psi.is_finite()
            || !avail.is_finite()
            || !rss.is_finite()
            || !total.is_finite()
            || psi < 0.0
            || avail < 0.0
            || rss < 0.0
            || total <= 0.0
        {
            return false;
        }
        if captured_at > now || now.saturating_sub(captured_at) > self.max_sample_age {
            return false;
        }
        if psi >= self.max_cpu_pressure {
            return false;
        }
        if avail < self.min_available_memory_mb {
            return false;
        }
        if let Some(cap) = self.max_rss_mb
            && rss >= cap
        {
            return false;
        }
        if rss / total >= self.max_rss_fraction {
            return false;
        }
        true
    }
}

fn parse_psi_some_avg10(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    let value = line
        .split_whitespace()
        .find_map(|part| part.strip_prefix("avg10="))?;
    let avg: f64 = value.parse().ok()?;
    if avg.is_finite() && avg >= 0.0 {
        Some((avg / 100.0 * 1000.0).round() / 1000.0)
    } else {
        None
    }
}

/// Join a cgroup relative path (e.g. `"/kubepods.slice/pod1"`) onto `root`, rejecting any
/// `..` or prefix component so traversal stays strictly inside `root`.
fn safe_cgroup_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let trimmed = rel.trim().trim_start_matches('/');
    let mut out = root.to_path_buf();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

/// Read Linux host + process-scoped cgroup v2/v1 CPU and memory metrics rooted at
/// `proc_root` (`/proc`) and `cgroup_root` (`/sys/fs/cgroup`), stamped with `now`.
pub(crate) fn read_linux_resource_snapshot(
    proc_root: &Path,
    cgroup_root: &Path,
    now: Duration,
) -> ResourceSnapshot {
    const MIB: f64 = 1024.0 * 1024.0;
    // cgroup v1 uses a large sentinel (~PAGE_ALIGN(LLONG_MAX)) to mean unlimited.
    const V1_UNLIMITED_THRESHOLD: u64 = 1u64 << 60;

    let kb_to_mb = |kb: u64| kb as f64 / 1024.0;
    let parse_kb = |text: &str, key: &str| -> Option<u64> {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
    };
    let meminfo = std::fs::read_to_string(proc_root.join("meminfo")).ok();
    let status = std::fs::read_to_string(proc_root.join("self/status")).ok();
    let mut total = meminfo
        .as_deref()
        .and_then(|m| parse_kb(m, "MemTotal:"))
        .map(kb_to_mb);
    let mut avail = meminfo
        .as_deref()
        .and_then(|m| parse_kb(m, "MemAvailable:"))
        .map(kb_to_mb);
    let rss = status
        .as_deref()
        .and_then(|s| parse_kb(s, "VmRSS:"))
        .map(kb_to_mb);
    let mut cpu_pressure = std::fs::read_to_string(proc_root.join("pressure/cpu"))
        .ok()
        .as_deref()
        .and_then(parse_psi_some_avg10);

    let apply_mem_limit =
        |total: &mut Option<f64>, avail: &mut Option<f64>, limit: u64, used: u64| {
            let limit_mb = limit as f64 / MIB;
            let left_mb = limit.saturating_sub(used) as f64 / MIB;
            *total = Some(total.map_or(limit_mb, |t| t.min(limit_mb)));
            *avail = Some(avail.map_or(left_mb, |a| a.min(left_mb)));
        };
    let apply_mem_high = |avail: &mut Option<f64>, high: u64, used: u64| {
        let left_mb = high.saturating_sub(used) as f64 / MIB;
        *avail = Some(avail.map_or(left_mb, |a| a.min(left_mb)));
    };

    if let Ok(cgroup_text) = std::fs::read_to_string(proc_root.join("self/cgroup")) {
        let mut v2_rel: Option<&str> = None;
        let mut v1_mem_rel: Option<&str> = None;
        for line in cgroup_text.lines() {
            let mut parts = line.splitn(3, ':');
            let (Some(hier), Some(ctrls), Some(path)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if hier == "0" && ctrls.is_empty() {
                v2_rel = Some(path);
            } else if ctrls.split(',').any(|c| c == "memory") {
                v1_mem_rel = Some(path);
            }
        }

        // Walk cgroup v2 from this process's leaf group up through every ancestor to
        // `cgroup_root`, taking the tightest memory limit/headroom and highest CPU PSI.
        if let Some(rel) = v2_rel
            && let Some(leaf) = safe_cgroup_join(cgroup_root, rel)
        {
            let mut cur = Some(leaf.as_path());
            while let Some(dir) = cur {
                if !dir.starts_with(cgroup_root) {
                    break;
                }
                if let Ok(used_s) = std::fs::read_to_string(dir.join("memory.current"))
                    && let Ok(used) = used_s.trim().parse::<u64>()
                {
                    if let Ok(max_s) = std::fs::read_to_string(dir.join("memory.max"))
                        && let Ok(limit) = max_s.trim().parse::<u64>()
                    {
                        apply_mem_limit(&mut total, &mut avail, limit, used);
                    }
                    if let Ok(high_s) = std::fs::read_to_string(dir.join("memory.high"))
                        && let Ok(high) = high_s.trim().parse::<u64>()
                    {
                        apply_mem_high(&mut avail, high, used);
                    }
                }
                if let Ok(psi_s) = std::fs::read_to_string(dir.join("cpu.pressure"))
                    && let Some(cg_psi) = parse_psi_some_avg10(&psi_s)
                {
                    cpu_pressure = Some(cpu_pressure.map_or(cg_psi, |p| p.max(cg_psi)));
                }
                if dir == cgroup_root {
                    break;
                }
                cur = dir.parent();
            }
        }

        // Also walk cgroup v1 `memory` hierarchy when present (hybrid or legacy hosts).
        if let Some(rel) = v1_mem_rel {
            let mem_root = cgroup_root.join("memory");
            if let Some(leaf) = safe_cgroup_join(&mem_root, rel) {
                let mut cur = Some(leaf.as_path());
                while let Some(dir) = cur {
                    if !dir.starts_with(&mem_root) {
                        break;
                    }
                    if let (Ok(lim_s), Ok(use_s)) = (
                        std::fs::read_to_string(dir.join("memory.limit_in_bytes")),
                        std::fs::read_to_string(dir.join("memory.usage_in_bytes")),
                    ) && let (Ok(limit), Ok(used)) =
                        (lim_s.trim().parse::<u64>(), use_s.trim().parse::<u64>())
                        && limit < V1_UNLIMITED_THRESHOLD
                    {
                        apply_mem_limit(&mut total, &mut avail, limit, used);
                    }
                    if dir == mem_root {
                        break;
                    }
                    cur = dir.parent();
                }
            }
        }
    }

    ResourceSnapshot {
        cpu_pressure,
        available_memory_mb: avail,
        rss_mb: rss,
        total_memory_mb: total,
        captured_at: Some(now),
    }
}

/// Read the current process-scoped CPU pressure and memory headroom stamped with `clock`.
///
/// - **Linux:** reads `/proc/meminfo`, `/proc/self/status` (`VmRSS`), `/proc/pressure/cpu`,
///   and walks this process's cgroup v2/v1 ancestors from `/proc/self/cgroup` under
///   `/sys/fs/cgroup` (`memory.max`, `memory.high`, `memory.current`, `cpu.pressure`, and
///   v1 `memory.limit_in_bytes` / `memory.usage_in_bytes`).
/// - **Windows / macOS / other OSes:** returns `None` fields (no scoped CPU pressure
///   reading available), which fail closed in [`ResourceLimits::allows_widen`] so live
///   widening does not run on unmonitored platforms.
pub fn host_resource_snapshot(clock: &dyn Clock) -> ResourceSnapshot {
    let now = clock.now();
    #[cfg(target_os = "linux")]
    {
        read_linux_resource_snapshot(Path::new("/proc"), Path::new("/sys/fs/cgroup"), now)
    }
    #[cfg(not(target_os = "linux"))]
    {
        ResourceSnapshot {
            cpu_pressure: None,
            available_memory_mb: None,
            rss_mb: None,
            total_memory_mb: None,
            captured_at: Some(now),
        }
    }
}

/// Classifies whether a finished output item is a useful completed page (not failed or
/// cancelled).
pub type UsefulFn<T> = Arc<dyn Fn(&T) -> bool + Send + Sync>;

/// Reads host CPU and memory pressure before widening a stage.
pub type ResourceProbeFn = Arc<dyn Fn() -> ResourceSnapshot + Send + Sync>;

/// Optional pipeline knobs: clock, tuning cadence, resource limits and test hooks.
pub struct PipelineOptions<T> {
    pub clock: Arc<dyn Clock>,
    pub tune: TuneConfig,
    pub resource_limits: ResourceLimits,
    pub resource_probe: Option<ResourceProbeFn>,
    /// Classifies whether an output item is a useful completed page (not failed/cancelled).
    pub is_useful: Option<UsefulFn<T>>,
    pub spawn_fn: Option<SpawnFn>,
    /// Allow manual `set_stage_workers` resizing (and integrated active-worker accounting
    /// from t=0) even when no stage enables `auto_tune`. Fixed-width sessions leave this
    /// false so counters and wire shape match trunk identically.
    pub live_widths: bool,
    #[cfg(test)]
    pub(crate) before_report_lock: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<T> Default for PipelineOptions<T> {
    fn default() -> Self {
        Self {
            clock: SystemClock::new(),
            tune: TuneConfig::default(),
            resource_limits: ResourceLimits::default(),
            resource_probe: None,
            is_useful: None,
            spawn_fn: None,
            live_widths: false,
            #[cfg(test)]
            before_report_lock: None,
        }
    }
}

fn default_spawn(
    name: String,
    f: Box<dyn FnOnce() + Send + 'static>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name).spawn(f)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerPhase {
    Parked,
    Starved,
    Busy,
    Blocked,
}

struct StageAccounting {
    items: u64,
    busy: f64,
    blocked: f64,
    starved: f64,
    worker_seconds: f64,
    starved_workers: u32,
    busy_workers: u32,
    blocked_workers: u32,
    last_at: Duration,
}

impl StageAccounting {
    fn new(initial: u32, started: Duration, live: bool) -> Self {
        Self {
            items: 0,
            busy: 0.0,
            blocked: 0.0,
            starved: 0.0,
            worker_seconds: 0.0,
            starved_workers: if live { initial } else { 0 },
            busy_workers: 0,
            blocked_workers: 0,
            last_at: started,
        }
    }

    fn active_workers(&self) -> u32 {
        self.starved_workers + self.busy_workers + self.blocked_workers
    }

    /// Integrate ongoing active worker phases up to `now` without double counting.
    fn accrue(&mut self, now: Duration) {
        let dt = now.saturating_sub(self.last_at).as_secs_f64();
        if dt > 0.0 {
            self.starved += f64::from(self.starved_workers) * dt;
            self.busy += f64::from(self.busy_workers) * dt;
            self.blocked += f64::from(self.blocked_workers) * dt;
            self.worker_seconds += f64::from(self.active_workers()) * dt;
            self.last_at = now;
        }
    }

    fn transition(&mut self, now: Duration, from: WorkerPhase, to: WorkerPhase, count_item: bool) {
        self.accrue(now);
        match from {
            WorkerPhase::Parked => {}
            WorkerPhase::Starved => self.starved_workers = self.starved_workers.saturating_sub(1),
            WorkerPhase::Busy => self.busy_workers = self.busy_workers.saturating_sub(1),
            WorkerPhase::Blocked => self.blocked_workers = self.blocked_workers.saturating_sub(1),
        }
        match to {
            WorkerPhase::Parked => {}
            WorkerPhase::Starved => self.starved_workers += 1,
            WorkerPhase::Busy => self.busy_workers += 1,
            WorkerPhase::Blocked => self.blocked_workers += 1,
        }
        if count_item {
            self.items += 1;
        }
    }
}

#[derive(Default, Clone, Copy)]
struct AccountingSnap {
    busy: f64,
    blocked: f64,
    starved: f64,
    worker_seconds: f64,
}

impl StageAccounting {
    fn snapshot(&mut self, now: Duration) -> AccountingSnap {
        self.accrue(now);
        AccountingSnap {
            busy: self.busy,
            blocked: self.blocked,
            starved: self.starved,
            worker_seconds: self.worker_seconds,
        }
    }
}

struct StageInfo {
    key: String,
    name: String,
    device: String,
    device_bound: bool,
    initial_workers: u32,
    target_workers: AtomicU32,
    ceiling: u32,
    auto_tune: bool,
    live_accounting: bool,
    closed: AtomicBool,
    gate: Mutex<()>,
    gate_cv: Condvar,
    accounting: Mutex<StageAccounting>,
}

fn is_admitted(info: &StageInfo, worker_id: u32) -> bool {
    !info.closed.load(Ordering::Acquire) && worker_id < info.target_workers.load(Ordering::Acquire)
}

struct StageSpawner<T: Send + 'static> {
    thread_prefix: String,
    spawned: u32,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
}

struct Lifecycle<T: Send + 'static> {
    closed: bool,
    spawners: Vec<StageSpawner<T>>,
}

/// Tracks total in-flight items across the pipeline and per-stage active item generations
/// so probes never measure old-width backlog and idle drains are detected immediately.
struct GenTracker {
    total_in_flight: AtomicU64,
    width_gen: Vec<AtomicU64>,
    in_flight_by_gen: Vec<Mutex<BTreeMap<u64, u64>>>,
}

impl GenTracker {
    fn new(stages: usize) -> Arc<Self> {
        Arc::new(Self {
            total_in_flight: AtomicU64::new(0),
            width_gen: (0..stages).map(|_| AtomicU64::new(0)).collect(),
            in_flight_by_gen: (0..stages).map(|_| Mutex::new(BTreeMap::new())).collect(),
        })
    }

    fn new_envelope<T>(self: &Arc<Self>, item: T) -> Envelope<T> {
        self.total_in_flight.fetch_add(1, Ordering::AcqRel);
        Envelope {
            item,
            token: GenToken {
                tracker: self.clone(),
                stage_gens: Vec::new(),
            },
        }
    }

    /// Stamp an item upon dequeue at `stage` under that stage's generation map lock so
    /// generation bumps and item admission are strictly serialized.
    fn stamp(&self, stage: usize, token: &mut GenToken) {
        let mut map = self.in_flight_by_gen[stage].lock();
        let g = self.width_gen[stage].load(Ordering::SeqCst);
        *map.entry(g).or_insert(0) += 1;
        token.stage_gens.push((stage, g));
    }

    /// Advance `stage`'s generation watermark under its map lock and return the new
    /// generation. Every item already in `stage` or downstream has `gen < returned`.
    fn bump_gen(&self, stage: usize) -> u64 {
        let _map = self.in_flight_by_gen[stage].lock();
        self.width_gen[stage].fetch_add(1, Ordering::SeqCst) + 1
    }

    /// True when no in-flight item admitted to `stage` before `settled_gen` remains
    /// anywhere in `stage` or downstream (safe under out-of-order completion).
    fn has_no_work_before(&self, stage: usize, settled_gen: u64) -> bool {
        let map = self.in_flight_by_gen[stage].lock();
        map.keys().next().is_none_or(|&min_g| min_g >= settled_gen)
    }
}

struct GenToken {
    tracker: Arc<GenTracker>,
    stage_gens: Vec<(usize, u64)>,
}

impl Drop for GenToken {
    fn drop(&mut self) {
        self.tracker.total_in_flight.fetch_sub(1, Ordering::AcqRel);
        for &(stage, g) in &self.stage_gens {
            let mut map = self.tracker.in_flight_by_gen[stage].lock();
            if let Some(cnt) = map.get_mut(&g) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    map.remove(&g);
                }
            }
        }
    }
}

struct Envelope<T> {
    item: T,
    token: GenToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeState {
    /// Waiting for `active_workers == new_w` (new worker started on widen, or every
    /// retiring worker parked on shrink).
    SettlingWidth,
    /// Waiting for every item admitted before `settled_gen` to leave the pipeline.
    DrainingOldWork { settled_gen: u64 },
    /// Measuring comparable sustained windows strictly on `gen >= settled_gen` work;
    /// requires 2 consecutive confirming windows before accepting a step.
    Measuring { confirmed_windows: u8 },
}

#[derive(Debug, Clone, Copy)]
enum TunePhase {
    /// Waiting for the first clean sustained window to discard pipeline fill.
    Warmup,
    /// Watching per-stage busy/starved/blocked ratios for bottlenecks or waste.
    Observing,
    /// Probing a +1 (`up == true`) or -1 (`up == false`) step on `stage`.
    Probe {
        stage: usize,
        prev_w: u32,
        new_w: u32,
        prev_rate: f64,
        up: bool,
        state: ProbeState,
    },
}

struct OnlineTuner {
    config: TuneConfig,
    phase: TunePhase,
    last_at: Duration,
    last_useful_out: u64,
    last_discarded_out: u64,
    last_snap: Vec<AccountingSnap>,
    backoff: Vec<u32>,
    backoff_step: Vec<u32>,
    /// Last accepted step direction (+1 or -1) per stage, to damp oscillating load.
    last_dir: Vec<Option<i8>>,
}

impl OnlineTuner {
    fn new(stages: usize, config: TuneConfig, started: Duration) -> Self {
        Self {
            config,
            phase: TunePhase::Warmup,
            last_at: started,
            last_useful_out: 0,
            last_discarded_out: 0,
            last_snap: vec![AccountingSnap::default(); stages],
            backoff: vec![0; stages],
            backoff_step: vec![2; stages],
            last_dir: vec![None; stages],
        }
    }

    fn apply_backoff(&mut self, stage: usize) {
        let step = self.backoff_step[stage];
        self.backoff[stage] = step;
        self.backoff_step[stage] = (step * 2).min(32);
    }

    fn reset_window(
        &mut self,
        now: Duration,
        useful: u64,
        discarded: u64,
        snap: Vec<AccountingSnap>,
    ) {
        self.last_at = now;
        self.last_useful_out = useful;
        self.last_discarded_out = discarded;
        self.last_snap = snap;
    }
}

struct PhaseGuard {
    info: Arc<StageInfo>,
    clock: Arc<dyn Clock>,
    phase: WorkerPhase,
}

impl PhaseGuard {
    fn new(info: Arc<StageInfo>, clock: Arc<dyn Clock>, phase: WorkerPhase) -> Self {
        Self { info, clock, phase }
    }

    fn set(&mut self, next: WorkerPhase, count_item: bool) {
        if self.phase == next && !count_item {
            return;
        }
        let mut a = self.info.accounting.lock();
        let now = self.clock.now();
        a.transition(now, self.phase, next, count_item);
        self.phase = next;
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if self.phase != WorkerPhase::Parked {
            let mut a = self.info.accounting.lock();
            let now = self.clock.now();
            a.transition(now, self.phase, WorkerPhase::Parked, false);
            self.phase = WorkerPhase::Parked;
        }
    }
}

/// A running pipeline. Items go in with [`Pipeline::put`] and come out of the last
/// queue, which the owner drains with [`Pipeline::take`].
pub struct Pipeline<T: Send + 'static> {
    queues: Vec<Arc<Queue<Envelope<T>>>>,
    stages: Vec<Arc<StageInfo>>,
    gen_tracker: Arc<GenTracker>,
    lifecycle: Mutex<Lifecycle<T>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    clock: Arc<dyn Clock>,
    started: Duration,
    live_accounting: bool,
    items_out: AtomicU64,
    useful_out: AtomicU64,
    discarded_out: AtomicU64,
    last_activity_at: Mutex<Option<Duration>>,
    discontinuity: Arc<AtomicBool>,
    drained_empty: AtomicBool,
    tune_enabled: bool,
    tune_next_item: Arc<AtomicU64>,
    tuner: Mutex<OnlineTuner>,
    resource_limits: ResourceLimits,
    resource_probe: ResourceProbeFn,
    is_useful: Option<UsefulFn<T>>,
    spawn_fn: SpawnFn,
    #[cfg(test)]
    pub(crate) before_report_lock: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl<T: Send + 'static> Pipeline<T> {
    /// Start the worker threads. `source_capacity` sizes `in-><first>`; `on_panic`
    /// rebuilds an item when a stage panics (the item itself is lost with the panic,
    /// so stage functions should not panic; this only keeps a worker alive).
    pub fn start(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
    ) -> std::io::Result<Arc<Self>> {
        Self::start_with_options(
            thread_prefix,
            defs,
            source_capacity,
            on_panic,
            PipelineOptions::default(),
        )
    }

    /// Start the worker threads using an explicit monotonic [`Clock`].
    pub fn start_with_clock(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        clock: Arc<dyn Clock>,
    ) -> std::io::Result<Arc<Self>> {
        Self::start_with_options(
            thread_prefix,
            defs,
            source_capacity,
            on_panic,
            PipelineOptions {
                clock,
                ..PipelineOptions::default()
            },
        )
    }

    /// Start the worker threads with explicit clock, tuning, resource and spawn options.
    pub fn start_with_options(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        options: PipelineOptions<T>,
    ) -> std::io::Result<Arc<Self>> {
        let clock = options.clock;
        let started = clock.now();
        let first = defs.first().map(|d| d.key.clone()).unwrap_or_default();
        let mut queues = vec![Arc::new(Queue::with_clock(
            format!("in->{first}"),
            source_capacity,
            clock.clone(),
        ))];
        for (i, d) in defs.iter().enumerate() {
            let next = defs
                .get(i + 1)
                .map(|n| n.key.clone())
                .unwrap_or_else(|| "out".into());
            queues.push(Arc::new(Queue::with_clock(
                format!("{}->{next}", d.key),
                d.capacity,
                clock.clone(),
            )));
        }
        let tune_enabled = defs.iter().any(|d| d.auto_tune);
        let live_accounting = tune_enabled || options.live_widths;
        let stages: Vec<Arc<StageInfo>> = defs
            .iter()
            .map(|d| {
                let initial = d.workers.max(1);
                let ceiling = d.ceiling.max(initial);
                Arc::new(StageInfo {
                    key: d.key.clone(),
                    name: d.name.clone(),
                    device: d.device.clone(),
                    device_bound: d.device_bound,
                    initial_workers: initial,
                    target_workers: AtomicU32::new(initial),
                    ceiling,
                    auto_tune: d.auto_tune,
                    live_accounting,
                    closed: AtomicBool::new(false),
                    gate: Mutex::new(()),
                    gate_cv: Condvar::new(),
                    accounting: Mutex::new(StageAccounting::new(initial, started, live_accounting)),
                })
            })
            .collect();
        let spawn_fn: SpawnFn = options.spawn_fn.unwrap_or_else(|| Arc::new(default_spawn));
        let resource_probe: Arc<dyn Fn() -> ResourceSnapshot + Send + Sync> = options
            .resource_probe
            .unwrap_or_else(|| Arc::new(ResourceSnapshot::default));
        let n_stages = stages.len();
        let gen_tracker = GenTracker::new(n_stages);
        let discontinuity = Arc::new(AtomicBool::new(false));
        let min_items = options.tune.min_items.max(1);
        let tune_next_item = Arc::new(AtomicU64::new(min_items));
        let pipeline = Arc::new(Self {
            queues,
            stages,
            gen_tracker: gen_tracker.clone(),
            lifecycle: Mutex::new(Lifecycle {
                closed: false,
                spawners: Vec::with_capacity(n_stages),
            }),
            threads: Mutex::new(Vec::new()),
            clock: clock.clone(),
            started,
            live_accounting,
            items_out: AtomicU64::new(0),
            useful_out: AtomicU64::new(0),
            discarded_out: AtomicU64::new(0),
            last_activity_at: Mutex::new(None),
            discontinuity: discontinuity.clone(),
            drained_empty: AtomicBool::new(false),
            tune_enabled,
            tune_next_item: tune_next_item.clone(),
            tuner: Mutex::new(OnlineTuner::new(n_stages, options.tune, started)),
            resource_limits: options.resource_limits,
            resource_probe,
            is_useful: options.is_useful,
            spawn_fn: spawn_fn.clone(),
            #[cfg(test)]
            before_report_lock: options.before_report_lock,
        });
        let mut lc = pipeline.lifecycle.lock();
        for (index, def) in defs.into_iter().enumerate() {
            let initial = def.workers.max(1);
            for w in 0..initial {
                let inq = pipeline.queues[index].clone();
                let outq = pipeline.queues[index + 1].clone();
                let info = pipeline.stages[index].clone();
                let run = def.run.clone();
                let on_panic = on_panic.clone();
                let clock = clock.clone();
                let tracker = gen_tracker.clone();
                let disc = discontinuity.clone();
                let next_item = tune_next_item.clone();
                let name = format!("{thread_prefix}-{}-{w}", def.key);
                let handle = spawn_fn(
                    name,
                    Box::new(move || {
                        worker(
                            index,
                            w,
                            WorkerPhase::Starved,
                            inq,
                            outq,
                            info,
                            run,
                            on_panic,
                            clock,
                            tracker,
                            disc,
                            next_item,
                        )
                    }),
                )?;
                pipeline.threads.lock().push(handle);
            }
            lc.spawners.push(StageSpawner {
                thread_prefix: thread_prefix.to_string(),
                spawned: initial,
                run: def.run,
                on_panic: on_panic.clone(),
            });
        }
        drop(lc);
        Ok(pipeline)
    }

    /// Resize a stage's active concurrency live, lazily spawning extra workers up to
    /// `ceiling` when widening, or retiring excess workers (and releasing their thread
    /// caches) when narrowing. Serialized with [`Pipeline::shutdown`]; a spawn failure
    /// keeps the previous width unchanged.
    pub fn set_stage_workers(&self, stage_idx: usize, workers: u32) -> Result<u32, String> {
        let Some(info) = self.stages.get(stage_idx) else {
            return Err(format!("unknown stage index {stage_idx}"));
        };
        if !self.live_accounting {
            return Err("stage width is fixed".into());
        }
        let mut lc = self.lifecycle.lock();
        if lc.closed {
            return Err("pipeline is closed".into());
        }
        let old = info.target_workers.load(Ordering::Acquire);
        let target = workers.clamp(1, info.ceiling);
        let spawner = &mut lc.spawners[stage_idx];
        while spawner.spawned < target {
            let w = spawner.spawned;
            let inq = self.queues[stage_idx].clone();
            let outq = self.queues[stage_idx + 1].clone();
            let info_c = info.clone();
            let run = spawner.run.clone();
            let on_panic = spawner.on_panic.clone();
            let clock = self.clock.clone();
            let tracker = self.gen_tracker.clone();
            let disc = self.discontinuity.clone();
            let next_item = self.tune_next_item.clone();
            let name = format!("{}-{}-{w}", spawner.thread_prefix, info.key);
            match (self.spawn_fn)(
                name,
                Box::new(move || {
                    worker(
                        stage_idx,
                        w,
                        WorkerPhase::Parked,
                        inq,
                        outq,
                        info_c,
                        run,
                        on_panic,
                        clock,
                        tracker,
                        disc,
                        next_item,
                    )
                }),
            ) {
                Ok(handle) => {
                    self.threads.lock().push(handle);
                    spawner.spawned += 1;
                }
                Err(e) => {
                    tracing::warn!(stage = %info.key, "could not spawn worker {w}: {e}");
                    // Any extra threads spawned in this call stay parked at `old`.
                    return Err(format!("could not spawn worker {w}: {e}"));
                }
            }
        }
        if target != old {
            {
                let mut a = info.accounting.lock();
                let now = self.clock.now();
                a.accrue(now);
            }
            info.target_workers.store(target, Ordering::Release);
            {
                let _g = info.gate.lock();
                info.gate_cv.notify_all();
            }
            self.queues[stage_idx].wake_consumers();
        }
        Ok(target)
    }

    /// Current target worker count of each stage.
    pub fn active_widths(&self) -> Vec<u32> {
        self.stages
            .iter()
            .map(|s| s.target_workers.load(Ordering::Acquire))
            .collect()
    }

    /// Actual non-parked worker count of each stage right now (including retiring workers
    /// still finishing an in-flight item).
    pub fn live_workers(&self) -> Vec<u32> {
        self.stages
            .iter()
            .map(|s| {
                if s.live_accounting {
                    s.accounting.lock().active_workers()
                } else {
                    s.initial_workers
                }
            })
            .collect()
    }

    /// Atomically snapshot all stage accounting counters at one consistent clock instant
    /// read inside the stage locks.
    fn snapshot_accounting(&self) -> (Duration, Vec<AccountingSnap>) {
        let mut guards: Vec<_> = self.stages.iter().map(|s| s.accounting.lock()).collect();
        let now = self.clock.now();
        let snaps = guards.iter_mut().map(|g| g.snapshot(now)).collect();
        (now, snaps)
    }

    /// Immediately invalidate any active probe (reverting its width and returning to
    /// `Warmup` with backoff). Safe to call from any thread on cancellation or external
    /// discontinuity without waiting on the output sink.
    pub fn invalidate_probe(&self) {
        if !self.tune_enabled {
            return;
        }
        self.discontinuity.store(true, Ordering::Release);
        self.tune_next_item.store(0, Ordering::Release);
        self.abort_active_probe("external invalidation");
    }

    /// Revert any active probe back to its previous width, apply backoff, and reset the
    /// controller to `Warmup`.
    fn abort_active_probe(&self, reason: &str) {
        let mut tuner = self.tuner.lock();
        let min_items = tuner.config.min_items.max(1);
        let revert = match tuner.phase {
            TunePhase::Probe { stage, prev_w, .. } => {
                tuner.apply_backoff(stage);
                Some((stage, prev_w))
            }
            TunePhase::Warmup | TunePhase::Observing => None,
        };
        tuner.phase = TunePhase::Warmup;
        self.discontinuity.store(false, Ordering::Release);
        if let Some((stage, prev_w)) = revert {
            tracing::info!(
                stage = %self.stages[stage].key,
                to = prev_w,
                reason,
                "pipeline auto-tune: reverted inconclusive probe"
            );
            drop(tuner);
            let _ = self.set_stage_workers(stage, prev_w);
            let mut tuner = self.tuner.lock();
            let (reset_at, snap) = self.snapshot_accounting();
            let u = self.useful_out.load(Ordering::Acquire);
            let d = self.discarded_out.load(Ordering::Acquire);
            tuner.reset_window(reset_at, u, d, snap);
            self.tune_next_item.store(u + min_items, Ordering::Release);
        } else {
            let (now, snap) = self.snapshot_accounting();
            let u = self.useful_out.load(Ordering::Acquire);
            let d = self.discarded_out.load(Ordering::Acquire);
            tuner.reset_window(now, u, d, snap);
            self.tune_next_item.store(u + min_items, Ordering::Release);
        }
    }

    fn maybe_tune(&self) {
        enum Action {
            None,
            Revert(usize, u32),
            ConfirmWiden {
                stage: usize,
                prev_w: u32,
                new_w: u32,
                prev_rate: f64,
                rate: f64,
            },
            CheckAndStartWiden {
                stage: usize,
                prev_w: u32,
                new_w: u32,
                prev_rate: f64,
            },
            StartProbe {
                stage: usize,
                prev_w: u32,
                new_w: u32,
                prev_rate: f64,
                up: bool,
            },
        }

        let mut tuner = self.tuner.lock();
        let useful = self.useful_out.load(Ordering::Acquire);
        let discarded = self.discarded_out.load(Ordering::Acquire);
        let had_discard = discarded > tuner.last_discarded_out;
        let had_disc = self.discontinuity.swap(false, Ordering::AcqRel);
        let drained_now = self.gen_tracker.total_in_flight.load(Ordering::Acquire) == 0;
        let in_probe = matches!(tuner.phase, TunePhase::Probe { .. });

        if had_discard || had_disc || (drained_now && !matches!(tuner.phase, TunePhase::Warmup)) {
            let reason = if had_discard {
                "discarded item"
            } else if had_disc {
                "discontinuity"
            } else {
                "pipeline drained"
            };
            drop(tuner);
            self.abort_active_probe(reason);
            return;
        }

        let min_items = tuner.config.min_items.max(1);

        // Two-step probe settlement: wait for live worker count to settle, then drain all
        // items admitted before `settled_gen` (safe under out-of-order completion) before
        // opening the first measurement window.
        if let TunePhase::Probe {
            stage,
            new_w,
            ref mut state,
            ..
        } = tuner.phase
        {
            if matches!(*state, ProbeState::SettlingWidth) {
                let live = self.stages[stage].accounting.lock().active_workers();
                if live != new_w {
                    self.tune_next_item.store(useful + 1, Ordering::Release);
                    return;
                }
                let settled_gen = self.gen_tracker.bump_gen(stage);
                *state = ProbeState::DrainingOldWork { settled_gen };
            }
            if let ProbeState::DrainingOldWork { settled_gen } = *state {
                let live = self.stages[stage].accounting.lock().active_workers();
                if live != new_w || !self.gen_tracker.has_no_work_before(stage, settled_gen) {
                    self.tune_next_item.store(useful + 1, Ordering::Release);
                    return;
                }
                // Old-width backlog has completely cleared and actual width has settled:
                // anchor the probe's measurement window strictly from this point onward.
                *state = ProbeState::Measuring {
                    confirmed_windows: 0,
                };
                let (now, snap) = self.snapshot_accounting();
                tuner.reset_window(now, useful, discarded, snap);
                self.tune_next_item
                    .store(useful + min_items, Ordering::Release);
                return;
            }
        }

        let (now, snap) = self.snapshot_accounting();
        let dt = now.saturating_sub(tuner.last_at).as_secs_f64();
        let di = useful.saturating_sub(tuner.last_useful_out);
        if di < min_items || dt < tuner.config.min_secs {
            let next = if di < min_items {
                tuner.last_useful_out + min_items
            } else {
                useful + (min_items / 2).max(1)
            };
            self.tune_next_item.store(next, Ordering::Release);
            return;
        }
        self.tune_next_item
            .store(useful + min_items, Ordering::Release);

        let target: Vec<u32> = self.active_widths();

        let mut busy_pct = Vec::with_capacity(self.stages.len());
        let mut starved_pct = Vec::with_capacity(self.stages.len());
        let mut blocked_pct = Vec::with_capacity(self.stages.len());
        let mut invalid_integral = false;
        for (cur, prev) in snap.iter().zip(&tuner.last_snap) {
            let d_ws = (cur.worker_seconds - prev.worker_seconds).max(0.0);
            if d_ws <= 0.0 {
                invalid_integral = true;
                break;
            }
            let db = (cur.busy - prev.busy).max(0.0);
            let ds = (cur.starved - prev.starved).max(0.0);
            let dk = (cur.blocked - prev.blocked).max(0.0);
            busy_pct.push((100.0 * db / d_ws).clamp(0.0, 100.0));
            starved_pct.push((100.0 * ds / d_ws).clamp(0.0, 100.0));
            blocked_pct.push((100.0 * dk / d_ws).clamp(0.0, 100.0));
        }

        // Input starvation (volume boundary / drain / idle source) or degenerate integral:
        // never tune on an unsaturated window, revert any active probe with backoff, and
        // always require a fresh warm-up window before observing again.
        let input_starved = invalid_integral || starved_pct.first().copied().unwrap_or(0.0) > 25.0;
        if input_starved {
            if in_probe {
                drop(tuner);
                self.abort_active_probe("input starved");
            } else {
                tuner.phase = TunePhase::Warmup;
                tuner.reset_window(now, useful, discarded, snap);
            }
            return;
        }

        // First clean sustained window discards cold pipeline fill.
        if matches!(tuner.phase, TunePhase::Warmup) {
            tuner.phase = TunePhase::Observing;
            tuner.reset_window(now, useful, discarded, snap);
            return;
        }

        let rate = di as f64 / dt.max(1e-6);
        let mut action = Action::None;
        match tuner.phase {
            TunePhase::Warmup => {}
            TunePhase::Probe {
                stage,
                prev_w,
                new_w,
                prev_rate,
                up: true,
                state: ProbeState::Measuring { confirmed_windows },
            } => {
                if rate >= prev_rate * 1.03 {
                    if confirmed_windows + 1 < 2 {
                        tuner.phase = TunePhase::Probe {
                            stage,
                            prev_w,
                            new_w,
                            prev_rate,
                            up: true,
                            state: ProbeState::Measuring {
                                confirmed_windows: confirmed_windows + 1,
                            },
                        };
                    } else {
                        // Revalidate resource pressure outside the tuner mutex before
                        // accepting the widen so pressure caused by the new worker does
                        // not persist.
                        action = Action::ConfirmWiden {
                            stage,
                            prev_w,
                            new_w,
                            prev_rate,
                            rate,
                        };
                    }
                } else {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = target[stage],
                        to = prev_w,
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: reverted widen (insufficient gain)"
                    );
                    action = Action::Revert(stage, prev_w);
                    tuner.apply_backoff(stage);
                    tuner.phase = TunePhase::Observing;
                }
            }
            TunePhase::Probe {
                stage,
                prev_w,
                new_w,
                prev_rate,
                up: false,
                state: ProbeState::Measuring { confirmed_windows },
            } => {
                if rate >= prev_rate * 0.98 {
                    if confirmed_windows + 1 < 2 {
                        tuner.phase = TunePhase::Probe {
                            stage,
                            prev_w,
                            new_w,
                            prev_rate,
                            up: false,
                            state: ProbeState::Measuring {
                                confirmed_windows: confirmed_windows + 1,
                            },
                        };
                    } else {
                        tracing::info!(
                            stage = %self.stages[stage].key,
                            from = prev_w,
                            to = target[stage],
                            prev_pps = format_args!("{prev_rate:.2}"),
                            new_pps = format_args!("{rate:.2}"),
                            "pipeline auto-tune: kept narrowed stage"
                        );
                        if tuner.last_dir[stage] == Some(1) {
                            // Direction flip: damp oscillation.
                            tuner.apply_backoff(stage);
                        } else {
                            tuner.backoff[stage] = 0;
                            tuner.backoff_step[stage] = 2;
                        }
                        tuner.last_dir[stage] = Some(-1);
                        tuner.phase = TunePhase::Observing;
                    }
                } else {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = target[stage],
                        to = prev_w,
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: restored narrowed stage"
                    );
                    action = Action::Revert(stage, prev_w);
                    tuner.apply_backoff(stage);
                    tuner.phase = TunePhase::Observing;
                }
            }
            TunePhase::Probe { .. } => unreachable!("settlement states handled above"),
            TunePhase::Observing => {
                // Check eligibility BEFORE decrementing backoff so a backoff of N skips N
                // complete observation windows.
                let mut started_stage: Option<usize> = None;
                // 1. Scale up (+1) a busy stage starving its downstream (pressure is
                //    sampled outside the tuner mutex before resizing).
                for i in 0..self.stages.len() {
                    let s = &self.stages[i];
                    if !s.auto_tune || target[i] >= s.ceiling || tuner.backoff[i] > 0 {
                        continue;
                    }
                    let downstream_starved = starved_pct.get(i + 1).copied().unwrap_or(0.0);
                    let starving_next = downstream_starved > 15.0 && busy_pct[i] > 75.0;
                    let saturated_solo =
                        busy_pct[i] > 90.0 && blocked_pct[i] < 5.0 && downstream_starved > 5.0;
                    if starving_next || saturated_solo {
                        let next_w = (target[i] + 1).min(s.ceiling);
                        if next_w > target[i] {
                            action = Action::CheckAndStartWiden {
                                stage: i,
                                prev_w: target[i],
                                new_w: next_w,
                                prev_rate: rate,
                            };
                            started_stage = Some(i);
                            break;
                        }
                    }
                }
                // 2. Otherwise scale down (-1) a chronically blocked or idle stage.
                if matches!(action, Action::None) {
                    for i in 0..self.stages.len() {
                        let s = &self.stages[i];
                        if !s.auto_tune || target[i] <= 1 || tuner.backoff[i] > 0 {
                            continue;
                        }
                        let downstream_starved = starved_pct.get(i + 1).copied().unwrap_or(0.0);
                        let over_provisioned = blocked_pct[i] > 35.0
                            || (busy_pct[i] < 45.0 && downstream_starved < 5.0);
                        if over_provisioned {
                            action = Action::StartProbe {
                                stage: i,
                                prev_w: target[i],
                                new_w: target[i] - 1,
                                prev_rate: rate,
                                up: false,
                            };
                            started_stage = Some(i);
                            break;
                        }
                    }
                }
                for (i, b) in tuner.backoff.iter_mut().enumerate() {
                    if Some(i) != started_stage {
                        *b = b.saturating_sub(1);
                    }
                }
            }
        }

        tuner.reset_window(now, useful, discarded, snap);
        drop(tuner);

        match action {
            Action::None => {}
            Action::Revert(stage, prev_w) => {
                let _ = self.set_stage_workers(stage, prev_w);
                let mut tuner = self.tuner.lock();
                let (reset_at, snap) = self.snapshot_accounting();
                let u = self.useful_out.load(Ordering::Acquire);
                let d = self.discarded_out.load(Ordering::Acquire);
                tuner.reset_window(reset_at, u, d, snap);
                self.tune_next_item.store(u + min_items, Ordering::Release);
            }
            Action::ConfirmWiden {
                stage,
                prev_w,
                new_w,
                prev_rate,
                rate,
            } => {
                // Sample resource pressure OUTSIDE the tuner mutex.
                let pressure = (self.resource_probe)();
                let check_now = self.clock.now();
                let allowed = self.resource_limits.allows_widen(&pressure, check_now);
                let mut tuner = self.tuner.lock();
                // Another path (e.g. invalidate_probe) may have aborted the probe while
                // we were sampling outside the lock.
                if !matches!(
                    tuner.phase,
                    TunePhase::Probe {
                        stage: s,
                        new_w: w,
                        up: true,
                        ..
                    } if s == stage && w == new_w
                ) {
                    return;
                }
                if allowed {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = prev_w,
                        to = new_w,
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: kept widened stage"
                    );
                    if tuner.last_dir[stage] == Some(-1) {
                        tuner.apply_backoff(stage);
                    } else {
                        tuner.backoff[stage] = 0;
                        tuner.backoff_step[stage] = 2;
                    }
                    tuner.last_dir[stage] = Some(1);
                    tuner.phase = TunePhase::Observing;
                    let (reset_at, snap) = self.snapshot_accounting();
                    let u = self.useful_out.load(Ordering::Acquire);
                    let d = self.discarded_out.load(Ordering::Acquire);
                    tuner.reset_window(reset_at, u, d, snap);
                    self.tune_next_item.store(u + min_items, Ordering::Release);
                } else {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = new_w,
                        to = prev_w,
                        ?pressure,
                        "pipeline auto-tune: reverted widen (resource pressure on confirmation)"
                    );
                    tuner.apply_backoff(stage);
                    tuner.phase = TunePhase::Warmup;
                    drop(tuner);
                    let _ = self.set_stage_workers(stage, prev_w);
                    let mut tuner = self.tuner.lock();
                    let (reset_at, snap) = self.snapshot_accounting();
                    let u = self.useful_out.load(Ordering::Acquire);
                    let d = self.discarded_out.load(Ordering::Acquire);
                    tuner.reset_window(reset_at, u, d, snap);
                    self.tune_next_item.store(u + min_items, Ordering::Release);
                }
            }
            Action::CheckAndStartWiden {
                stage,
                prev_w,
                new_w,
                prev_rate,
            } => {
                // Sample resource pressure OUTSIDE the tuner mutex.
                let pressure = (self.resource_probe)();
                let check_now = self.clock.now();
                if !self.resource_limits.allows_widen(&pressure, check_now) {
                    tracing::debug!(
                        stage = %self.stages[stage].key,
                        ?pressure,
                        "pipeline auto-tune: skipped widen under resource pressure"
                    );
                    return;
                }
                self.begin_probe(stage, prev_w, new_w, prev_rate, true, min_items);
            }
            Action::StartProbe {
                stage,
                prev_w,
                new_w,
                prev_rate,
                up,
            } => {
                self.begin_probe(stage, prev_w, new_w, prev_rate, up, min_items);
            }
        }
    }

    fn begin_probe(
        &self,
        stage: usize,
        prev_w: u32,
        new_w: u32,
        prev_rate: f64,
        up: bool,
        min_items: u64,
    ) {
        let res = self.set_stage_workers(stage, new_w);
        let mut tuner = self.tuner.lock();
        if self.discontinuity.load(Ordering::Acquire) {
            // A panic/cancel/gap landed while resizing: revert immediately instead of
            // leaving an unconfirmed probe open.
            if matches!(res, Ok(effective) if effective == new_w) {
                tuner.apply_backoff(stage);
                tuner.phase = TunePhase::Warmup;
                drop(tuner);
                let _ = self.set_stage_workers(stage, prev_w);
                return;
            }
            tuner.phase = TunePhase::Warmup;
            return;
        }
        match res {
            Ok(effective) if effective == new_w => {
                tuner.phase = TunePhase::Probe {
                    stage,
                    prev_w,
                    new_w,
                    prev_rate,
                    up,
                    state: ProbeState::SettlingWidth,
                };
                let (reset_at, snap) = self.snapshot_accounting();
                let u = self.useful_out.load(Ordering::Acquire);
                let d = self.discarded_out.load(Ordering::Acquire);
                tuner.reset_window(reset_at, u, d, snap);
                // Re-check settlement on the very next completion.
                self.tune_next_item.store(u + 1, Ordering::Release);
            }
            _ => {
                tuner.apply_backoff(stage);
                let (reset_at, snap) = self.snapshot_accounting();
                let u = self.useful_out.load(Ordering::Acquire);
                let d = self.discarded_out.load(Ordering::Acquire);
                tuner.reset_window(reset_at, u, d, snap);
                self.tune_next_item.store(u + min_items, Ordering::Release);
            }
        }
    }

    /// Feed one item (waits for room). Gives it back once the pipeline is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        if self.tune_enabled {
            let now = self.clock.now();
            let gap = {
                let mut last = self.last_activity_at.lock();
                let prev = last.replace(now);
                prev.is_some_and(|p| {
                    now.saturating_sub(p).as_secs_f64() > self.tuner.lock().config.max_idle_gap
                })
            };
            let drained = self.drained_empty.swap(false, Ordering::AcqRel);
            let had_disc = self.discontinuity.load(Ordering::Acquire);
            if gap || drained || had_disc {
                let reason = if gap {
                    "idle gap before admission"
                } else if drained {
                    "drained before admission"
                } else {
                    "discontinuity before admission"
                };
                self.abort_active_probe(reason);
            }
        }
        let env = self.gen_tracker.new_envelope(item);
        self.queues[0].put(env).map_err(|env| env.item)
    }

    /// The next finished item (waits); `None` once closed.
    pub fn take(&self) -> Option<T> {
        let Envelope { item, token } = self.queues.last()?.get()?;
        // Release the generation token BEFORE consulting `maybe_tune` so `total_in_flight`
        // and `in_flight_by_gen` reflect this item's completion accurately.
        drop(token);
        self.items_out.fetch_add(1, Ordering::Relaxed);
        if self.tune_enabled {
            let now = self.clock.now();
            let gap = {
                let mut last = self.last_activity_at.lock();
                let prev = last.replace(now);
                prev.is_some_and(|p| {
                    now.saturating_sub(p).as_secs_f64() > self.tuner.lock().config.max_idle_gap
                })
            };
            if gap {
                self.discontinuity.store(true, Ordering::Release);
            }
            let drained = self.gen_tracker.total_in_flight.load(Ordering::Acquire) == 0;
            if drained {
                self.drained_empty.store(true, Ordering::Release);
            }
            let useful_item = self.is_useful.as_ref().is_none_or(|f| f(&item));
            let trigger = if useful_item {
                let u = self.useful_out.fetch_add(1, Ordering::AcqRel) + 1;
                gap || drained
                    || self.discontinuity.load(Ordering::Acquire)
                    || u >= self.tune_next_item.load(Ordering::Acquire)
            } else {
                self.discarded_out.fetch_add(1, Ordering::AcqRel);
                self.discontinuity.store(true, Ordering::Release);
                true
            };
            if trigger {
                self.maybe_tune();
            }
        }
        Some(item)
    }

    /// Stop: serialize with any in-flight resize, close every stage and queue, wake
    /// parked and waiting workers, and join all threads outside locks.
    pub fn shutdown(&self) {
        let threads = {
            let mut lc = self.lifecycle.lock();
            lc.closed = true;
            for s in &self.stages {
                s.closed.store(true, Ordering::Release);
                let _g = s.gate.lock();
                s.gate_cv.notify_all();
            }
            for q in &self.queues {
                q.close();
            }
            std::mem::take(&mut *self.threads.lock())
        };
        for t in threads {
            let _ = t.join();
        }
    }

    #[cfg(test)]
    fn stage_phases(&self, stage_idx: usize) -> (u32, u32, u32) {
        let a = self.stages[stage_idx].accounting.lock();
        (a.busy_workers, a.blocked_workers, a.starved_workers)
    }

    #[cfg(test)]
    fn wait_stage_phases(&self, stage_idx: usize, busy: u32, blocked: u32, starved: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let cur = self.stage_phases(stage_idx);
            if cur == (busy, blocked, starved) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for stage {stage_idx} phases ({busy}, {blocked}, {starved}), got {cur:?}"
            );
            std::thread::yield_now();
        }
    }

    #[cfg(test)]
    pub(crate) fn force_active_probe_for_test(&self, stage: usize, prev_w: u32, new_w: u32) {
        assert_eq!(self.set_stage_workers(stage, new_w).unwrap(), new_w);
        let mut t = self.tuner.lock();
        t.phase = TunePhase::Probe {
            stage,
            prev_w,
            new_w,
            prev_rate: 1.0,
            up: new_w > prev_w,
            state: ProbeState::Measuring {
                confirmed_windows: 0,
            },
        };
    }

    #[cfg(test)]
    fn wait_live_workers(&self, stage_idx: usize, expected: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let cur = self.live_workers()[stage_idx];
            if cur == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for stage {stage_idx} live workers == {expected}, got {cur}"
            );
            std::thread::yield_now();
        }
    }

    /// Cumulative counters since the pipeline started, captured at one consistent
    /// clock instant across every stage, queue and output counter.
    pub fn report(&self) -> PipelineReport {
        #[cfg(test)]
        if let Some(hook) = &self.before_report_lock {
            hook();
        }
        // Acquire stage accounting locks then queue locks in strict ascending order,
        // reading the clock once inside the locks so counters and elapsed time match.
        let mut stage_guards: Vec<_> = self.stages.iter().map(|s| s.accounting.lock()).collect();
        let mut queue_guards: Vec<_> = self.queues.iter().map(|q| q.state.lock()).collect();
        let now = self.clock.now();
        let elapsed = now.saturating_sub(self.started).as_secs_f64();
        let items = queue_guards
            .last()
            .map_or_else(|| self.items_out.load(Ordering::Acquire), |q| q.gets);
        let stages = self
            .stages
            .iter()
            .zip(stage_guards.iter_mut())
            .map(|(s, a)| {
                if s.live_accounting {
                    a.accrue(now);
                    let workers = a.active_workers().max(1);
                    let pool = a.worker_seconds;
                    StageReport {
                        key: s.key.clone(),
                        name: s.name.clone(),
                        device: s.device.clone(),
                        workers,
                        items: a.items,
                        busy_seconds: a.busy,
                        blocked_seconds: a.blocked,
                        starved_seconds: a.starved,
                        worker_seconds: Some(pool),
                        utilisation: if elapsed > 0.0 && pool > 0.0 {
                            a.busy / pool
                        } else {
                            0.0
                        },
                        device_bound: s.device_bound,
                    }
                } else {
                    // Fixed-width path: exact trunk completed-interval counters & wire shape.
                    let workers = s.initial_workers;
                    let pool = f64::from(workers.max(1)) * elapsed;
                    StageReport {
                        key: s.key.clone(),
                        name: s.name.clone(),
                        device: s.device.clone(),
                        workers,
                        items: a.items,
                        busy_seconds: a.busy,
                        blocked_seconds: a.blocked,
                        starved_seconds: a.starved,
                        worker_seconds: None,
                        utilisation: if pool > 0.0 { a.busy / pool } else { 0.0 },
                        device_bound: s.device_bound,
                    }
                }
            })
            .collect();
        let queues = self
            .queues
            .iter()
            .zip(queue_guards.iter_mut())
            .map(|(q, s)| q.report_locked(s, now, elapsed))
            .collect();
        drop(queue_guards);
        drop(stage_guards);
        PipelineReport {
            elapsed_seconds: elapsed,
            items,
            stages,
            queues,
        }
    }
}

impl<T: Send + 'static> Drop for Pipeline<T> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn worker<T: Send + 'static>(
    stage_idx: usize,
    worker_id: u32,
    initial_phase: WorkerPhase,
    inq: Arc<Queue<Envelope<T>>>,
    outq: Arc<Queue<Envelope<T>>>,
    info: Arc<StageInfo>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
    clock: Arc<dyn Clock>,
    gen_tracker: Arc<GenTracker>,
    discontinuity: Arc<AtomicBool>,
    tune_next_item: Arc<AtomicU64>,
) {
    if !info.live_accounting {
        worker_fixed(inq, outq, info, run, on_panic, clock, gen_tracker);
        return;
    }
    let mut phase = PhaseGuard::new(info.clone(), clock, initial_phase);
    loop {
        if !is_admitted(&info, worker_id) {
            phase.set(WorkerPhase::Parked, false);
            bunko_core::mem::release_thread_cache();
            let mut g = info.gate.lock();
            while !is_admitted(&info, worker_id) && !info.closed.load(Ordering::Acquire) {
                info.gate_cv.wait(&mut g);
            }
            if info.closed.load(Ordering::Acquire) {
                return;
            }
            phase.set(WorkerPhase::Starved, false);
        } else if phase.phase == WorkerPhase::Parked {
            phase.set(WorkerPhase::Starved, false);
        }

        // Take ready work under a single queue lock; hand this worker's allocator thread
        // cache back (outside the queue lock) only when the queue is empty and open.
        let mut env = match inq.get_admitted_with_idle_hook(
            || is_admitted(&info, worker_id),
            bunko_core::mem::release_thread_cache,
        ) {
            Dequeue::Item(env, _) => env,
            Dequeue::Retired => continue,
            Dequeue::Done => return,
        };
        if info.auto_tune {
            gen_tracker.stamp(stage_idx, &mut env.token);
        }
        let Envelope { item, token } = env;
        phase.set(WorkerPhase::Busy, false);
        let out = match catch_unwind(AssertUnwindSafe(|| run(item))) {
            Ok(out) => Some(Envelope { item: out, token }),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".into());
                tracing::error!(stage = %info.key, "stage panicked: {msg}");
                // Directly signal probe invalidation even when `on_panic == None` drops
                // the item without ever producing an output at `take()`.
                discontinuity.store(true, Ordering::Release);
                tune_next_item.store(0, Ordering::Release);
                drop(token);
                on_panic
                    .as_ref()
                    .and_then(|f| f(msg))
                    .map(|rep| gen_tracker.new_envelope(rep))
            }
        };
        // Counted before the hand-off: once the item is downstream, a report must
        // already include it.
        phase.set(WorkerPhase::Blocked, true);
        let closed = match out {
            Some(out) => outq.put(out).is_err(),
            None => false,
        };
        if closed {
            return;
        }
        if is_admitted(&info, worker_id) {
            phase.set(WorkerPhase::Starved, false);
        } else {
            // Retiring worker finished and handed off its in-flight item once: park now.
            phase.set(WorkerPhase::Parked, false);
        }
    }
}

/// Fixed-width worker loop: matches trunk's completed-interval counters and timing
/// boundaries exactly (cache release excluded from starved; items/busy/starved committed
/// on item completion; blocked committed after handoff).
fn worker_fixed<T: Send + 'static>(
    inq: Arc<Queue<Envelope<T>>>,
    outq: Arc<Queue<Envelope<T>>>,
    info: Arc<StageInfo>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
    clock: Arc<dyn Clock>,
    gen_tracker: Arc<GenTracker>,
) {
    loop {
        let (Envelope { item, token }, starved) =
            match inq.get_admitted_with_idle_hook(|| true, bunko_core::mem::release_thread_cache) {
                Dequeue::Item(env, starved) => (env, starved),
                Dequeue::Retired | Dequeue::Done => return,
            };
        let busy_from = clock.now();
        let out = match catch_unwind(AssertUnwindSafe(|| run(item))) {
            Ok(out) => Some(Envelope { item: out, token }),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".into());
                tracing::error!(stage = %info.key, "stage panicked: {msg}");
                drop(token);
                on_panic
                    .as_ref()
                    .and_then(|f| f(msg))
                    .map(|rep| gen_tracker.new_envelope(rep))
            }
        };
        let busy = clock.now().saturating_sub(busy_from).as_secs_f64();
        {
            let mut a = info.accounting.lock();
            a.items += 1;
            a.busy += busy;
            a.starved += starved;
        }
        let blocked_from = clock.now();
        let closed = match out {
            Some(out) => outq.put(out).is_err(),
            None => false,
        };
        let blocked = clock.now().saturating_sub(blocked_from).as_secs_f64();
        info.accounting.lock().blocked += blocked;
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    struct FakeClock {
        nanos: AtomicU64,
    }

    impl FakeClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                nanos: AtomicU64::new(0),
            })
        }

        fn advance(&self, d: Duration) {
            self.nanos.fetch_add(d.as_nanos() as u64, Ordering::SeqCst);
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Duration {
            Duration::from_nanos(self.nanos.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn ongoing_intervals_are_credited_at_snapshot_without_double_counting() {
        let clock = FakeClock::new();
        let gate = StageGate::new();
        let g = gate.clone();
        let p = Pipeline::start_with_options(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 1,
                auto_tune: false,
                capacity: 1,
                run: Arc::new(move |x| {
                    g.enter();
                    x
                }),
            }],
            2,
            None,
            PipelineOptions {
                clock: clock.clone(),
                live_widths: true,
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![gate.clone()]);

        // Starved for 2 s before any item arrives.
        clock.advance(Duration::from_secs(2));
        let r0 = p.report();
        assert!((r0.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert_eq!(r0.stages[0].busy_seconds, 0.0);
        // Live-accounting pipeline emits worker_seconds from t=0 (even before any resize).
        assert_eq!(r0.stages[0].worker_seconds, Some(2.0));
        assert_eq!(
            r0.to_value()["stages"][0]["worker_seconds"],
            serde_json::json!(2.0)
        );

        // Enter item 1: busy for 3 s, snapshot mid-item, then 2 s more before releasing.
        p.put(1).unwrap();
        gate.wait_waiting(1);
        p.wait_stage_phases(0, 1, 0, 0);
        clock.advance(Duration::from_secs(3));
        let r_mid = p.report();
        assert!((r_mid.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert!((r_mid.stages[0].busy_seconds - 3.0).abs() < 1e-9);
        assert!((r_mid.stages[0].utilisation - 0.6).abs() < 1e-9);

        clock.advance(Duration::from_secs(2));
        gate.release(1);
        assert_eq!(p.take(), Some(1));

        // After completion, total busy is 5.0 (no double counting of the first 3 s).
        let r_end = p.report();
        assert!((r_end.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert!((r_end.stages[0].busy_seconds - 5.0).abs() < 1e-9);
        assert!((r_end.stages[0].blocked_seconds).abs() < 1e-9);
        let delta = r_end.since(Some(&r_mid));
        assert!((delta.elapsed_seconds - 2.0).abs() < 1e-9);
        assert!((delta.stages[0].busy_seconds - 2.0).abs() < 1e-9);
        assert!((delta.stages[0].utilisation - 1.0).abs() < 1e-9);

        gate.open_all();
        p.shutdown();
    }

    #[test]
    fn stage_accounting_integrates_width_changes_and_parks_cleanly() {
        // 1 worker busy for 9 s, then widened to 4 workers (3 unparked) for 1 s:
        // total 13 worker-seconds; mark at 8 s gives 5 worker-seconds over [8, 10].
        let mut a = StageAccounting::new(1, Duration::ZERO, true);
        a.transition(
            Duration::ZERO,
            WorkerPhase::Starved,
            WorkerPhase::Busy,
            false,
        );

        // Snapshot at t=8 s (mark): 8 worker-seconds, 8 busy.
        a.accrue(Duration::from_secs(8));
        assert!((a.worker_seconds - 8.0).abs() < 1e-9);
        assert!((a.busy - 8.0).abs() < 1e-9);
        let mark_ws = a.worker_seconds;
        let mark_busy = a.busy;
        let mark_blocked = a.blocked;
        let mark_starved = a.starved;

        // Still 1 busy worker from t=8..9.
        // At t=9: widen to 4 by unparking 3 workers (2 busy, 1 blocked, 1 starved over t=9..10).
        a.transition(
            Duration::from_secs(9),
            WorkerPhase::Parked,
            WorkerPhase::Busy,
            false,
        );
        a.transition(
            Duration::from_secs(9),
            WorkerPhase::Parked,
            WorkerPhase::Blocked,
            false,
        );
        a.transition(
            Duration::from_secs(9),
            WorkerPhase::Parked,
            WorkerPhase::Starved,
            false,
        );
        a.accrue(Duration::from_secs(10));

        assert!((a.worker_seconds - 13.0).abs() < 1e-9);
        assert!((a.busy - 11.0).abs() < 1e-9);
        assert!((a.blocked - 1.0).abs() < 1e-9);
        assert!((a.starved - 1.0).abs() < 1e-9);

        // Delta over [8, 10]: 5 worker-seconds, 3 busy, 1 blocked, 1 starved => 60 / 20 / 20%.
        let d_ws = a.worker_seconds - mark_ws;
        let d_busy = a.busy - mark_busy;
        let d_blocked = a.blocked - mark_blocked;
        let d_starved = a.starved - mark_starved;
        assert!((d_ws - 5.0).abs() < 1e-9);
        assert!((d_busy / d_ws - 0.6).abs() < 1e-9);
        assert!((d_blocked / d_ws - 0.2).abs() < 1e-9);
        assert!((d_starved / d_ws - 0.2).abs() < 1e-9);

        // Verify end-to-end through PipelineReport::since -> to_value -> congestion::summarize.
        let mark = PipelineReport {
            elapsed_seconds: 8.0,
            items: 16,
            stages: vec![StageReport {
                key: "detect".into(),
                name: "detect".into(),
                device: "cpu".into(),
                workers: 1,
                items: 16,
                busy_seconds: mark_busy,
                blocked_seconds: mark_blocked,
                starved_seconds: mark_starved,
                worker_seconds: Some(mark_ws),
                utilisation: mark_busy / mark_ws,
                device_bound: false,
            }],
            queues: vec![],
        };
        let end = PipelineReport {
            elapsed_seconds: 10.0,
            items: 24,
            stages: vec![StageReport {
                key: "detect".into(),
                name: "detect".into(),
                device: "cpu".into(),
                workers: 4,
                items: 24,
                busy_seconds: a.busy,
                blocked_seconds: a.blocked,
                starved_seconds: a.starved,
                worker_seconds: Some(a.worker_seconds),
                utilisation: a.busy / a.worker_seconds,
                device_bound: false,
            }],
            queues: vec![],
        };
        let delta = end.since(Some(&mark));
        let summary = bunko_sched::congestion::summarize(&delta.to_value()).unwrap();
        assert_eq!(summary["stages"][0]["busy_pct"], serde_json::json!(60.0));
        assert_eq!(summary["stages"][0]["blocked_pct"], serde_json::json!(20.0));
        assert_eq!(summary["stages"][0]["starved_pct"], serde_json::json!(20.0));

        // Park 3 workers at t=10; parked time contributes zero over t=10..15.
        a.transition(
            Duration::from_secs(10),
            WorkerPhase::Busy,
            WorkerPhase::Parked,
            false,
        );
        a.transition(
            Duration::from_secs(10),
            WorkerPhase::Blocked,
            WorkerPhase::Parked,
            false,
        );
        a.transition(
            Duration::from_secs(10),
            WorkerPhase::Starved,
            WorkerPhase::Parked,
            false,
        );
        a.accrue(Duration::from_secs(15));
        assert!((a.worker_seconds - 18.0).abs() < 1e-9);
        assert!((a.busy - 16.0).abs() < 1e-9);
        assert!((a.blocked - 1.0).abs() < 1e-9);
        assert!((a.starved - 1.0).abs() < 1e-9);
    }

    #[test]
    fn items_flow_in_order_through_one_worker_per_stage() {
        let double: StageFn<u64> = Arc::new(|x| x * 2);
        let slow: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_millis(5));
            x + 1
        });
        let p = Pipeline::start(
            "t",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: double,
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 1,
                    run: slow,
                },
            ],
            3,
            None,
        )
        .unwrap();
        let feeder = {
            let p = p.clone();
            std::thread::spawn(move || {
                for i in 0..20u64 {
                    p.put(i).unwrap();
                }
            })
        };
        let got: Vec<u64> = (0..20).map(|_| p.take().unwrap()).collect();
        feeder.join().unwrap();
        assert_eq!(got, (0..20).map(|i| i * 2 + 1).collect::<Vec<_>>());
        let r = p.report();
        assert_eq!(r.items, 20);
        assert_eq!(
            r.queues.iter().map(|q| q.name.as_str()).collect::<Vec<_>>(),
            ["in->detect", "detect->engine", "engine->out"]
        );
        assert_eq!(r.stages[1].items, 20);
        assert!(r.stages[1].busy_seconds >= 0.09, "{:?}", r.stages[1]);
        // The fast stage waits on the slow one.
        assert!(r.stages[0].blocked_seconds > 0.0);
        assert!(r.queues[1].max_depth >= 3);
        assert_eq!(r.queues[1].puts, 20);
        assert_eq!(r.bottleneck().unwrap().key, "engine");
        p.shutdown();
        assert!(p.put(1).is_err());
    }

    #[test]
    fn a_panicking_stage_keeps_its_worker() {
        let boom: StageFn<i32> = Arc::new(|x| {
            if x == 3 {
                panic!("three");
            }
            x
        });
        let on_panic: PanicFn<i32> = Arc::new(|_| Some(-1));
        let p = Pipeline::start(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 1,
                auto_tune: false,
                capacity: 2,
                run: boom,
            }],
            2,
            Some(on_panic),
        )
        .unwrap();
        let feeder = {
            let p = p.clone();
            std::thread::spawn(move || {
                for i in 0..6 {
                    p.put(i).unwrap();
                }
            })
        };
        let got: Vec<i32> = (0..6).map(|_| p.take().unwrap()).collect();
        feeder.join().unwrap();
        assert_eq!(got, vec![0, 1, 2, -1, 4, 5]);
        p.shutdown();
    }

    /// Deterministic FIFO ticket gate for simulated stages: each entering worker takes a
    /// ticket and blocks until `release(n)` advances past its ticket, so a fast worker
    /// looping back around can never steal a permit meant for a retiring worker.
    struct StageGate {
        state: Mutex<GateState>,
        cv: Condvar,
    }

    struct GateState {
        next_ticket: u64,
        released_up_to: u64,
        waiting: usize,
        open: bool,
    }

    impl StageGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(GateState {
                    next_ticket: 0,
                    released_up_to: 0,
                    waiting: 0,
                    open: false,
                }),
                cv: Condvar::new(),
            })
        }

        fn enter(&self) {
            let mut s = self.state.lock();
            let ticket = s.next_ticket;
            s.next_ticket += 1;
            s.waiting += 1;
            self.cv.notify_all();
            while ticket >= s.released_up_to && !s.open {
                self.cv.wait(&mut s);
            }
            s.waiting -= 1;
            self.cv.notify_all();
        }

        fn wait_waiting(&self, n: usize) {
            let mut s = self.state.lock();
            let deadline = Instant::now() + Duration::from_secs(5);
            while s.waiting < n {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {n} workers at gate (have {})",
                    s.waiting
                );
                self.cv.wait_for(&mut s, Duration::from_millis(50));
            }
        }

        fn release(&self, n: usize) {
            let mut s = self.state.lock();
            s.released_up_to += n as u64;
            self.cv.notify_all();
        }

        fn open_all(&self) {
            let mut s = self.state.lock();
            s.open = true;
            self.cv.notify_all();
        }
    }

    /// Opens one or more [`StageGate`]s on drop so a test assertion failure never blocks
    /// `Pipeline::drop` joining worker threads stuck inside a simulated stage.
    struct OpenOnDrop(Vec<Arc<StageGate>>);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            for g in &self.0 {
                g.open_all();
            }
        }
    }

    #[derive(Debug, Clone)]
    struct SimItem {
        id: u64,
        useful: bool,
    }

    impl SimItem {
        fn ok(id: u64) -> Self {
            Self { id, useful: true }
        }
        fn failed(id: u64) -> Self {
            Self { id, useful: false }
        }
    }

    /// Drive a 2-stage simulated pipeline with a fake clock where detect takes
    /// `detect_secs` per page per worker (parallel across active detect workers) and
    /// engine takes `engine_secs` per page (1 worker). Returns widths observed after each
    /// batch.
    #[allow(clippy::too_many_arguments)]
    fn drive_starving_batches(
        p: &Arc<Pipeline<SimItem>>,
        clock: &Arc<FakeClock>,
        d_gate: &Arc<StageGate>,
        e_gate: &Arc<StageGate>,
        batches: usize,
        detect_secs: impl Fn(usize, u32) -> f64,
        engine_secs: f64,
        make_item: impl Fn(u64) -> SimItem,
    ) -> Vec<u32> {
        let _open = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);
        let mut next_id = 0u64;
        let mut put_next = |p: &Arc<Pipeline<SimItem>>| {
            let item = make_item(next_id);
            next_id += 1;
            p.put(item).unwrap();
        };

        // Prime stage 0 with `w` items so detect starts immediately busy.
        let mut in_detect = p.active_widths()[0] as usize;
        for _ in 0..in_detect {
            put_next(p);
        }
        d_gate.wait_waiting(in_detect);
        if p.live_accounting {
            p.wait_stage_phases(0, in_detect as u32, 0, 0);
        }

        let mut widths = Vec::with_capacity(batches);
        for batch in 0..batches {
            let w_before = in_detect as u32;
            let d_s = detect_secs(batch, w_before);
            let e_total = engine_secs * w_before as f64;
            let starve_s = (d_s - e_total).max(0.0);

            // Wait until engine is starved and detect has `in_detect` busy workers.
            if p.live_accounting {
                p.wait_stage_phases(0, w_before, 0, 0);
                p.wait_stage_phases(1, 0, 0, 1);
            } else {
                p.queues[1].wait_waiting_consumers(1);
            }
            if starve_s > 0.0 {
                clock.advance(Duration::from_secs_f64(starve_s));
            }

            // Release the `in_detect` items from detect -> engine and refill detect.
            d_gate.release(in_detect);
            let mut produced = in_detect;
            // Refill `in_detect` items so detect stays busy while engine runs.
            for _ in 0..in_detect {
                put_next(p);
            }
            d_gate.wait_waiting(in_detect);

            while produced > 0 {
                e_gate.wait_waiting(1);
                if p.live_accounting {
                    p.wait_stage_phases(1, 1, 0, 0);
                }
                // Ensure current detect workers are busy during engine time.
                let w_cur = p.active_widths()[0] as usize;
                while in_detect < w_cur {
                    put_next(p);
                    in_detect += 1;
                }
                d_gate.wait_waiting(in_detect);
                if p.live_accounting {
                    p.wait_stage_phases(0, in_detect as u32, 0, 0);
                }
                clock.advance(Duration::from_secs_f64(engine_secs));
                e_gate.release(1);
                let out = p.take().unwrap();
                let _ = out.id;
                produced -= 1;

                // Handle live width changes triggered inside `p.take()`.
                let w_after = p.active_widths()[0] as usize;
                while in_detect < w_after {
                    put_next(p);
                    in_detect += 1;
                }
                if in_detect > w_after {
                    // Release all waiting detect workers while `in->detect` is empty so
                    // retiring worker(s) cannot be starved of permits by an active worker
                    // looping back around.
                    let to_drain = in_detect;
                    d_gate.release(to_drain);
                    for _ in 0..to_drain {
                        e_gate.wait_waiting(1);
                        e_gate.release(1);
                        let _ = p.take().unwrap();
                    }
                    p.wait_live_workers(0, w_after as u32);
                    in_detect = w_after;
                    for _ in 0..w_after {
                        put_next(p);
                    }
                    d_gate.wait_waiting(in_detect);
                }
            }
            widths.push(p.active_widths()[0]);
        }
        d_gate.open_all();
        e_gate.open_all();
        widths
    }

    #[test]
    fn utilisation_counts_each_width_for_the_time_it_ran() {
        let clock = FakeClock::new();
        let gate = StageGate::new();
        let g = gate.clone();
        let run: StageFn<u64> = Arc::new(move |x| {
            g.enter();
            x
        });
        let p = Pipeline::start_with_options(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 4,
                auto_tune: false,
                capacity: 4,
                run,
            }],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                live_widths: true,
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![gate.clone()]);

        // 1 worker busy for 9 s (with a mark at 8 s).
        p.put(0).unwrap();
        gate.wait_waiting(1);
        p.wait_stage_phases(0, 1, 0, 0);
        clock.advance(Duration::from_secs(8));
        let mark = p.report();
        assert_eq!(mark.stages[0].workers, 1);
        assert_eq!(mark.stages[0].worker_seconds, Some(8.0));
        assert!((mark.stages[0].utilisation - 1.0).abs() < 1e-9);

        clock.advance(Duration::from_secs(1));
        // Widen to 4 at t=9 s and keep all 4 busy for 1 s.
        assert_eq!(p.set_stage_workers(0, 4).unwrap(), 4);
        for i in 1..4u64 {
            p.put(i).unwrap();
        }
        gate.wait_waiting(4);
        p.wait_stage_phases(0, 4, 0, 0);
        clock.advance(Duration::from_secs(1));

        let r = p.report();
        assert_eq!(r.stages[0].workers, 4);
        assert_eq!(r.stages[0].worker_seconds, Some(13.0));
        assert!((r.stages[0].busy_seconds - 13.0).abs() < 1e-9);
        assert!((r.stages[0].utilisation - 1.0).abs() < 1e-9);

        let delta = r.since(Some(&mark));
        assert_eq!(delta.stages[0].worker_seconds, Some(5.0));
        assert!((delta.stages[0].busy_seconds - 5.0).abs() < 1e-9);
        assert!((delta.stages[0].utilisation - 1.0).abs() < 1e-9);

        let summary = bunko_sched::congestion::summarize(&delta.to_value()).unwrap();
        assert_eq!(summary["stages"][0]["busy_pct"], serde_json::json!(100.0));

        gate.open_all();
        p.shutdown();
    }

    #[test]
    fn retired_workers_never_strand_in_get_or_admit_extra_items_after_shrink() {
        let clock = FakeClock::new();
        let gate = StageGate::new();
        let g = gate.clone();
        let seen = Arc::new(AtomicU64::new(0));
        let seen_c = seen.clone();
        let run: StageFn<u64> = Arc::new(move |x| {
            seen_c.fetch_add(1, Ordering::SeqCst);
            g.enter();
            x
        });
        let p = Pipeline::start_with_options(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 4,
                ceiling: 4,
                auto_tune: false,
                capacity: 4,
                run,
            }],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                live_widths: true,
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![gate.clone()]);

        // Wait until all 4 workers are actually blocked in `inq.work.wait` (M4), not just
        // initialized in the `Starved` phase.
        p.queues[0].wait_waiting_consumers(4);
        p.wait_stage_phases(0, 0, 0, 4);

        // Shrink to 1 while queue is empty: the 3 excess workers must wake from `get`
        // and park immediately without stranding.
        assert_eq!(p.set_stage_workers(0, 1).unwrap(), 1);
        p.wait_live_workers(0, 1);
        p.wait_stage_phases(0, 0, 0, 1);

        // Put 4 items: only 1 worker may be admitted into `run` concurrently.
        for i in 0..4u64 {
            p.put(i).unwrap();
        }
        gate.wait_waiting(1);
        p.wait_stage_phases(0, 1, 0, 0);
        // Parked time over 5 s must contribute zero worker-seconds beyond the 1 active worker.
        clock.advance(Duration::from_secs(5));
        let r = p.report();
        assert_eq!(r.stages[0].worker_seconds, Some(5.0));
        assert!((r.stages[0].busy_seconds - 5.0).abs() < 1e-9);
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        // Now widen back to 3, let 3 workers enter `run`, then shrink to 1 while busy:
        // the 2 retiring workers must finish and hand off their in-flight items once,
        // then park without admitting the queued 4th item.
        assert_eq!(p.set_stage_workers(0, 3).unwrap(), 3);
        gate.wait_waiting(3);
        p.wait_stage_phases(0, 3, 0, 0);
        assert_eq!(p.set_stage_workers(0, 1).unwrap(), 1);
        // Pending retirement: target is 1, while live workers and report.workers stay 3
        // until the retiring workers finish and hand off.
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.live_workers()[0], 3);
        assert_eq!(p.report().stages[0].workers, 3);
        clock.advance(Duration::from_secs(1));
        gate.release(3);
        for _ in 0..3 {
            assert!(p.take().is_some());
        }
        // Only worker 0 admits the 4th item; the 2 retired workers are parked.
        gate.wait_waiting(1);
        p.wait_live_workers(0, 1);
        gate.release(1);
        assert!(p.take().is_some());

        // Over t=5..6, 3 workers were busy (pending retirement counted accurately -> 100%).
        let r2 = p.report();
        assert_eq!(r2.stages[0].worker_seconds, Some(8.0));
        assert!((r2.stages[0].busy_seconds - 8.0).abs() < 1e-9);
        assert!((r2.stages[0].utilisation - 1.0).abs() < 1e-9);

        gate.open_all();
        p.shutdown();
    }

    fn healthy_snapshot(now: Duration) -> ResourceSnapshot {
        ResourceSnapshot {
            cpu_pressure: Some(0.1),
            available_memory_mb: Some(4096.0),
            rss_mb: Some(512.0),
            total_memory_mb: Some(8192.0),
            captured_at: Some(now),
        }
    }

    fn healthy_probe(clock: &Arc<FakeClock>) -> ResourceProbeFn {
        let clock = clock.clone();
        Arc::new(move || healthy_snapshot(clock.now()))
    }

    #[test]
    fn online_tuner_scales_up_starving_stage_to_ceiling_and_down_blocked_stage_to_floor() {
        // 1. Starving detect (1.0 s/page per worker, starts at 1, ceiling 3) feeding fast
        //    GPU engine (0.2 s/page): widens +1 at a time to ceiling 3 and holds there.
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "up",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            40,
            |_, _| 1.0,
            0.2,
            SimItem::ok,
        );
        assert_eq!(
            p.active_widths()[0],
            3,
            "expected starving detect to reach ceiling 3, history={widths:?}"
        );
        // Never stepped by more than +1 in a single transition, never exceeded ceiling 3.
        assert!(widths.iter().all(|&w| (1..=3).contains(&w)));
        for pair in widths.windows(2) {
            assert!(pair[1].abs_diff(pair[0]) <= 1, "history={widths:?}");
        }
        p.shutdown();

        // 1b. Benchmark freeze (`auto_tune: false`): identical starving load MUST keep width
        //     fixed at 1 for the entire run and emit fixed-width wire shape.
        let clock_b = FakeClock::new();
        let d_gate_b = StageGate::new();
        let e_gate_b = StageGate::new();
        let dgb = d_gate_b.clone();
        let egb = e_gate_b.clone();
        let pb = Pipeline::start_with_options(
            "bench-freeze",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        dgb.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        egb.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock_b.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let bench_widths = drive_starving_batches(
            &pb,
            &clock_b,
            &d_gate_b,
            &e_gate_b,
            16,
            |_, _| 1.0,
            0.2,
            SimItem::ok,
        );
        assert!(
            bench_widths.iter().all(|&w| w == 1),
            "benchmark-frozen pipeline must never change width: {bench_widths:?}"
        );
        assert_eq!(pb.report().stages[0].worker_seconds, None);
        pb.shutdown();

        // 2. Blocked detect (over-provisioned at 4, ceiling 4) feeding slow GPU engine
        //    (1.0 s/page): narrows -1 at a time down to floor 1 and parks retired workers.
        let clock2 = FakeClock::new();
        let d_gate2 = StageGate::new();
        let e_gate2 = StageGate::new();
        let dg2 = d_gate2.clone();
        let eg2 = e_gate2.clone();
        let p2 = Pipeline::start_with_options(
            "dn",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 4,
                    ceiling: 4,
                    auto_tune: true,
                    capacity: 1,
                    run: Arc::new(move |x| {
                        dg2.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        eg2.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock2.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        // Let detect run freely so its workers pack `detect->engine` (cap 1) and block there.
        // I8: track exact `in_flight` against `desired = 3 + target` (1 engine + 1 queue +
        // active detect + 1 buffered in `in->detect`) so `put` can NEVER overfill `in->detect`
        // (cap 8) or deadlock against blocked detect workers; bound the whole scenario.
        let _open = OpenOnDrop(vec![d_gate2.clone(), e_gate2.clone()]);
        d_gate2.open_all();
        let scenario_deadline = Instant::now() + Duration::from_secs(10);
        let mut next_id = 0u64;
        let mut in_flight = 0u32;
        let desired_for = |target: u32| 3 + target; // <= 7 < source_capacity (8)
        while in_flight < desired_for(4) {
            p2.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            in_flight += 1;
        }
        let mut dn_widths = Vec::new();
        for _ in 0..80 {
            assert!(
                Instant::now() < scenario_deadline,
                "shrink scenario exceeded hard deadline; widths={dn_widths:?}"
            );
            e_gate2.wait_waiting(1);
            p2.wait_stage_phases(1, 1, 0, 0);
            let target_w = p2.active_widths()[0];
            let live_w = p2.live_workers()[0];
            if in_flight == desired_for(target_w) && live_w == target_w {
                p2.wait_stage_phases(0, 0, live_w, 0);
            }
            // Engine takes 1.0 s while active detect workers are blocked waiting to put.
            clock2.advance(Duration::from_secs(1));
            e_gate2.release(1);
            assert!(p2.take().is_some());
            in_flight -= 1;
            let desired_after = desired_for(p2.active_widths()[0]);
            while in_flight < desired_after {
                p2.put(SimItem::ok(next_id)).unwrap();
                next_id += 1;
                in_flight += 1;
            }
            dn_widths.push(p2.active_widths()[0]);
        }
        // Drain remaining in-flight items so every retiring worker finishes handing off.
        while p2.live_workers()[0] > p2.active_widths()[0] {
            assert!(
                Instant::now() < scenario_deadline,
                "drain exceeded hard deadline"
            );
            e_gate2.wait_waiting(1);
            e_gate2.release(1);
            assert!(p2.take().is_some());
        }
        assert_eq!(
            p2.active_widths()[0],
            1,
            "expected blocked detect to narrow to floor 1, history={dn_widths:?}"
        );
        p2.wait_live_workers(0, 1);
        e_gate2.open_all();
        p2.shutdown();
    }

    #[test]
    fn online_tuner_reverts_unhelpful_probe_damps_oscillation_and_backs_off() {
        // Unhelpful widen: detect is busy and engine starved, but widening to 2 yields
        // only +1% throughput (< 3% threshold) -> must revert to 1 and back off 2->4->8.
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "rev",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        // At w=1: 1 item / 1.0 s = 1.0 items/s. At w=2: 2 items / 1.98 s = 1.01 items/s (+1% < 3%).
        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            32,
            |_, w| if w == 1 { 1.0 } else { 1.98 },
            0.2,
            SimItem::ok,
        );
        // Must have probed 2 at least once and reverted back to 1.
        assert!(widths.contains(&2), "never probed up: {widths:?}");
        assert_eq!(p.active_widths()[0], 1, "should revert to 1: {widths:?}");
        // Verify backoff grew past initial 2 (probed at most twice in 24 batches).
        let probe_entries = widths.windows(2).filter(|w| w[0] == 1 && w[1] == 2).count();
        assert!(
            probe_entries <= 2,
            "expected exponential backoff to suppress repeated failed probes, got {probe_entries} in {widths:?}"
        );
        p.shutdown();

        // M4: Drive a REAL direction flip (+1 accepted, then workload turns blocked and
        // -1 is accepted) through the pipeline's actual tuner decision code, verifying that
        // reversing direction sets `last_dir == Some(-1)` and triggers backoff == 2.
        let f_clock = FakeClock::new();
        let fd_gate = StageGate::new();
        let fe_gate = StageGate::new();
        let fdg = fd_gate.clone();
        let feg = fe_gate.clone();
        let pf = Pipeline::start_with_options(
            "flip",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 2,
                    auto_tune: true,
                    capacity: 1,
                    run: Arc::new(move |x: SimItem| {
                        fdg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        feg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: f_clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&f_clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open_f = OpenOnDrop(vec![fd_gate.clone(), fe_gate.clone()]);

        // Phase 1: starving detect -> accepts widen 1 -> 2 (`last_dir == Some(1)`, `backoff == 0`).
        let mut next_id = 0u64;
        pf.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        let mut in_detect = 1usize;
        for _ in 0..32 {
            fd_gate.wait_waiting(in_detect);
            pf.wait_stage_phases(0, in_detect as u32, 0, 0);
            pf.wait_stage_phases(1, 0, 0, 1);
            let starve_ms = if in_detect == 1 { 800 } else { 600 };
            f_clock.advance(Duration::from_millis(starve_ms));
            fd_gate.release(in_detect);
            let mut produced = in_detect;
            for _ in 0..in_detect {
                pf.put(SimItem::ok(next_id)).unwrap();
                next_id += 1;
            }
            fd_gate.wait_waiting(in_detect);
            while produced > 0 {
                fe_gate.wait_waiting(1);
                pf.wait_stage_phases(1, 1, 0, 0);
                f_clock.advance(Duration::from_millis(200));
                fe_gate.release(1);
                assert!(pf.take().is_some());
                produced -= 1;
                let w_after = pf.active_widths()[0] as usize;
                while in_detect < w_after {
                    pf.put(SimItem::ok(next_id)).unwrap();
                    next_id += 1;
                    in_detect += 1;
                }
            }
            if pf.tuner.lock().last_dir[0] == Some(1) {
                break;
            }
        }
        assert_eq!(pf.active_widths()[0], 2);
        assert_eq!(pf.tuner.lock().last_dir[0], Some(1));
        assert_eq!(pf.tuner.lock().backoff[0], 0);

        // Phase 2: workload flips to slow engine (blocked detect at w=2) -> accepts shrink
        // 2 -> 1, reversing direction (`last_dir == Some(-1)`) and damping with `backoff == 2`!
        fd_gate.open_all();
        let mut in_flight = pf.gen_tracker.total_in_flight.load(Ordering::Acquire) as u32;
        while in_flight < 5 {
            pf.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            in_flight += 1;
        }
        for _ in 0..48 {
            fe_gate.wait_waiting(1);
            pf.wait_stage_phases(1, 1, 0, 0);
            let target_w = pf.active_widths()[0];
            let live_w = pf.live_workers()[0];
            if in_flight == 3 + target_w && live_w == target_w {
                pf.wait_stage_phases(0, 0, live_w, 0);
            }
            f_clock.advance(Duration::from_secs(1));
            fe_gate.release(1);
            assert!(pf.take().is_some());
            in_flight -= 1;
            let desired = 3 + pf.active_widths()[0];
            while in_flight < desired {
                pf.put(SimItem::ok(next_id)).unwrap();
                next_id += 1;
                in_flight += 1;
            }
            if pf.tuner.lock().last_dir[0] == Some(-1) {
                break;
            }
        }
        assert_eq!(pf.active_widths()[0], 1);
        assert_eq!(pf.tuner.lock().last_dir[0], Some(-1));
        assert_eq!(
            pf.tuner.lock().backoff[0],
            2,
            "direction flip +1 -> -1 through real tuner must set damping backoff == 2"
        );
        fe_gate.open_all();
        pf.shutdown();
    }

    #[test]
    fn online_tuner_reverts_mid_probe_on_stage_failure_and_ignores_failed_items() {
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "fail",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        // Warm up (4 items) + Observing (4 items) -> triggers ProbeUp to 2 on item 8.
        // Inject a failed item right after the probe opens (item id 9) -> must immediately
        // revert the inconclusive probe back to 1 and never keep 2 on failed items.
        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            12,
            |_, _| 1.0,
            0.2,
            |id| {
                if id >= 9 {
                    SimItem::failed(id)
                } else {
                    SimItem::ok(id)
                }
            },
        );
        assert_eq!(
            p.active_widths()[0],
            1,
            "failed items mid-probe must revert to 1 and stay at 1: {widths:?}"
        );
        p.shutdown();
    }

    #[test]
    fn online_tuner_respects_memory_and_cpu_resource_limits() {
        let now = Duration::from_secs(20);
        let limits = ResourceLimits {
            max_cpu_pressure: 0.6,
            min_available_memory_mb: 512.0,
            max_rss_mb: Some(2048.0),
            max_rss_fraction: 0.75,
            max_sample_age: Duration::from_secs(10),
        };
        assert!(limits.allows_widen(
            &ResourceSnapshot {
                cpu_pressure: Some(0.2),
                available_memory_mb: Some(4096.0),
                rss_mb: Some(1024.0),
                total_memory_mb: Some(8192.0),
                captured_at: Some(now),
            },
            now,
        ));
        assert!(!limits.allows_widen(
            &ResourceSnapshot {
                cpu_pressure: Some(0.6),
                ..healthy_snapshot(now)
            },
            now,
        ));
        assert!(!limits.allows_widen(
            &ResourceSnapshot {
                available_memory_mb: Some(256.0),
                ..healthy_snapshot(now)
            },
            now,
        ));
        assert!(!limits.allows_widen(
            &ResourceSnapshot {
                rss_mb: Some(2048.0),
                ..healthy_snapshot(now)
            },
            now,
        ));
        assert!(!limits.allows_widen(
            &ResourceSnapshot {
                rss_mb: Some(1500.0),
                total_memory_mb: Some(2000.0),
                ..healthy_snapshot(now)
            },
            now,
        ));

        // Under high memory pressure, starving detect must NOT widen; once pressure clears,
        // it widens normally.
        let under_pressure = Arc::new(AtomicBool::new(true));
        let under_pressure_c = under_pressure.clone();
        let clock = FakeClock::new();
        let probe_clock = clock.clone();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "res",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                resource_limits: limits,
                resource_probe: Some(Arc::new(move || {
                    let now = probe_clock.now();
                    if under_pressure_c.load(Ordering::Acquire) {
                        ResourceSnapshot {
                            cpu_pressure: Some(0.8),
                            available_memory_mb: Some(128.0),
                            rss_mb: Some(3000.0),
                            total_memory_mb: Some(4096.0),
                            captured_at: Some(now),
                        }
                    } else {
                        healthy_snapshot(now)
                    }
                })),
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        let p_clear = under_pressure.clone();
        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            24,
            move |batch, _| {
                if batch == 10 {
                    p_clear.store(false, Ordering::Release);
                }
                1.0
            },
            0.2,
            SimItem::ok,
        );
        assert!(
            widths[..10].iter().all(|&w| w == 1),
            "widened while under resource pressure: {widths:?}"
        );
        assert!(
            p.active_widths()[0] >= 2,
            "failed to widen after resource pressure cleared: {widths:?}"
        );
        p.shutdown();
    }

    #[test]
    fn spawn_failure_keeps_previous_width_and_shutdown_during_probe_joins_cleanly() {
        // Inject a spawn failure for worker index >= 2: widening from 1 -> 3 spawns worker 1,
        // fails on worker 2, and MUST leave width consistently at 1 (with worker 1 parked).
        let spawns = Arc::new(AtomicU64::new(0));
        let spawns_c = spawns.clone();
        let failing_spawn: SpawnFn = Arc::new(move |name, f| {
            let n = spawns_c.fetch_add(1, Ordering::SeqCst);
            if n >= 2 {
                return Err(std::io::Error::other("injected spawn failure"));
            }
            default_spawn(name, f)
        });
        let p = Pipeline::start_with_options(
            "sf",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 4,
                auto_tune: true,
                capacity: 4,
                run: Arc::new(|x: u64| x),
            }],
            4,
            None,
            PipelineOptions {
                spawn_fn: Some(failing_spawn),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        assert!(p.set_stage_workers(0, 3).is_err());
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.live_workers()[0], 1);
        p.shutdown();

        // M4: Actually open a real probe via `take()` + fake clock (verifying `TunePhase::Probe`),
        // use production `on_panic: None`, force a real worker panic + `invalidate_probe` +
        // concurrent resize + `shutdown` + `drop`, and assert bounded join.
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let panic_armed = Arc::new(AtomicBool::new(false));
        let panic_armed_c = panic_armed.clone();
        let panicked = Arc::new(AtomicBool::new(false));
        let panicked_c = panicked.clone();
        let p2 = Pipeline::start_with_options(
            "race",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 4,
                    auto_tune: true,
                    capacity: 2,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        if panic_armed_c.load(Ordering::Acquire)
                            && !panicked_c.swap(true, Ordering::SeqCst)
                        {
                            panic!("boom mid-probe");
                        }
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 2,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            4,
            None, // Production uses `on_panic = None`!
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 2,
                    min_secs: 1.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open2 = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);

        // Drive Warmup (2) + Observing (2) through `take()` + fake clock to open a REAL probe!
        let mut next_id = 0u64;
        p2.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        for _ in 0..4 {
            d_gate.wait_waiting(1);
            p2.wait_stage_phases(0, 1, 0, 0);
            p2.wait_stage_phases(1, 0, 0, 1);
            clock.advance(Duration::from_millis(800));
            d_gate.release(1);
            p2.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            e_gate.wait_waiting(1);
            p2.wait_stage_phases(1, 1, 0, 0);
            clock.advance(Duration::from_millis(200));
            e_gate.release(1);
            assert!(p2.take().is_some());
        }
        assert!(
            matches!(p2.tuner.lock().phase, TunePhase::Probe { .. }),
            "a real probe must be open before triggering panic/resize/shutdown"
        );
        assert_eq!(p2.active_widths()[0], 2);

        // Arm the real worker panic and feed items so a worker actually panics mid-probe!
        panic_armed.store(true, Ordering::Release);
        p2.put(SimItem::ok(next_id)).unwrap();
        d_gate.wait_waiting(2);
        d_gate.open_all();
        e_gate.open_all();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !panicked.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "worker panic never fired mid-probe"
            );
            std::thread::yield_now();
        }
        // Exercise direct cancel invalidation, concurrent resizer and shutdown while probe is active.
        p2.invalidate_probe();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let p2_resizer = p2.clone();
        let resizer = std::thread::spawn(move || {
            for w in [2, 3, 1, 4, 2, 1] {
                let _ = p2_resizer.set_stage_workers(0, w);
            }
        });
        let p2_closer = p2.clone();
        let closer = std::thread::spawn(move || {
            p2_closer.shutdown();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown hung during concurrent resize/panic");
        resizer.join().unwrap();
        closer.join().unwrap();
        // Post-shutdown resize must refuse cleanly without spawning.
        assert!(p2.set_stage_workers(0, 3).is_err());
        drop(p2);
    }

    #[test]
    fn interleaved_streams_under_live_resizing_match_fixed_output() {
        // Pipeline-level conservation check across forced resizes (1 -> 3 -> 1 -> 2) with
        // a delayed early item; full production-sink ordering and byte-exact sidecar identity
        // are proven in `session::tests::i7_overlapping_volumes_under_live_resizing_match_fixed_sidecars_and_progress`.
        let run_case = |resize: bool| -> (Vec<u64>, Vec<u64>) {
            let p0_ready = Arc::new((Mutex::new(false), Condvar::new()));
            let p0_ready_c = p0_ready.clone();
            let p = Pipeline::start_with_options(
                if resize { "live" } else { "fixed" },
                vec![
                    StageDef {
                        key: "detect".into(),
                        name: "d".into(),
                        device: "cpu".into(),
                        device_bound: false,
                        workers: 1,
                        ceiling: 3,
                        auto_tune: false,
                        capacity: 2,
                        run: Arc::new(move |(vol, idx): (u8, u64)| {
                            if resize && vol == 0 && idx == 12 {
                                let (mu, cv) = &*p0_ready_c;
                                let mut done = mu.lock();
                                let deadline = Instant::now() + Duration::from_secs(5);
                                while !*done {
                                    assert!(Instant::now() < deadline);
                                    cv.wait_for(&mut done, Duration::from_millis(50));
                                }
                            }
                            if resize && vol == 0 && idx == 13 {
                                let (mu, cv) = &*p0_ready_c;
                                *mu.lock() = true;
                                cv.notify_all();
                            }
                            (vol, idx * 3 + 1)
                        }),
                    },
                    StageDef {
                        key: "engine".into(),
                        name: "e".into(),
                        device: "gpu:0".into(),
                        device_bound: true,
                        workers: 1,
                        ceiling: 1,
                        auto_tune: false,
                        capacity: 2,
                        run: Arc::new(|(vol, val): (u8, u64)| (vol, val + 10)),
                    },
                ],
                3,
                None,
                PipelineOptions {
                    live_widths: resize,
                    ..PipelineOptions::default()
                },
            )
            .unwrap();
            let p_feed = p.clone();
            let feeder = std::thread::spawn(move || {
                for i in 0..40u64 {
                    p_feed.put((0, i)).unwrap();
                    p_feed.put((1, i)).unwrap();
                }
            });
            let (mut v0, mut v1) = (Vec::new(), Vec::new());
            for seen in 0..80 {
                if resize {
                    match seen {
                        10 => assert_eq!(p.set_stage_workers(0, 3).unwrap(), 3),
                        35 => assert_eq!(p.set_stage_workers(0, 1).unwrap(), 1),
                        55 => assert_eq!(p.set_stage_workers(0, 2).unwrap(), 2),
                        _ => {}
                    }
                }
                let (vol, val) = p.take().unwrap();
                if vol == 0 {
                    v0.push(val);
                } else {
                    v1.push(val);
                }
            }
            feeder.join().unwrap();
            p.shutdown();
            v0.sort_unstable();
            v1.sort_unstable();
            (v0, v1)
        };
        assert_eq!(run_case(false), run_case(true));
    }

    #[test]
    fn queue_single_lock_ready_pop_preserves_depth_integral_fifo_and_wakeups() {
        // 1. Leave one item queued for two clock seconds, then pop via ready fast path:
        //    expect exactly 2.0 item-seconds, 1 get, 0 starved events, 0 idle hook calls.
        let clock = FakeClock::new();
        let q = Arc::new(Queue::<u64>::with_clock("q", 1, clock.clone()));
        q.put(10).unwrap();
        clock.advance(Duration::from_secs(2));
        let mut hook_calls = 0usize;
        let got = q.get_admitted_with_idle_hook(|| true, || hook_calls += 1);
        assert!(matches!(got, Dequeue::Item(10, _)));
        assert_eq!(hook_calls, 0);
        let r = q.report(2.0);
        assert!((r.depth_seconds - 2.0).abs() < 1e-9, "{r:?}");
        assert!((r.mean_depth - 1.0).abs() < 1e-9, "{r:?}");
        assert_eq!(r.puts, 1);
        assert_eq!(r.gets, 1);
        assert_eq!(r.starved_events, 0);
        assert_eq!(r.starved_seconds, 0.0);

        // 2. Capacity-one blocked producer wakes promptly when ready pop removes the head.
        q.put(20).unwrap();
        let q_prod = q.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let prod = std::thread::spawn(move || {
            q_prod.put(21).unwrap();
            let _ = done_tx.send(());
        });
        // Wait until producer is actually blocked on `room.wait` inside capacity-1 queue.
        q.wait_waiting_producers(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(
            done_rx.try_recv().is_err(),
            "producer should have blocked on full capacity-1 queue"
        );
        // Popping item 20 must wake the blocked producer so item 21 enters cleanly.
        assert!(matches!(
            q.get_admitted_with_idle_hook(|| true, || hook_calls += 1),
            Dequeue::Item(20, _)
        ));
        assert_eq!(hook_calls, 0);
        done_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("blocked producer did not wake");
        prod.join().unwrap();
        assert!(matches!(
            q.get_admitted_with_idle_hook(|| true, || hook_calls += 1),
            Dequeue::Item(21, _)
        ));
        assert_eq!(q.report(2.0).gets, 3);

        // 3. Finish with buffered work: drains buffered items in FIFO order without running
        //    idle hook, then returns Done.
        let q_fin = Queue::<u64>::with_clock("fin", 4, clock.clone());
        q_fin.put(1).unwrap();
        q_fin.put(2).unwrap();
        q_fin.finish();
        let mut fin_hooks = 0usize;
        assert!(matches!(
            q_fin.get_admitted_with_idle_hook(|| true, || fin_hooks += 1),
            Dequeue::Item(1, _)
        ));
        assert!(matches!(
            q_fin.get_admitted_with_idle_hook(|| true, || fin_hooks += 1),
            Dequeue::Item(2, _)
        ));
        assert!(matches!(
            q_fin.get_admitted_with_idle_hook(|| true, || fin_hooks += 1),
            Dequeue::Done
        ));
        assert_eq!(fin_hooks, 0);
        assert_eq!(q_fin.report(1.0).gets, 2);
        assert_eq!(q_fin.report(1.0).starved_events, 0);

        // 4. Close with waiting consumers: idle hook runs outside the lock (verified by
        //    touching the queue inside the hook without deadlocking), and close wakes
        //    waiters promptly with Done.
        let q_close = Arc::new(Queue::<u64>::with_clock("close", 2, clock.clone()));
        let (in_hook_tx, in_hook_rx) = std::sync::mpsc::channel();
        let q_c = q_close.clone();
        let waiter = std::thread::spawn(move || {
            q_c.get_admitted_with_idle_hook(
                || true,
                || {
                    // Proves the queue lock is NOT held during the idle cache-release hook.
                    let _ = q_c.report(1.0);
                    let _ = in_hook_tx.send(());
                },
            )
        });
        in_hook_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Close while consumer is waiting (or about to reacquire and wait).
        q_close.close();
        assert!(matches!(waiter.join().unwrap(), Dequeue::Done));
    }

    #[test]
    fn queue_competing_consumer_between_cache_release_and_recheck() {
        // Consumer 1 sees empty queue, drops lock and enters idle hook.
        // While consumer 1 is in the idle hook:
        //   - producer pushes item 100
        //   - competing consumer 2 pops item 100 before consumer 1 reacquires the lock!
        // Consumer 1 must then enter the wait loop cleanly (not lose/duplicate anything)
        // and receive item 101 when pushed next, charging only its actual wait time.
        let clock = FakeClock::new();
        let q = Arc::new(Queue::<u64>::with_clock("race", 2, clock.clone()));
        let (hook_entered_tx, hook_entered_rx) = std::sync::mpsc::channel();
        let (hook_resume_tx, hook_resume_rx) = std::sync::mpsc::channel();

        let q1 = q.clone();
        let c1 = std::thread::spawn(move || {
            q1.get_admitted_with_idle_hook(
                || true,
                || {
                    let _ = hook_entered_tx.send(());
                    let _ = hook_resume_rx.recv();
                },
            )
        });

        hook_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        // While c1 is outside the lock in its idle hook, push 100 and let c2 steal it.
        q.put(100).unwrap();
        assert_eq!(q.get(), Some(100));

        // Now let c1 resume: queue is empty again, so c1 must enter `work.wait`.
        hook_resume_tx.send(()).unwrap();
        // M4: Wait deterministically until c1 is actually inside `work.wait` (no yield race),
        // then advance the fake clock by 3 s and push item 101.
        q.wait_waiting_consumers(1);
        clock.advance(Duration::from_secs(3));
        q.put(101).unwrap();
        match c1.join().unwrap() {
            Dequeue::Item(101, waited) => assert!((waited - 3.0).abs() < 1e-9, "waited={waited}"),
            other => panic!("expected Dequeue::Item(101, 3.0), got {other:?}"),
        }
        let r = q.report(3.0);
        assert_eq!(r.puts, 2);
        assert_eq!(r.gets, 2);
        assert_eq!(r.starved_events, 1);
        assert!((r.starved_seconds - 3.0).abs() < 1e-9, "{r:?}");
    }

    /// M1: When `admitted()` flips from true to false between the initial empty-queue check
    /// and re-acquiring the queue lock after the idle cache-release hook, `wait_and_pop`
    /// must return `Dequeue::Retired` without recording a starvation event or wait time.
    #[test]
    fn m1_wait_and_pop_records_zero_starved_when_admission_flips_before_wait() {
        let clock = FakeClock::new();
        let q = Queue::<u64>::with_clock("retire", 2, clock.clone());
        let admitted = AtomicBool::new(true);
        let clock_c = clock.clone();
        let got = q.get_admitted_with_idle_hook(
            || admitted.load(Ordering::Acquire),
            || {
                // Simulate time passing in cache release and concurrent shrink retiring this worker.
                clock_c.advance(Duration::from_secs(2));
                admitted.store(false, Ordering::Release);
            },
        );
        assert!(matches!(got, Dequeue::Retired));
        let r = q.report(2.0);
        assert_eq!(r.starved_events, 0);
        assert_eq!(r.starved_seconds, 0.0);
    }

    /// I2: A reporter paused right before acquiring snapshot locks while another thread
    /// advances the clock from 8 s to 10 s and completes work must still observe one
    /// consistent instant (elapsed == 10 s matching the 10 s counters, never 125% busy
    /// or mean_depth > capacity).
    #[test]
    fn concurrent_report_snapshot_is_consistent_across_worker_transition() {
        let clock = FakeClock::new();
        let gate = StageGate::new();
        let (paused_tx, paused_rx) = std::sync::mpsc::channel::<()>();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
        let paused_tx = Arc::new(Mutex::new(Some(paused_tx)));
        let resume_rx = Arc::new(Mutex::new(Some(resume_rx)));
        let g = gate.clone();

        let p = Pipeline::start_with_options(
            "snap",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 2,
                auto_tune: false,
                capacity: 1,
                run: Arc::new(move |x: u64| {
                    g.enter();
                    x
                }),
            }],
            2,
            None,
            PipelineOptions {
                clock: clock.clone(),
                live_widths: true,
                before_report_lock: Some(Arc::new(move || {
                    if let Some(tx) = paused_tx.lock().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = resume_rx.lock().take() {
                        let _ = rx.recv();
                    }
                })),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![gate.clone()]);

        // Worker starts busy at t=0, advances to t=8 s.
        p.put(1).unwrap();
        gate.wait_waiting(1);
        p.wait_stage_phases(0, 1, 0, 0);
        clock.advance(Duration::from_secs(8));

        // Start a reporter thread that pauses right before locking at t=8 s.
        let p_rep = p.clone();
        let reporter = std::thread::spawn(move || p_rep.report());
        paused_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While the reporter is paused, advance the clock to 10 s and finish item 1.
        clock.advance(Duration::from_secs(2));
        gate.release(1);
        assert_eq!(p.take(), Some(1));

        // Resume the reporter: its snapshot must reflect one consistent cut at t=10 s.
        resume_tx.send(()).unwrap();
        let r = reporter.join().unwrap();
        assert!((r.elapsed_seconds - 10.0).abs() < 1e-9, "{r:?}");
        assert_eq!(r.items, 1);
        assert_eq!(r.stages[0].worker_seconds, Some(10.0));
        assert!((r.stages[0].busy_seconds - 10.0).abs() < 1e-9, "{r:?}");
        assert!(
            r.stages[0].utilisation <= 1.0 + 1e-9,
            "utilisation exceeded 100%: {:?}",
            r.stages[0]
        );
        for q in &r.queues {
            assert!(
                q.mean_depth <= f64::from(q.capacity) + 1e-9,
                "mean_depth exceeded capacity: {q:?}"
            );
        }
        p.shutdown();
    }

    /// I1: Fixed-width runs (including benchmarks and disabled tuning) must match trunk's
    /// completed-interval counters field for field: idle 2 s then 3 s into a 5 s item
    /// commits zero busy/starved at t=5 s (0% utilisation), then commits 5 busy / 2 starved
    /// on completion at t=7 s, and never emits `worker_seconds`.
    #[test]
    fn fixed_width_report_matches_trunk_field_for_field() {
        let clock = FakeClock::new();
        let gate = StageGate::new();
        let g = gate.clone();
        let p = Pipeline::start_with_clock(
            "fixed",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 1,
                auto_tune: false,
                capacity: 1,
                run: Arc::new(move |x: u64| {
                    g.enter();
                    x
                }),
            }],
            2,
            None,
            clock.clone(),
        )
        .unwrap();
        let _open = OpenOnDrop(vec![gate.clone()]);

        // Wait until the worker is actually blocked waiting on the empty input queue,
        // then stay idle for 2 s before the first item arrives.
        p.queues[0].wait_waiting_consumers(1);
        clock.advance(Duration::from_secs(2));
        p.put(1).unwrap();
        gate.wait_waiting(1);

        // 3 s into the first 5 s item (t = 5 s): trunk has NOT committed starved or busy yet.
        clock.advance(Duration::from_secs(3));
        let mid = p.report();
        assert!((mid.elapsed_seconds - 5.0).abs() < 1e-9);
        assert_eq!(mid.items, 0);
        assert_eq!(mid.stages[0].workers, 1);
        assert_eq!(mid.stages[0].items, 0);
        assert_eq!(mid.stages[0].busy_seconds, 0.0);
        assert_eq!(mid.stages[0].starved_seconds, 0.0);
        assert_eq!(mid.stages[0].blocked_seconds, 0.0);
        assert_eq!(mid.stages[0].worker_seconds, None);
        assert_eq!(mid.stages[0].utilisation, 0.0);
        assert!(mid.to_value()["stages"][0].get("worker_seconds").is_none());

        // 2 s more busy, then item finishes at t = 7 s (0 s blocked).
        clock.advance(Duration::from_secs(2));
        gate.release(1);
        assert_eq!(p.take(), Some(1));
        let end = p.report();
        assert!((end.elapsed_seconds - 7.0).abs() < 1e-9);
        assert_eq!(end.items, 1);
        assert_eq!(end.stages[0].items, 1);
        assert!((end.stages[0].busy_seconds - 5.0).abs() < 1e-9);
        assert!((end.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert_eq!(end.stages[0].blocked_seconds, 0.0);
        assert_eq!(end.stages[0].worker_seconds, None);
        assert!((end.stages[0].utilisation - (5.0 / 7.0)).abs() < 1e-9);

        // Delta from t=5 s mark to t=7 s matches trunk's completed-interval difference.
        let delta = end.since(Some(&mid));
        assert!((delta.elapsed_seconds - 2.0).abs() < 1e-9);
        assert!((delta.stages[0].busy_seconds - 5.0).abs() < 1e-9);
        assert!((delta.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert_eq!(delta.stages[0].worker_seconds, None);
        let summary = bunko_sched::congestion::summarize(&end.to_value()).unwrap();
        assert_eq!(summary["stages"][0]["busy_pct"], serde_json::json!(71.4));
        assert_eq!(summary["stages"][0]["starved_pct"], serde_json::json!(28.6));

        p.shutdown();
    }

    /// I4: Alternating workload noise (4.16 s / 4.00 s) must not falsely accept a widen.
    #[test]
    fn i4_alternating_noise_cannot_falsely_accept_widen() {
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "noise",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        // Throughput alternates every 4 items between 1.04 s/item and 1.00 s/item regardless
        // of width (zero real gain from widening, only +4% alternating noise).
        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            32,
            |batch, w| {
                // Keep per-item throughput alternating 1.04 s vs 1.00 s across 4-item blocks
                // independent of worker count w.
                let per_item = if (batch / 4) % 2 == 1 { 1.04 } else { 1.00 };
                per_item * f64::from(w)
            },
            0.2,
            SimItem::ok,
        );
        assert!(
            !widths.contains(&3),
            "alternating +4% noise must never widen to 3: {widths:?}"
        );
        assert_eq!(
            p.tuner.lock().last_dir[0],
            None,
            "alternating +4% noise must never accept any widen: {widths:?}"
        );
        p.shutdown();
    }

    /// I5: A worker panic with `on_panic == None` (dropped item, never reaches `take`)
    /// must immediately invalidate and revert an active probe.
    #[test]
    fn i5_dropped_worker_panic_invalidates_active_probe() {
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let panicked = Arc::new(AtomicBool::new(false));
        let panicked_c = panicked.clone();
        let p = Pipeline::start_with_options(
            "panic-drop",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        if x.id == 9 && !panicked_c.swap(true, Ordering::SeqCst) {
                            panic!("simulated dropped stage panic");
                        }
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None, // Production uses `on_panic = None`!
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);

        // Warmup (4) + Observing (4) at w=1 -> opens ProbeUp to w=2 on item 7.
        let mut next_id = 0u64;
        p.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        for _ in 0..8 {
            d_gate.wait_waiting(1);
            p.wait_stage_phases(0, 1, 0, 0);
            p.wait_stage_phases(1, 0, 0, 1);
            clock.advance(Duration::from_millis(800));
            d_gate.release(1);
            p.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            e_gate.wait_waiting(1);
            p.wait_stage_phases(1, 1, 0, 0);
            clock.advance(Duration::from_millis(200));
            e_gate.release(1);
            assert!(p.take().is_some());
        }
        assert_eq!(p.active_widths()[0], 2, "probe should now be open at w=2");
        // Put item 9 and 10 (item 10 will panic and be dropped with on_panic=None!).
        p.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        p.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        d_gate.wait_waiting(2);
        d_gate.release(2);
        // Wait until the panic has actually run before taking item 9 so the ordering is
        // completely deterministic (no race between worker panic and take()).
        let deadline = Instant::now() + Duration::from_secs(5);
        while !p.discontinuity.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for panic flag"
            );
            std::thread::yield_now();
        }
        // Item 9 reaches engine; item 10 panicked and disappeared; push item 11 so pipeline
        // is not empty when item 9 exits take().
        p.put(SimItem::ok(next_id)).unwrap();
        e_gate.wait_waiting(1);
        clock.advance(Duration::from_millis(200));
        e_gate.release(1);
        assert!(p.take().is_some());
        assert_eq!(
            p.active_widths()[0],
            1,
            "dropped worker panic (on_panic=None) must immediately revert active probe to 1"
        );
        d_gate.open_all();
        e_gate.open_all();
        p.shutdown();
    }

    /// I6: Missing, stale, or nested cgroup v2/v1 pressure readings must fail closed.
    #[test]
    fn i6_missing_stale_and_nested_cgroup_pressure_blocks_widening() {
        let now = Duration::from_secs(30);
        let limits = ResourceLimits::default();
        assert!(
            !limits.allows_widen(&ResourceSnapshot::default(), now),
            "empty ResourceSnapshot must fail closed"
        );
        assert!(
            !limits.allows_widen(
                &ResourceSnapshot {
                    cpu_pressure: None,
                    ..healthy_snapshot(now)
                },
                now,
            ),
            "missing cpu_pressure must fail closed"
        );
        assert!(
            !limits.allows_widen(
                &ResourceSnapshot {
                    captured_at: None,
                    ..healthy_snapshot(now)
                },
                now,
            ),
            "missing captured_at must fail closed"
        );
        assert!(
            !limits.allows_widen(&healthy_snapshot(Duration::from_secs(10)), now),
            "stale sample (> max_sample_age) must fail closed"
        );
        assert!(
            !limits.allows_widen(&healthy_snapshot(Duration::from_secs(35)), now),
            "future-skewed sample must fail closed"
        );

        // Fake Linux /proc + nested cgroup v2 tree: host has 64 GiB free and unlimited
        // cgroup root, but an ancestor cgroup caps memory with only 100 MiB headroom.
        let tmp = tempfile::tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let cg_root = tmp.path().join("cgroup");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir_all(proc_root.join("pressure")).unwrap();
        let parent_cg = cg_root.join("kubepods.slice");
        let leaf_cg = parent_cg.join("pod-abc");
        std::fs::create_dir_all(&leaf_cg).unwrap();
        std::fs::write(
            proc_root.join("meminfo"),
            "MemTotal:       67108864 kB\nMemAvailable:   60000000 kB\n",
        )
        .unwrap();
        std::fs::write(proc_root.join("self/status"), "VmRSS:\t  524288 kB\n").unwrap();
        std::fs::write(
            proc_root.join("pressure/cpu"),
            "some avg10=1.00 avg60=1.00 avg300=1.00 total=100\n",
        )
        .unwrap();
        std::fs::write(
            proc_root.join("self/cgroup"),
            "0::/kubepods.slice/pod-abc\n",
        )
        .unwrap();
        // Root is unlimited.
        std::fs::write(cg_root.join("memory.max"), "max\n").unwrap();
        std::fs::write(cg_root.join("memory.current"), "104857600\n").unwrap();
        // Ancestor caps at 2 GiB with 1.9 GiB used => only ~100 MiB headroom!
        let two_gib: u64 = 2 * 1024 * 1024 * 1024;
        let used_parent: u64 = two_gib - 100 * 1024 * 1024;
        std::fs::write(parent_cg.join("memory.max"), format!("{two_gib}\n")).unwrap();
        std::fs::write(parent_cg.join("memory.current"), format!("{used_parent}\n")).unwrap();
        // Leaf is unlimited itself.
        std::fs::write(leaf_cg.join("memory.max"), "max\n").unwrap();
        std::fs::write(leaf_cg.join("memory.current"), "536870912\n").unwrap();

        let snap = read_linux_resource_snapshot(&proc_root, &cg_root, now);
        assert!(
            (snap.available_memory_mb.unwrap() - 100.0).abs() < 1e-6,
            "expected nested ancestor headroom 100 MiB, got {snap:?}"
        );
        assert!(
            !limits.allows_widen(&snap, now),
            "nested cgroup memory headroom 100 MiB must block widening despite 60 GiB host RAM"
        );

        // Relax ancestor memory headroom to 1 GiB, but inject local cgroup CPU PSI 0.75
        // while host /proc/pressure/cpu stays 0.01 -> must still block widening.
        std::fs::write(
            parent_cg.join("memory.current"),
            format!("{}\n", 1024u64 * 1024 * 1024),
        )
        .unwrap();
        std::fs::write(
            leaf_cg.join("cpu.pressure"),
            "some avg10=75.00 avg60=50.00 avg300=20.00 total=999\n",
        )
        .unwrap();
        let snap_psi = read_linux_resource_snapshot(&proc_root, &cg_root, now);
        assert_eq!(snap_psi.cpu_pressure, Some(0.75));
        assert!(
            !limits.allows_widen(&snap_psi, now),
            "local cgroup CPU PSI 0.75 must block widening despite quiet host PSI"
        );

        // Clear local CPU PSI -> now healthy and allowed!
        std::fs::write(
            leaf_cg.join("cpu.pressure"),
            "some avg10=2.00 avg60=1.00 avg300=1.00 total=10\n",
        )
        .unwrap();
        let snap_ok = read_linux_resource_snapshot(&proc_root, &cg_root, now);
        assert!(
            limits.allows_widen(&snap_ok, now),
            "healthy nested cgroup snapshot should allow widening: {snap_ok:?}"
        );

        // cgroup v1 memory hierarchy with 100 MiB left also blocks widening.
        let v1_leaf = cg_root.join("memory/docker/c1");
        std::fs::create_dir_all(&v1_leaf).unwrap();
        std::fs::write(proc_root.join("self/cgroup"), "4:memory:/docker/c1\n").unwrap();
        std::fs::write(
            v1_leaf.join("memory.limit_in_bytes"),
            format!("{two_gib}\n"),
        )
        .unwrap();
        std::fs::write(
            v1_leaf.join("memory.usage_in_bytes"),
            format!("{used_parent}\n"),
        )
        .unwrap();
        let snap_v1 = read_linux_resource_snapshot(&proc_root, &cg_root, now);
        assert!(
            (snap_v1.available_memory_mb.unwrap() - 100.0).abs() < 1e-6,
            "cgroup v1 headroom mismatch: {snap_v1:?}"
        );
        assert!(!limits.allows_widen(&snap_v1, now));
    }

    /// I4: Old-width backlog sitting in a deep queue (16 slots) and out-of-order
    /// completion must completely drain before a shrink probe starts measuring; once
    /// drained, a slower 1-worker stage must revert back to 2.
    #[test]
    fn i4_probe_waits_for_deep_old_width_backlog_before_measuring() {
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "backlog",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 2,
                    ceiling: 2,
                    auto_tune: true,
                    capacity: 16,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            24,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 20.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);

        // Pack the 16-slot `detect->engine` queue completely full AND block both detect
        // workers on it so detect looks 100% blocked while engine finishes 1 item / 0.5 s.
        d_gate.open_all();
        let mut next_id = 0u64;
        // 1 in engine + 16 in detect->engine + 2 blocked detect workers = 19 items.
        for _ in 0..19 {
            p.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
        }
        // Drive 8 items (Warmup 4 + Observing 4) at 0.5 s/item => triggers ProbeDown 2 -> 1!
        for _ in 0..8 {
            e_gate.wait_waiting(1);
            p.wait_stage_phases(1, 1, 0, 0);
            p.wait_stage_phases(0, 0, 2, 0);
            clock.advance(Duration::from_millis(500));
            e_gate.release(1);
            assert!(p.take().is_some());
            p.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
        }
        assert_eq!(
            p.active_widths()[0],
            1,
            "blocked detect should have opened ProbeDown to 1"
        );
        // Right now 16+ old-width items sit in `detect->engine` AND worker 1 is still
        // blocked retiring! Even if all 16 old-width items drain fast (0.5 s each,
        // matching the old rate!), the probe MUST NOT accept the shrink yet.
        for _ in 0..16 {
            e_gate.wait_waiting(1);
            clock.advance(Duration::from_millis(500));
            e_gate.release(1);
            assert!(p.take().is_some());
        }
        // Now the retiring worker has parked (`live_workers == 1`) and old backlog drained.
        // Feed fresh items that take 1.2 s each at w=1 (rate drops from 2.0 to 0.83 pps):
        // the probe MUST measure those new-width items and revert back to w=2!
        p.wait_live_workers(0, 1);
        for _ in 0..12 {
            p.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            e_gate.wait_waiting(1);
            clock.advance(Duration::from_millis(1200));
            e_gate.release(1);
            assert!(p.take().is_some());
        }
        assert_eq!(
            p.active_widths()[0],
            2,
            "shrink probe must not accept on old-width backlog and must revert once new-width work is slower"
        );
        e_gate.open_all();
        p.shutdown();
    }

    /// I4: Starvation in `Observing` restarts `Warmup`, backoff N skips N complete
    /// observation windows, discontinuity rollback increases backoff, and exact 1.03 / 0.98
    /// boundaries are inclusive.
    #[test]
    fn i4_starvation_restarts_warmup_backoff_skips_full_windows_and_exact_boundaries() {
        // 1. Backoff skipping + discontinuity backoff + starvation -> Warmup:
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "cd",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 20.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);

        // Prime 1 item.
        let mut next_id = 0u64;
        p.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        let run_one_w1 = |next_id: &mut u64, starve_ms: u64, detect_ms: u64, eng_ms: u64| {
            if starve_ms > 0 {
                // Keep queue empty before putting the next item? Here item is already in detect;
                // advance after releasing so detect briefly starves before next put.
                d_gate.wait_waiting(1);
                p.wait_stage_phases(0, 1, 0, 0);
                clock.advance(Duration::from_millis(detect_ms));
                d_gate.release(1);
                p.wait_stage_phases(0, 0, 0, 1);
                clock.advance(Duration::from_millis(starve_ms));
                p.put(SimItem::ok(*next_id)).unwrap();
                *next_id += 1;
                e_gate.wait_waiting(1);
                clock.advance(Duration::from_millis(eng_ms));
                e_gate.release(1);
                assert!(p.take().is_some());
            } else {
                d_gate.wait_waiting(1);
                p.wait_stage_phases(0, 1, 0, 0);
                p.wait_stage_phases(1, 0, 0, 1);
                clock.advance(Duration::from_millis(detect_ms));
                d_gate.release(1);
                p.put(SimItem::ok(*next_id)).unwrap();
                *next_id += 1;
                e_gate.wait_waiting(1);
                p.wait_stage_phases(1, 1, 0, 0);
                clock.advance(Duration::from_millis(eng_ms));
                e_gate.release(1);
                assert!(p.take().is_some());
            }
        };

        // Window 1 (Warmup -> Observing): 4 clean items.
        for _ in 0..4 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert!(matches!(p.tuner.lock().phase, TunePhase::Observing));

        // Window 2 (starved > 25% in Observing): MUST return to Warmup (not stay Observing!).
        for _ in 0..4 {
            run_one_w1(&mut next_id, 600, 200, 200);
        }
        assert!(
            matches!(p.tuner.lock().phase, TunePhase::Warmup),
            "starved window in Observing must restart Warmup"
        );

        // Fresh Warmup (4 clean) -> Observing -> Observing (4 clean) -> ProbeUp to w=2!
        for _ in 0..8 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert_eq!(p.active_widths()[0], 2);

        // Discontinuity rollback via invalidate_probe() MUST revert to 1 AND set backoff=2!
        p.invalidate_probe();
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.tuner.lock().backoff[0], 2);
        assert!(matches!(p.tuner.lock().phase, TunePhase::Warmup));

        // Drain any second worker back to 1 live worker.
        p.wait_live_workers(0, 1);
        // 1 Warmup window (4 clean) -> Observing (backoff still 2).
        for _ in 0..4 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.tuner.lock().backoff[0], 2);
        // Observation window 1 skipped (backoff 2 -> 1), width MUST stay 1!
        for _ in 0..4 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.tuner.lock().backoff[0], 1);
        // Observation window 2 skipped (backoff 1 -> 0), width MUST STILL stay 1!
        for _ in 0..4 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert_eq!(p.active_widths()[0], 1);
        assert_eq!(p.tuner.lock().backoff[0], 0);
        // Observation window 3 eligible -> opens ProbeUp to 2!
        for _ in 0..4 {
            run_one_w1(&mut next_id, 0, 800, 200);
        }
        assert_eq!(
            p.active_widths()[0],
            2,
            "expected probe to open after skipping 2 full observation windows"
        );
        d_gate.open_all();
        e_gate.open_all();
        p.shutdown();

        // 2. Exact inclusive 1.03 widen boundary (using exact nanosecond-clean durations):
        //    At w=1: 1.030 s/item => prev_rate = 4 / 4.120.
        //    At w=2: 2.000 s per 2-item batch => rate = 4 / 4.000 = 1.000 == prev_rate * 1.03!
        //    At w=2: 2.010 s per 2-item batch => rate = 4 / 4.020 < prev_rate * 1.03 (reverts!).
        let run_widen_boundary = |w2_batch_secs: f64| -> (u32, Option<i8>) {
            let clock = FakeClock::new();
            let d_gate = StageGate::new();
            let e_gate = StageGate::new();
            let dg = d_gate.clone();
            let eg = e_gate.clone();
            let p = Pipeline::start_with_options(
                "bnd",
                vec![
                    StageDef {
                        key: "detect".into(),
                        name: "d".into(),
                        device: "cpu".into(),
                        device_bound: false,
                        workers: 1,
                        ceiling: 2,
                        auto_tune: true,
                        capacity: 4,
                        run: Arc::new(move |x: SimItem| {
                            dg.enter();
                            x
                        }),
                    },
                    StageDef {
                        key: "engine".into(),
                        name: "e".into(),
                        device: "gpu:0".into(),
                        device_bound: true,
                        workers: 1,
                        ceiling: 1,
                        auto_tune: false,
                        capacity: 4,
                        run: Arc::new(move |x: SimItem| {
                            eg.enter();
                            x
                        }),
                    },
                ],
                8,
                None,
                PipelineOptions {
                    clock: clock.clone(),
                    tune: TuneConfig {
                        min_items: 4,
                        min_secs: 2.0,
                        max_idle_gap: 10.0,
                    },
                    is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                    resource_probe: Some(healthy_probe(&clock)),
                    ..PipelineOptions::default()
                },
            )
            .unwrap();
            let _ = drive_starving_batches(
                &p,
                &clock,
                &d_gate,
                &e_gate,
                20,
                move |_, w| if w == 1 { 1.03 } else { w2_batch_secs },
                0.2,
                SimItem::ok,
            );
            let w = p.active_widths()[0];
            let dir = p.tuner.lock().last_dir[0];
            p.shutdown();
            (w, dir)
        };
        assert_eq!(
            run_widen_boundary(2.0),
            (2, Some(1)),
            "exact 1.03x gain must be kept"
        );
        assert_eq!(
            run_widen_boundary(2.01),
            (1, None),
            "below 1.03x gain must revert"
        );

        // 3. Exact inclusive 0.98 shrink boundary:
        //    At w=2: blocked detect with engine 0.980 s/item => prev_rate = 4 / 3.920.
        //    At w=1: engine 1.000 s/item => rate = 4 / 4.000 = 1.000 == prev_rate * 0.98 (kept!).
        //    At w=1: engine 1.010 s/item => rate = 4 / 4.040 < prev_rate * 0.98 (reverts!).
        let run_shrink_boundary = |w1_secs: f64| -> (u32, Option<i8>) {
            let clock = FakeClock::new();
            let e_gate = StageGate::new();
            let eg = e_gate.clone();
            let p = Pipeline::start_with_options(
                "bnd-dn",
                vec![
                    StageDef {
                        key: "detect".into(),
                        name: "d".into(),
                        device: "cpu".into(),
                        device_bound: false,
                        workers: 2,
                        ceiling: 2,
                        auto_tune: true,
                        capacity: 1,
                        run: Arc::new(|x: SimItem| x),
                    },
                    StageDef {
                        key: "engine".into(),
                        name: "e".into(),
                        device: "gpu:0".into(),
                        device_bound: true,
                        workers: 1,
                        ceiling: 1,
                        auto_tune: false,
                        capacity: 4,
                        run: Arc::new(move |x: SimItem| {
                            eg.enter();
                            x
                        }),
                    },
                ],
                8,
                None,
                PipelineOptions {
                    clock: clock.clone(),
                    tune: TuneConfig {
                        min_items: 4,
                        min_secs: 2.0,
                        max_idle_gap: 10.0,
                    },
                    is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                    resource_probe: Some(healthy_probe(&clock)),
                    ..PipelineOptions::default()
                },
            )
            .unwrap();
            let _open = OpenOnDrop(vec![e_gate.clone()]);
            let mut next_id = 0u64;
            // Keep `1 engine + 1 detect->engine + active detect + 1 buffered in in->detect`
            // so worker 0 never starves while a retiring worker hands off and parks.
            let mut in_flight = 0u32;
            while in_flight < 5 {
                p.put(SimItem::ok(next_id)).unwrap();
                next_id += 1;
                in_flight += 1;
            }
            for _ in 0..48 {
                e_gate.wait_waiting(1);
                p.wait_stage_phases(1, 1, 0, 0);
                let live_w = p.live_workers()[0];
                let desired = 3 + p.active_widths()[0];
                if in_flight == desired && live_w == p.active_widths()[0] {
                    p.wait_stage_phases(0, 0, live_w, 0);
                }
                let step_ms = if live_w == 2 {
                    980
                } else {
                    (w1_secs * 1000.0).round() as u64
                };
                clock.advance(Duration::from_millis(step_ms));
                e_gate.release(1);
                assert!(p.take().is_some());
                in_flight -= 1;
                let desired_after = 3 + p.active_widths()[0];
                while in_flight < desired_after {
                    p.put(SimItem::ok(next_id)).unwrap();
                    next_id += 1;
                    in_flight += 1;
                }
                let decided = {
                    let t = p.tuner.lock();
                    t.last_dir[0].is_some() || t.backoff[0] > 0
                };
                if decided {
                    break;
                }
            }
            let w = p.active_widths()[0];
            let dir = p.tuner.lock().last_dir[0];
            e_gate.open_all();
            p.shutdown();
            (w, dir)
        };
        assert_eq!(
            run_shrink_boundary(1.00),
            (1, Some(-1)),
            "exact 0.98x rate retention on shrink must be kept"
        );
        assert_eq!(
            run_shrink_boundary(1.01),
            (2, None),
            "below 0.98x rate retention on shrink must revert"
        );
    }

    /// I5: Idle gap / full drain reverts an active probe BEFORE `put()` admits the next
    /// volume's first item, and `invalidate_probe()` reverts directly even when another
    /// stream keeps delivering useful items.
    #[test]
    fn i5_idle_drain_and_direct_cancel_revert_probe_before_admission() {
        let clock = FakeClock::new();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let p = Pipeline::start_with_options(
            "idle",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 4.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(healthy_probe(&clock)),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        let _open = OpenOnDrop(vec![d_gate.clone(), e_gate.clone()]);

        // Open ProbeUp to 2 after 8 items (keeping 1 item in flight).
        let mut next_id = 0u64;
        p.put(SimItem::ok(next_id)).unwrap();
        next_id += 1;
        for _ in 0..8 {
            d_gate.wait_waiting(1);
            p.wait_stage_phases(0, 1, 0, 0);
            p.wait_stage_phases(1, 0, 0, 1);
            clock.advance(Duration::from_millis(800));
            d_gate.release(1);
            p.put(SimItem::ok(next_id)).unwrap();
            next_id += 1;
            e_gate.wait_waiting(1);
            p.wait_stage_phases(1, 1, 0, 0);
            clock.advance(Duration::from_millis(200));
            e_gate.release(1);
            assert!(p.take().is_some());
        }
        assert_eq!(p.active_widths()[0], 2, "probe opened at w=2");

        // Now an idle gap > max_idle_gap (4.0 s) elapses BEFORE the next volume calls put().
        clock.advance(Duration::from_secs(5));
        p.put(SimItem::ok(next_id)).unwrap();
        assert_eq!(
            p.active_widths()[0],
            1,
            "idle gap must revert unconfirmed probe before admitting next item in put()"
        );
        d_gate.open_all();
        e_gate.open_all();
        p.shutdown();
    }

    /// I6: Pressure sampling runs OUTSIDE `self.tuner` mutex, and a pressure spike during
    /// a widen probe causes rollback upon confirmation revalidation.
    #[test]
    fn i6_pressure_spike_during_probe_reverts_and_samples_outside_tuner_lock() {
        let clock = FakeClock::new();
        let probe_clock = clock.clone();
        let d_gate = StageGate::new();
        let e_gate = StageGate::new();
        let dg = d_gate.clone();
        let eg = e_gate.clone();
        let spike = Arc::new(AtomicBool::new(false));
        let spike_c = spike.clone();
        let probe_calls = Arc::new(AtomicU64::new(0));
        let probe_calls_c = probe_calls.clone();
        let lock_was_free = Arc::new(AtomicBool::new(true));
        let lock_was_free_c = lock_was_free.clone();
        let pipeline_ref: Arc<Mutex<Option<Arc<Pipeline<SimItem>>>>> = Arc::new(Mutex::new(None));
        let pipeline_ref_c = pipeline_ref.clone();

        let p = Pipeline::start_with_options(
            "spike",
            vec![
                StageDef {
                    key: "detect".into(),
                    name: "d".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        dg.enter();
                        x
                    }),
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: Arc::new(move |x: SimItem| {
                        eg.enter();
                        x
                    }),
                },
            ],
            8,
            None,
            PipelineOptions {
                clock: clock.clone(),
                tune: TuneConfig {
                    min_items: 4,
                    min_secs: 2.0,
                    max_idle_gap: 10.0,
                },
                is_useful: Some(Arc::new(|x: &SimItem| x.useful)),
                resource_probe: Some(Arc::new(move || {
                    probe_calls_c.fetch_add(1, Ordering::SeqCst);
                    if let Some(p) = pipeline_ref_c.lock().as_ref()
                        && p.tuner.try_lock().is_none()
                    {
                        lock_was_free_c.store(false, Ordering::SeqCst);
                    }
                    let now = probe_clock.now();
                    if spike_c.load(Ordering::Acquire) {
                        ResourceSnapshot {
                            available_memory_mb: Some(128.0),
                            ..healthy_snapshot(now)
                        }
                    } else {
                        healthy_snapshot(now)
                    }
                })),
                ..PipelineOptions::default()
            },
        )
        .unwrap();
        *pipeline_ref.lock() = Some(p.clone());

        // Pressure is healthy when widen 1 -> 2 starts; once widened to 2, memory spikes
        // to 128 MiB -> confirmation revalidation MUST revert back to 1!
        let spike_trig = spike.clone();
        let widths = drive_starving_batches(
            &p,
            &clock,
            &d_gate,
            &e_gate,
            18,
            move |_, w| {
                if w == 2 {
                    spike_trig.store(true, Ordering::Release);
                }
                1.0
            },
            0.2,
            SimItem::ok,
        );
        assert!(
            lock_was_free.load(Ordering::SeqCst),
            "resource_probe must be sampled outside the tuner mutex"
        );
        assert!(
            probe_calls.load(Ordering::SeqCst) >= 2,
            "expected probe to be sampled both at widen start and confirmation"
        );
        assert!(
            widths.contains(&2),
            "should have probed up to 2: {widths:?}"
        );
        assert_eq!(
            p.active_widths()[0],
            1,
            "pressure spike during widen probe must revert back to 1 on confirmation: {widths:?}"
        );
        *pipeline_ref.lock() = None;
        p.shutdown();
    }
}
