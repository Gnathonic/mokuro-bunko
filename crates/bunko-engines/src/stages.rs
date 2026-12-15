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
//!
//! This is the fixed-width pipeline every session runs unless it tunes live
//! ([`crate::live`]). It is the trunk's code with one mechanical change, the time
//! source: `Instant::now()` became `clock.now()` on an injected monotonic clock, so a
//! test can drive time. The test `trunk_equivalence` runs the trunk's own file beside
//! this one on the same timelines and compares every report. Two things differ, and
//! neither shows in a report or an item: a failed start joins the workers it had
//! started, and dropping the pipeline joins its workers (the trunk only closed the
//! queues). The section "Live pipeline additions" at the end is used only by
//! [`crate::live`].

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bunko_processor::{PipelineReport, QueueReport, StageReport};
use parking_lot::{Condvar, Mutex, MutexGuard};

/// A monotonic clock. Production uses [`SystemClock`]; tests drive a fake one so
/// timings are exact and no test sleeps.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

/// The real clock: time since it was made.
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

/// Seconds from `from` to `to` (as `Instant::duration_since`: zero when `to` is
/// earlier).
pub(crate) fn secs_between(from: Duration, to: Duration) -> f64 {
    to.saturating_sub(from).as_secs_f64()
}

pub(crate) struct QState<T> {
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
    /// Threads inside a wait on `room` / `work`, so a test can tell a waiting thread
    /// from one not yet scheduled.
    #[cfg(test)]
    waiting_producers: usize,
    #[cfg(test)]
    waiting_consumers: usize,
}

