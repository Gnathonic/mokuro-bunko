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

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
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
            }),
            room: Condvar::new(),
            work: Condvar::new(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Hand an item on, waiting for room. Gives it back once the queue is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        let mut s = self.state.lock();
        if s.items.len() >= self.capacity && !s.closed {
            let started = self.clock.now();
            while s.items.len() >= self.capacity && !s.closed {
                self.room.wait(&mut s);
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

    /// Whether [`Queue::get`] would wait now: empty, and neither finished nor closed.
    fn would_wait(&self) -> bool {
        let s = self.state.lock();
        s.items.is_empty() && !s.finished && !s.closed
    }

    /// The next item, waiting for one; `None` once finished and empty, or closed.
    pub fn get(&self) -> Option<T> {
        let mut s = self.state.lock();
        if s.items.is_empty() && !s.finished && !s.closed {
            let started = self.clock.now();
            while s.items.is_empty() && !s.finished && !s.closed {
                self.work.wait(&mut s);
            }
            s.starved_seconds += self.clock.now().saturating_sub(started).as_secs_f64();
            s.starved_events += 1;
        }
        if s.closed {
            return None;
        }
        s.accrue(self.clock.now());
        let item = s.items.pop_front()?;
        s.gets += 1;
        self.room.notify_one();
        Some(item)
    }

    /// No more items will be put; consumers leave once it is empty.
    pub fn finish(&self) {
        self.state.lock().finished = true;
        self.work.notify_all();
    }

    /// Tear down: drop what is held and wake every waiter.
    pub fn close(&self) {
        let mut s = self.state.lock();
        s.closed = true;
        s.accrue(self.clock.now());
        s.items.clear();
        self.room.notify_all();
        self.work.notify_all();
    }

    pub fn report(&self, elapsed: f64) -> QueueReport {
        self.report_at(self.clock.now(), elapsed)
    }

    fn report_at(&self, now: Duration, elapsed: f64) -> QueueReport {
        let mut s = self.state.lock();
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

/// A stage function: one item in, one item out. Failures travel inside the item.
pub type StageFn<T> = Arc<dyn Fn(T) -> T + Send + Sync>;

/// What a stage function does when it panics: turn the item into a failed one.
pub type PanicFn<T> = Arc<dyn Fn(String) -> Option<T> + Send + Sync>;

/// A stage to run.
pub struct StageDef<T> {
    pub key: String,
    pub name: String,
    pub device: String,
    pub device_bound: bool,
    pub workers: u32,
    /// Capacity of the queue this stage fills.
    pub capacity: u32,
    pub run: StageFn<T>,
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
    /// True once active concurrency diverged from the initial fixed width.
    width_changed: bool,
}

impl StageAccounting {
    fn new(initial: u32, started: Duration) -> Self {
        Self {
            items: 0,
            busy: 0.0,
            blocked: 0.0,
            starved: 0.0,
            worker_seconds: 0.0,
            starved_workers: initial,
            busy_workers: 0,
            blocked_workers: 0,
            last_at: started,
            width_changed: false,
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

struct StageInfo {
    key: String,
    name: String,
    device: String,
    device_bound: bool,
    workers: u32,
    accounting: Mutex<StageAccounting>,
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
        let now = self.clock.now();
        self.info
            .accounting
            .lock()
            .transition(now, self.phase, next, count_item);
        self.phase = next;
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if self.phase != WorkerPhase::Parked {
            let now = self.clock.now();
            self.info
                .accounting
                .lock()
                .transition(now, self.phase, WorkerPhase::Parked, false);
            self.phase = WorkerPhase::Parked;
        }
    }
}

/// A running pipeline. Items go in with [`Pipeline::put`] and come out of the last
/// queue, which the owner drains with [`Pipeline::take`].
pub struct Pipeline<T: Send + 'static> {
    queues: Vec<Arc<Queue<T>>>,
    stages: Vec<Arc<StageInfo>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    clock: Arc<dyn Clock>,
    started: Duration,
    items_out: Mutex<u64>,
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
        Self::start_with_clock(
            thread_prefix,
            defs,
            source_capacity,
            on_panic,
            SystemClock::new(),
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
        let stages: Vec<Arc<StageInfo>> = defs
            .iter()
            .map(|d| {
                let initial = d.workers.max(1);
                Arc::new(StageInfo {
                    key: d.key.clone(),
                    name: d.name.clone(),
                    device: d.device.clone(),
                    device_bound: d.device_bound,
                    workers: initial,
                    accounting: Mutex::new(StageAccounting::new(initial, started)),
                })
            })
            .collect();
        let pipeline = Arc::new(Self {
            queues,
            stages,
            threads: Mutex::new(Vec::new()),
            clock: clock.clone(),
            started,
            items_out: Mutex::new(0),
        });
        for (index, def) in defs.into_iter().enumerate() {
            for w in 0..def.workers.max(1) {
                let inq = pipeline.queues[index].clone();
                let outq = pipeline.queues[index + 1].clone();
                let info = pipeline.stages[index].clone();
                let run = def.run.clone();
                let on_panic = on_panic.clone();
                let clock = clock.clone();
                let handle = std::thread::Builder::new()
                    .name(format!("{thread_prefix}-{}-{w}", def.key))
                    .spawn(move || worker(inq, outq, info, run, on_panic, clock))?;
                pipeline.threads.lock().push(handle);
            }
        }
        Ok(pipeline)
    }

    /// Feed one item (waits for room). Gives it back once the pipeline is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        self.queues[0].put(item)
    }

    /// The next finished item (waits); `None` once closed.
    pub fn take(&self) -> Option<T> {
        let out = self.queues.last()?.get();
        if out.is_some() {
            *self.items_out.lock() += 1;
        }
        out
    }

    /// Stop: every queue is closed, held items dropped, threads joined.
    pub fn shutdown(&self) {
        for q in &self.queues {
            q.close();
        }
        let threads = std::mem::take(&mut *self.threads.lock());
        for t in threads {
            let _ = t.join();
        }
    }

    /// Cumulative counters since the pipeline started.
    pub fn report(&self) -> PipelineReport {
        let now = self.clock.now();
        let elapsed = now.saturating_sub(self.started).as_secs_f64();
        let stages = self
            .stages
            .iter()
            .map(|s| {
                let mut a = s.accounting.lock();
                a.accrue(now);
                let workers = s.workers;
                let (worker_seconds, pool) = if a.width_changed {
                    (Some(a.worker_seconds), a.worker_seconds)
                } else {
                    (None, f64::from(workers.max(1)) * elapsed)
                };
                StageReport {
                    key: s.key.clone(),
                    name: s.name.clone(),
                    device: s.device.clone(),
                    workers,
                    items: a.items,
                    busy_seconds: a.busy,
                    blocked_seconds: a.blocked,
                    starved_seconds: a.starved,
                    worker_seconds,
                    utilisation: if elapsed > 0.0 && pool > 0.0 {
                        a.busy / pool
                    } else {
                        0.0
                    },
                    device_bound: s.device_bound,
                }
            })
            .collect();
        PipelineReport {
            elapsed_seconds: elapsed,
            items: *self.items_out.lock(),
            stages,
            queues: self
                .queues
                .iter()
                .map(|q| q.report_at(now, elapsed))
                .collect(),
        }
    }
}

impl<T: Send + 'static> Drop for Pipeline<T> {
    fn drop(&mut self) {
        for q in &self.queues {
            q.close();
        }
    }
}

fn worker<T: Send + 'static>(
    inq: Arc<Queue<T>>,
    outq: Arc<Queue<T>>,
    info: Arc<StageInfo>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
    clock: Arc<dyn Clock>,
) {
    let mut phase = PhaseGuard::new(info.clone(), clock, WorkerPhase::Starved);
    loop {
        // About to wait for work: hand this worker's allocator thread cache back first,
        // so an idle worker holds none of the page and tensor buffers it freed.
        if inq.would_wait() {
            bunko_core::mem::release_thread_cache();
        }
        let Some(item) = inq.get() else {
            return;
        };
        phase.set(WorkerPhase::Busy, false);
        let out = match catch_unwind(AssertUnwindSafe(|| run(item))) {
            Ok(out) => Some(out),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".into());
                tracing::error!(stage = %info.key, "stage panicked: {msg}");
                on_panic.as_ref().and_then(|f| f(msg))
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
        phase.set(WorkerPhase::Starved, false);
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
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let entered_tx = Arc::new(Mutex::new(entered_tx));
        let gate: StageFn<u64> = Arc::new(move |x| {
            let _ = entered_tx.lock().send(());
            let _ = release_rx.lock().recv();
            x
        });
        let p = Pipeline::start_with_clock(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                capacity: 1,
                run: gate,
            }],
            2,
            None,
            clock.clone(),
        )
        .unwrap();

        // Starved for 2 s before any item arrives.
        clock.advance(Duration::from_secs(2));
        let r0 = p.report();
        assert!((r0.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert_eq!(r0.stages[0].busy_seconds, 0.0);
        // Fixed-width pipeline omits worker_seconds from the wire shape.
        assert_eq!(r0.stages[0].worker_seconds, None);
        assert!(r0.to_value()["stages"][0].get("worker_seconds").is_none());

        // Enter item 1: busy for 3 s, snapshot mid-item, then 2 s more before releasing.
        p.put(1).unwrap();
        entered_rx.recv().unwrap();
        clock.advance(Duration::from_secs(3));
        let r_mid = p.report();
        assert!((r_mid.stages[0].starved_seconds - 2.0).abs() < 1e-9);
        assert!((r_mid.stages[0].busy_seconds - 3.0).abs() < 1e-9);
        assert!((r_mid.stages[0].utilisation - 0.6).abs() < 1e-9);

        clock.advance(Duration::from_secs(2));
        release_tx.send(()).unwrap();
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

        p.shutdown();
    }

    #[test]
    fn stage_accounting_integrates_width_changes_and_parks_cleanly() {
        // 1 worker busy for 9 s, then widened to 4 workers (3 unparked) for 1 s:
        // total 13 worker-seconds; mark at 8 s gives 5 worker-seconds over [8, 10].
        let mut a = StageAccounting::new(1, Duration::ZERO);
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
        a.width_changed = true;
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
                    capacity: 4,
                    run: double,
                },
                StageDef {
                    key: "engine".into(),
                    name: "e".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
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
}