impl<T> QState<T> {
    fn accrue(&mut self, now: Duration) {
        self.depth_seconds += self.items.len() as f64 * secs_between(self.last_change, now);
        self.last_change = now;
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
    /// Runs at the start of [`Queue::get`], before its lock: lets a test move the
    /// clock or the queue between a worker's idle hook and its dequeue.
    #[cfg(test)]
    pub(crate) before_get: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl<T> Queue<T> {
    pub fn new(name: impl Into<String>, capacity: u32) -> Self {
        Self::with_clock(name, capacity, SystemClock::new())
    }

    pub fn with_clock(name: impl Into<String>, capacity: u32, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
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
                last_change: now,
                #[cfg(test)]
                waiting_producers: 0,
                #[cfg(test)]
                waiting_consumers: 0,
            }),
            room: Condvar::new(),
            work: Condvar::new(),
            #[cfg(test)]
            before_get: Mutex::new(None),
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
            s.blocked_seconds += secs_between(started, self.clock.now());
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
        #[cfg(test)]
        if let Some(hook) = self.before_get.lock().clone() {
            hook();
        }
        let mut s = self.state.lock();
        if s.items.is_empty() && !s.finished && !s.closed {
            let started = self.clock.now();
            #[cfg(test)]
            {
                s.waiting_consumers += 1;
            }
            while s.items.is_empty() && !s.finished && !s.closed {
                self.work.wait(&mut s);
            }
            #[cfg(test)]
            {
                s.waiting_consumers -= 1;
            }
            s.starved_seconds += secs_between(started, self.clock.now());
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
        let mut s = self.state.lock();
        s.accrue(self.clock.now());
        self.row(&s, elapsed)
    }

    fn row(&self, s: &QState<T>, elapsed: f64) -> QueueReport {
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

    /// Threads waiting for room and for work right now.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> (usize, usize) {
        let s = self.state.lock();
        (s.waiting_producers, s.waiting_consumers)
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

#[derive(Default)]
pub(crate) struct StageCounters {
    pub(crate) items: u64,
    pub(crate) busy: f64,
    pub(crate) blocked: f64,
    pub(crate) starved: f64,
}

pub(crate) struct StageInfo {
    pub(crate) key: String,
    pub(crate) name: String,
    pub(crate) device: String,
    pub(crate) device_bound: bool,
    pub(crate) workers: u32,
    pub(crate) counters: Mutex<StageCounters>,
}

impl StageInfo {
    pub(crate) fn of<T>(d: &StageDef<T>) -> Arc<Self> {
        Arc::new(StageInfo {
            key: d.key.clone(),
            name: d.name.clone(),
            device: d.device.clone(),
            device_bound: d.device_bound,
            workers: d.workers.max(1),
            counters: Mutex::new(StageCounters::default()),
        })
    }

    /// The report row of a fixed-width stage from its counters: the pool is
    /// `workers × elapsed`.
    pub(crate) fn row(&self, c: &StageCounters, elapsed: f64) -> StageReport {
        let pool = f64::from(self.workers.max(1)) * elapsed;
        StageReport {
            key: self.key.clone(),
            name: self.name.clone(),
            device: self.device.clone(),
            workers: self.workers,
            items: c.items,
            busy_seconds: c.busy,
            blocked_seconds: c.blocked,
            starved_seconds: c.starved,
            worker_seconds: None,
            utilisation: if pool > 0.0 { c.busy / pool } else { 0.0 },
            device_bound: self.device_bound,
        }
    }
}

/// The queues of a pipeline: `in-><first>`, then one after each stage.
pub(crate) fn make_queues<T, Q>(
    defs: &[StageDef<T>],
    source_capacity: u32,
    clock: &Arc<dyn Clock>,
) -> Vec<Arc<Queue<Q>>> {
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
    queues
}

/// Start a pipeline thread. Every pipeline thread starts here, so a test can make a
/// start fail and count the threads still running (`testkit::spawns`).
pub(crate) fn spawn_thread(
    name: String,
    f: impl FnOnce() + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    #[cfg(test)]
    let f = {
        let running = crate::testkit::spawns::starting()?;
        move || {
            let _running = running;
            f()
        }
    };
    std::thread::Builder::new().name(name).spawn(f)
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

    /// [`Pipeline::start`] on a given clock. If a worker cannot be started, the ones
    /// already running are stopped and joined before the error comes back.
    pub fn start_with_clock(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        clock: Arc<dyn Clock>,
    ) -> std::io::Result<Arc<Self>> {
        let queues = make_queues(&defs, source_capacity, &clock);
        let stages: Vec<Arc<StageInfo>> = defs.iter().map(StageInfo::of).collect();
        let pipeline = Arc::new(Self {
            queues,
            stages,
            threads: Mutex::new(Vec::new()),
            started: clock.now(),
            clock,
            items_out: Mutex::new(0),
        });
        for (index, def) in defs.into_iter().enumerate() {
            for w in 0..def.workers.max(1) {
                let inq = pipeline.queues[index].clone();
                let outq = pipeline.queues[index + 1].clone();
                let info = pipeline.stages[index].clone();
                let run = def.run.clone();
                let on_panic = on_panic.clone();
                let clock = pipeline.clock.clone();
                let spawned = spawn_thread(format!("{thread_prefix}-{}-{w}", def.key), move || {
                    worker(inq, outq, info, run, on_panic, clock)
                });
                match spawned {
                    Ok(handle) => pipeline.threads.lock().push(handle),
                    Err(e) => {
                        pipeline.shutdown();
                        return Err(e);
                    }
                }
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

    /// Stop: every queue is closed, held items dropped, threads joined. Safe to call
    /// more than once.
    pub fn shutdown(&self) {
        for q in &self.queues {
            q.close();
        }
        let threads = std::mem::take(&mut *self.threads.lock());
        for t in threads {
            let _ = t.join();
        }
    }

    /// Threads waiting on the pipeline's last queue (a `take`).
    #[cfg(test)]
    pub(crate) fn takers_waiting(&self) -> usize {
        self.queues.last().map_or(0, |q| q.waiting().1)
    }

    /// Every worker is waiting for work (so a test may move the clock).
    #[cfg(test)]
    pub(crate) fn all_waiting(&self) -> bool {
        self.stages
            .iter()
            .enumerate()
            .all(|(i, s)| self.queues[i].waiting().1 >= s.workers as usize)
    }

    /// Cumulative counters since the pipeline started.
    pub fn report(&self) -> PipelineReport {
        let elapsed = secs_between(self.started, self.clock.now());
        let stages = self
            .stages
            .iter()
            .map(|s| {
                let c = s.counters.lock();
                s.row(&c, elapsed)
            })
            .collect();
        PipelineReport {
            elapsed_seconds: elapsed,
            items: *self.items_out.lock(),
            stages,
            queues: self.queues.iter().map(|q| q.report(elapsed)).collect(),
        }
    }
}

impl<T: Send + 'static> Drop for Pipeline<T> {
    /// The owner's last reference: stop and join every worker (the trunk only closed
    /// the queues and left the threads to exit on their own).
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The text of a caught panic.
pub(crate) fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// A fixed-width stage worker: the trunk's loop, on the injected clock.
pub(crate) fn worker<T: Send + 'static>(
    inq: Arc<Queue<T>>,
    outq: Arc<Queue<T>>,
    info: Arc<StageInfo>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
    clock: Arc<dyn Clock>,
) {
    loop {
        // About to wait for work: hand this worker's allocator thread cache back first,
        // so an idle worker holds none of the page and tensor buffers it freed.
        if inq.would_wait() {
            bunko_core::mem::release_thread_cache();
        }
        let waited = clock.now();
        let Some(item) = inq.get() else {
            return;
        };
        let starved = secs_between(waited, clock.now());
        let busy_from = clock.now();
        let out = match catch_unwind(AssertUnwindSafe(|| run(item))) {
            Ok(out) => Some(out),
            Err(panic) => {
                let msg = panic_text(&*panic);
                tracing::error!(stage = %info.key, "stage panicked: {msg}");
                on_panic.as_ref().and_then(|f| f(msg))
            }
        };
        let busy = secs_between(busy_from, clock.now());
        // Counted before the hand-off: once the item is downstream, a report must
        // already include it.
        {
            let mut c = info.counters.lock();
            c.items += 1;
            c.busy += busy;
            c.starved += starved;
        }
        let blocked_from = clock.now();
        let closed = match out {
            Some(out) => outq.put(out).is_err(),
            None => false,
        };
        info.counters.lock().blocked += secs_between(blocked_from, clock.now());
        if closed {
            return;
        }
    }
}

// --- Live pipeline additions --------------------------------------------------------
//
// Used only by `crate::live`; nothing above calls them.

/// What [`Queue::get_admitted`] came back with.
pub(crate) enum Dequeue<T> {
    Item(T),
    /// The caller stopped being admitted before it took anything.
    Retired,
    Done,
}

impl<T> Queue<T> {
    /// Take the head under the held lock, counted as [`Queue::get`] counts it.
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

    /// [`Queue::get`] for a worker that may be retired while it waits: it takes an
    /// item only while `admitted()` holds, checked under this queue's lock. A width
    /// change publishes under the same lock ([`Queue::locked`]), so once it returns no
    /// retired worker can take another item. Ready work is taken under one lock; only
    /// on an empty open queue does the lock drop for `idle` (the allocator cache
    /// release) before the wait. The queue's starved counters charge a wait only when
    /// the condition was actually waited on.
    pub(crate) fn get_admitted(
        &self,
        admitted: impl Fn() -> bool,
        idle: impl FnOnce(),
    ) -> Dequeue<T> {
        {
            let mut s = self.state.lock();
            if let Some(found) = self.admitted_step(&mut s, &admitted) {
                return found;
            }
        }
        idle();
        let mut s = self.state.lock();
        let mut waited: Option<Duration> = None;
        let found = loop {
            if let Some(found) = self.admitted_step(&mut s, &admitted) {
                break found;
            }
            if waited.is_none() {
                waited = Some(self.clock.now());
                #[cfg(test)]
                {
                    s.waiting_consumers += 1;
                }
            }
            self.work.wait(&mut s);
        };
        if let Some(started) = waited {
            #[cfg(test)]
            {
                s.waiting_consumers -= 1;
            }
            s.starved_seconds += secs_between(started, self.clock.now());
            s.starved_events += 1;
        }
        found
    }

    /// One check of [`Queue::get_admitted`]'s predicate; `None` means wait.
    fn admitted_step(&self, s: &mut QState<T>, admitted: &impl Fn() -> bool) -> Option<Dequeue<T>> {
        if s.closed {
            return Some(Dequeue::Done);
        }
        if !admitted() {
            // A put's single wakeup may have picked this worker: hand it on.
            if !s.items.is_empty() {
                self.work.notify_one();
            }
            return Some(Dequeue::Retired);
        }
        match self.pop_ready(s) {
            Some(item) => Some(Dequeue::Item(item)),
            None if s.finished => Some(Dequeue::Done),
            None => None,
        }
    }

    /// [`Queue::get`], then `f` on the item while this queue's lock is still held:
    /// what `f` records happens at the instant the item left, ordered against every
    /// other put and get of this queue.
    pub(crate) fn get_then<R>(&self, f: impl FnOnce(&T) -> R) -> Option<(T, R)> {
        let mut s = self.state.lock();
        if s.items.is_empty() && !s.finished && !s.closed {
            let started = self.clock.now();
            #[cfg(test)]
            {
                s.waiting_consumers += 1;
            }
            while s.items.is_empty() && !s.finished && !s.closed {
                self.work.wait(&mut s);
            }
            #[cfg(test)]
            {
                s.waiting_consumers -= 1;
            }
            s.starved_seconds += secs_between(started, self.clock.now());
            s.starved_events += 1;
        }
        if s.closed {
            return None;
        }
        let item = self.pop_ready(&mut s)?;
        let r = f(&item);
        Some((item, r))
    }

    /// Run `f` under this queue's lock, then wake every waiting consumer so each
    /// rechecks its admission.
    pub(crate) fn locked<R>(&self, f: impl FnOnce() -> R) -> R {
        let s: MutexGuard<'_, QState<T>> = self.state.lock();
        let r = f();
        self.work.notify_all();
        drop(s);
        r
    }

    /// [`Queue::close`], dropping the held items after the lock is released: an item
    /// whose drop does work (a live ticket tells the tuner) never runs it under it.
    pub(crate) fn close_detached(&self) {
        let dropped = {
            let mut s = self.state.lock();
            s.closed = true;
            s.accrue(self.clock.now());
            self.room.notify_all();
            self.work.notify_all();
            std::mem::take(&mut s.items)
        };
        drop(dropped);
    }

    /// The queue's lock, for a report cut across several queues at one instant.
    pub(crate) fn lock_state(&self) -> MutexGuard<'_, QState<T>> {
        self.state.lock()
    }

    /// The report row from a held lock, integrated up to `now`.
    pub(crate) fn row_at(&self, s: &mut QState<T>, now: Duration, elapsed: f64) -> QueueReport {
        s.accrue(now);
        self.row(s, elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::testkit::spawns;
    use crate::testkit::{FakeClock, Gate, within};
    use std::time::Duration;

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

    fn one_stage(gate: &Gate, workers: u32) -> Vec<StageDef<u32>> {
        vec![StageDef {
            key: "detect".into(),
            name: "d".into(),
            device: "cpu".into(),
            device_bound: false,
            workers,
            capacity: 2,
            run: gate.stage::<u32>(),
        }]
    }

    /// The fixed worker charges a stage's starved time from after its idle hook to
    /// the moment it holds an item, as the trunk does: a consumer delayed for a second
    /// reaching the queue after the hook, while a producer supplies an item, is
    /// charged that second though the queue itself never waited (I1).
    #[test]
    fn the_fixed_worker_times_its_whole_dequeue_after_the_idle_hook() {
        let clock = FakeClock::new();
        let gate = Gate::new();
        let p =
            Pipeline::start_with_clock("t", one_stage(&gate, 1), 2, None, clock.clone()).unwrap();
        within(|| p.all_waiting());
        // Once the worker is done with item 1 it finds the queue empty and goes to
        // `get`; before it locks, the clock moves a second and an item arrives.
        let (c, q) = (clock.clone(), Arc::downgrade(&p.queues[0]));
        let fired = std::sync::atomic::AtomicBool::new(false);
        *p.queues[0].before_get.lock() = Some(Arc::new(move || {
            if !fired.swap(true, std::sync::atomic::Ordering::SeqCst)
                && let Some(q) = q.upgrade()
            {
                c.advance(Duration::from_secs(1));
                q.state.lock().items.push_back(5);
            }
        }));
        p.put(1).unwrap();
        gate.wait_entered(1);
        gate.release(1);
        assert_eq!(p.take(), Some(1));
        gate.wait_entered(2);
        let r = p.report();
        assert_eq!(r.stages[0].starved_seconds, 0.0, "committed at completion");
        gate.release(1);
        assert_eq!(p.take(), Some(5));
        let r = p.report();
        assert_eq!(r.stages[0].starved_seconds, 1.0);
        assert_eq!(r.queues[0].starved_events, 1, "only the first, real wait");
        p.shutdown();
    }

    /// `get_admitted` charges the queue a wait only when it actually waited: an
    /// admission that ends between the idle hook and the first wait is no wait (M1).
    #[test]
    fn an_admission_that_ends_before_the_wait_charges_no_wait() {
        let clock = FakeClock::new();
        let q: Queue<u32> = Queue::with_clock("q", 2, clock.clone());
        let admitted = std::sync::atomic::AtomicBool::new(true);
        let found = q.get_admitted(
            || admitted.load(std::sync::atomic::Ordering::SeqCst),
            || {
                clock.advance(Duration::from_secs(3));
                admitted.store(false, std::sync::atomic::Ordering::SeqCst);
            },
        );
        assert!(matches!(found, Dequeue::Retired));
        let r = q.report(3.0);
        assert_eq!((r.starved_events, r.starved_seconds), (0, 0.0));
    }

    /// A worker that cannot be started stops the start: the workers already running
    /// are joined before the error comes back, and nothing is left running (R5).
    #[test]
    #[cfg(target_os = "linux")]
    fn a_failed_start_joins_the_workers_it_started() {
        let gate = Gate::new();
        let threads = Arc::new(spawns::Threads::default());
        let t = threads.clone();
        let result = spawns::joins("r5-start", &threads, 2, move || {
            spawns::track_into(t, Some(2), || {
                Pipeline::start_with_clock("t", one_stage(&gate, 3), 2, None, FakeClock::new())
                    .map(|_| ())
            })
        });
        assert!(result.is_err(), "the third worker could not start");
        assert_eq!(threads.started(), 2);
    }

    /// Dropping the last reference stops and joins every worker (R5).
    #[test]
    #[cfg(target_os = "linux")]
    fn dropping_the_pipeline_joins_its_workers() {
        let gate = Gate::new();
        let (p, threads) = spawns::track(None, || {
            Pipeline::start_with_clock("t", one_stage(&gate, 2), 2, None, FakeClock::new()).unwrap()
        });
        within(|| p.all_waiting());
        assert_eq!(threads.running(), 2);
        spawns::joins("r5-drop", &threads, 2, move || drop(p));
    }
}
