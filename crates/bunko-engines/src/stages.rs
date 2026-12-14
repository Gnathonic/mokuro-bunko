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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use bunko_processor::{PipelineReport, QueueReport, StageReport};
use parking_lot::{Condvar, Mutex};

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
    last_change: Instant,
}

impl<T> QState<T> {
    fn accrue(&mut self) {
        let now = Instant::now();
        self.depth_seconds +=
            self.items.len() as f64 * now.duration_since(self.last_change).as_secs_f64();
        self.last_change = now;
    }
}

/// A bounded FIFO with blocking put/get and congestion counters.
pub struct Queue<T> {
    name: String,
    capacity: usize,
    state: Mutex<QState<T>>,
    /// Producers wait here for room, consumers for work: two conditions on one lock.
    room: Condvar,
    work: Condvar,
}

impl<T> Queue<T> {
    pub fn new(name: impl Into<String>, capacity: u32) -> Self {
        Self {
            name: name.into(),
            capacity: capacity.max(1) as usize,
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
                last_change: Instant::now(),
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
            let started = Instant::now();
            while s.items.len() >= self.capacity && !s.closed {
                self.room.wait(&mut s);
            }
            s.blocked_seconds += started.elapsed().as_secs_f64();
            s.blocked_events += 1;
        }
        if s.closed {
            return Err(item);
        }
        s.accrue();
        s.items.push_back(item);
        s.puts += 1;
        s.max_depth = s.max_depth.max(s.items.len() as u32);
        self.work.notify_one();
        Ok(())
    }

    /// Pop the next item without blocking if one is already waiting.
    /// Returns `Ok(Some(item))` if an item was taken, `Ok(None)` if empty and still open,
    /// or `Err(())` if closed/finished-and-empty.
    fn try_get(&self) -> Result<Option<T>, ()> {
        let mut s = self.state.lock();
        if s.closed {
            return Err(());
        }
        if let Some(item) = s.items.pop_front() {
            s.accrue();
            s.gets += 1;
            self.room.notify_one();
            return Ok(Some(item));
        }
        if s.finished {
            return Err(());
        }
        Ok(None)
    }

    /// The next item, waiting for one; `None` once finished and empty, or closed.
    pub fn get(&self) -> Option<T> {
        let mut s = self.state.lock();
        if s.items.is_empty() && !s.finished && !s.closed {
            let started = Instant::now();
            while s.items.is_empty() && !s.finished && !s.closed {
                self.work.wait(&mut s);
            }
            s.starved_seconds += started.elapsed().as_secs_f64();
            s.starved_events += 1;
        }
        if s.closed {
            return None;
        }
        s.accrue();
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
        s.accrue();
        s.items.clear();
        self.room.notify_all();
        self.work.notify_all();
    }

    pub fn report(&self, elapsed: f64) -> QueueReport {
        let mut s = self.state.lock();
        s.accrue();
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
    /// Minimum items completed in a window before evaluating a tuning step.
    pub min_items: u64,
    /// Minimum elapsed seconds in a window before evaluating a tuning step.
    pub min_secs: f64,
}

impl Default for TuneConfig {
    fn default() -> Self {
        Self {
            min_items: 16,
            min_secs: 4.0,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct StageCounters {
    items: u64,
    busy: f64,
    blocked: f64,
    starved: f64,
}

struct StageInfo {
    key: String,
    name: String,
    device: String,
    device_bound: bool,
    active_workers: AtomicU32,
    /// Worker-seconds run at earlier widths, and when the current width began: the
    /// pool a stage's utilisation is measured against when its width changes live.
    width_log: Mutex<(f64, Instant)>,
    ceiling: u32,
    auto_tune: bool,
    closed: AtomicBool,
    gate: Mutex<()>,
    gate_cv: Condvar,
    counters: Mutex<StageCounters>,
}

struct StageSpawner<T: Send + 'static> {
    thread_prefix: String,
    spawned: u32,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
}

#[derive(Debug, Clone, Copy)]
enum TunePhase {
    /// Waiting for the first steady-state window to establish a baseline.
    Warmup,
    /// Watching per-stage busy/starved/blocked ratios for bottlenecks or waste.
    Observing,
    /// Probing a +step scale-up on `stage`; revert to `prev_w` unless rate improves >= 3%.
    ProbeUp {
        stage: usize,
        prev_w: u32,
        prev_rate: f64,
    },
    /// Probing a -1 scale-down on `stage`; revert to `prev_w` if rate drops > 2%.
    ProbeDown {
        stage: usize,
        prev_w: u32,
        prev_rate: f64,
    },
}

struct OnlineTuner {
    config: TuneConfig,
    phase: TunePhase,
    last_at: Instant,
    last_items_out: u64,
    last_counters: Vec<StageCounters>,
    backoff: Vec<u32>,
    backoff_step: Vec<u32>,
}

impl OnlineTuner {
    fn new(stages: usize, config: TuneConfig) -> Self {
        Self {
            config,
            phase: TunePhase::Warmup,
            last_at: Instant::now(),
            last_items_out: 0,
            last_counters: vec![StageCounters::default(); stages],
            backoff: vec![0; stages],
            backoff_step: vec![2; stages],
        }
    }
}

/// A running pipeline. Items go in with [`Pipeline::put`] and come out of the last
/// queue, which the owner drains with [`Pipeline::take`].
pub struct Pipeline<T: Send + 'static> {
    queues: Vec<Arc<Queue<T>>>,
    stages: Vec<Arc<StageInfo>>,
    spawners: Mutex<Vec<StageSpawner<T>>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    started: Instant,
    items_out: AtomicU64,
    tune_enabled: bool,
    tune_next_item: AtomicU64,
    tuner: Mutex<OnlineTuner>,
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
        Self::start_with_tune(
            thread_prefix,
            defs,
            source_capacity,
            on_panic,
            TuneConfig::default(),
        )
    }

    /// Start the worker threads with a custom online auto-tune cadence.
    pub fn start_with_tune(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        tune_config: TuneConfig,
    ) -> std::io::Result<Arc<Self>> {
        let first = defs.first().map(|d| d.key.clone()).unwrap_or_default();
        let mut queues = vec![Arc::new(Queue::new(
            format!("in->{first}"),
            source_capacity,
        ))];
        for (i, d) in defs.iter().enumerate() {
            let next = defs
                .get(i + 1)
                .map(|n| n.key.clone())
                .unwrap_or_else(|| "out".into());
            queues.push(Arc::new(Queue::new(
                format!("{}->{next}", d.key),
                d.capacity,
            )));
        }
        let tune_enabled = defs.iter().any(|d| d.auto_tune);
        let started = Instant::now();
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
                    active_workers: AtomicU32::new(initial),
                    width_log: Mutex::new((0.0, started)),
                    ceiling,
                    auto_tune: d.auto_tune,
                    closed: AtomicBool::new(false),
                    gate: Mutex::new(()),
                    gate_cv: Condvar::new(),
                    counters: Mutex::new(StageCounters::default()),
                })
            })
            .collect();
        let mut spawners = Vec::with_capacity(defs.len());
        let mut handles = Vec::new();
        for (index, def) in defs.into_iter().enumerate() {
            let initial = def.workers.max(1);
            for w in 0..initial {
                let inq = queues[index].clone();
                let outq = queues[index + 1].clone();
                let info = stages[index].clone();
                let run = def.run.clone();
                let on_panic = on_panic.clone();
                let handle = std::thread::Builder::new()
                    .name(format!("{thread_prefix}-{}-{w}", def.key))
                    .spawn(move || worker(w, inq, outq, info, run, on_panic))?;
                handles.push(handle);
            }
            spawners.push(StageSpawner {
                thread_prefix: thread_prefix.to_string(),
                spawned: initial,
                run: def.run,
                on_panic: on_panic.clone(),
            });
        }
        let n_stages = stages.len();
        let min_items = tune_config.min_items.max(1);
        Ok(Arc::new(Self {
            queues,
            stages,
            spawners: Mutex::new(spawners),
            threads: Mutex::new(handles),
            started,
            items_out: AtomicU64::new(0),
            tune_enabled,
            tune_next_item: AtomicU64::new(min_items),
            tuner: Mutex::new(OnlineTuner::new(n_stages, tune_config)),
        }))
    }

    /// Resize a stage's active concurrency live, lazily spawning extra worker threads up
    /// to `ceiling` when widening, or parking excess workers (and releasing their thread
    /// caches) when narrowing.
    pub fn set_stage_workers(&self, stage_idx: usize, workers: u32) {
        let Some(info) = self.stages.get(stage_idx) else {
            return;
        };
        let target = workers.clamp(1, info.ceiling);
        let mut spawners = self.spawners.lock();
        let spawner = &mut spawners[stage_idx];
        while spawner.spawned < target {
            let w = spawner.spawned;
            let inq = self.queues[stage_idx].clone();
            let outq = self.queues[stage_idx + 1].clone();
            let info_c = info.clone();
            let run = spawner.run.clone();
            let on_panic = spawner.on_panic.clone();
            let name = format!("{}-{}-{w}", spawner.thread_prefix, info.key);
            match std::thread::Builder::new()
                .name(name)
                .spawn(move || worker(w, inq, outq, info_c, run, on_panic))
            {
                Ok(handle) => {
                    self.threads.lock().push(handle);
                    spawner.spawned += 1;
                }
                Err(e) => {
                    tracing::warn!(stage = %info.key, "could not spawn worker {w}: {e}");
                    break;
                }
            }
        }
        let effective = target.min(spawner.spawned).max(1);
        drop(spawners);
        {
            let mut log = info.width_log.lock();
            let was = info.active_workers.load(Ordering::Acquire).max(1);
            log.0 += f64::from(was) * log.1.elapsed().as_secs_f64();
            log.1 = Instant::now();
            info.active_workers.store(effective, Ordering::Release);
        }
        let _g = info.gate.lock();
        info.gate_cv.notify_all();
    }

    /// Current active worker count of each stage.
    pub fn active_widths(&self) -> Vec<u32> {
        self.stages
            .iter()
            .map(|s| s.active_workers.load(Ordering::Relaxed))
            .collect()
    }

    fn maybe_tune(&self, total_out: u64) {
        let mut tuner = self.tuner.lock();
        let dt = tuner.last_at.elapsed().as_secs_f64();
        let di = total_out.saturating_sub(tuner.last_items_out);
        if di < tuner.config.min_items || dt < tuner.config.min_secs {
            // Re-arm check a little later if items arrived faster than min_secs.
            let step = (tuner.config.min_items / 2).max(1);
            self.tune_next_item
                .store(total_out + step, Ordering::Relaxed);
            return;
        }
        self.tune_next_item
            .store(total_out + tuner.config.min_items, Ordering::Relaxed);

        let now = Instant::now();
        let snap: Vec<StageCounters> = self.stages.iter().map(|s| *s.counters.lock()).collect();
        let active: Vec<u32> = self
            .stages
            .iter()
            .map(|s| s.active_workers.load(Ordering::Relaxed))
            .collect();

        // First window establishes steady-state counters (skips cold pipeline fill).
        if matches!(tuner.phase, TunePhase::Warmup) {
            tuner.phase = TunePhase::Observing;
            tuner.last_at = now;
            tuner.last_items_out = total_out;
            tuner.last_counters = snap;
            return;
        }

        let rate = di as f64 / dt.max(1e-6);
        let mut busy_pct = Vec::with_capacity(self.stages.len());
        let mut starved_pct = Vec::with_capacity(self.stages.len());
        let mut blocked_pct = Vec::with_capacity(self.stages.len());
        for i in 0..self.stages.len() {
            let pool = f64::from(active[i].max(1)) * dt;
            let db = (snap[i].busy - tuner.last_counters[i].busy).max(0.0);
            let ds = (snap[i].starved - tuner.last_counters[i].starved).max(0.0);
            let dk = (snap[i].blocked - tuner.last_counters[i].blocked).max(0.0);
            busy_pct.push((100.0 * db / pool).clamp(0.0, 100.0));
            starved_pct.push((100.0 * ds / pool).clamp(0.0, 100.0));
            blocked_pct.push((100.0 * dk / pool).clamp(0.0, 100.0));
        }

        tuner.last_at = now;
        tuner.last_items_out = total_out;
        tuner.last_counters = snap;

        // If the first stage was starved waiting for input (volume boundary / idle gap),
        // do not make tuning decisions on an unsaturated window.
        if starved_pct.first().copied().unwrap_or(0.0) > 25.0 {
            return;
        }

        let mut resize: Option<(usize, u32)> = None;
        match tuner.phase {
            TunePhase::Warmup => {}
            TunePhase::ProbeUp {
                stage,
                prev_w,
                prev_rate,
            } => {
                if rate >= prev_rate * 1.03 {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = prev_w,
                        to = active[stage],
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: kept widened stage"
                    );
                    tuner.backoff[stage] = 0;
                    tuner.backoff_step[stage] = 2;
                } else {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = active[stage],
                        to = prev_w,
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: reverted widen (insufficient gain)"
                    );
                    resize = Some((stage, prev_w));
                    let step = tuner.backoff_step[stage];
                    tuner.backoff[stage] = step;
                    tuner.backoff_step[stage] = (step * 2).min(32);
                }
                tuner.phase = TunePhase::Observing;
            }
            TunePhase::ProbeDown {
                stage,
                prev_w,
                prev_rate,
            } => {
                if rate >= prev_rate * 0.98 {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = prev_w,
                        to = active[stage],
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: kept narrowed stage"
                    );
                    tuner.backoff[stage] = 0;
                    tuner.backoff_step[stage] = 2;
                } else {
                    tracing::info!(
                        stage = %self.stages[stage].key,
                        from = active[stage],
                        to = prev_w,
                        prev_pps = format_args!("{prev_rate:.2}"),
                        new_pps = format_args!("{rate:.2}"),
                        "pipeline auto-tune: restored narrowed stage"
                    );
                    resize = Some((stage, prev_w));
                    let step = tuner.backoff_step[stage];
                    tuner.backoff[stage] = step;
                    tuner.backoff_step[stage] = (step * 2).min(32);
                }
                tuner.phase = TunePhase::Observing;
            }
            TunePhase::Observing => {
                for b in &mut tuner.backoff {
                    *b = b.saturating_sub(1);
                }
                // 1. Scale up a busy stage that is starving its downstream (or is the sole
                //    saturated stage with headroom under its ceiling).
                for i in 0..self.stages.len() {
                    let s = &self.stages[i];
                    if !s.auto_tune || active[i] >= s.ceiling || tuner.backoff[i] > 0 {
                        continue;
                    }
                    let downstream_starved = starved_pct.get(i + 1).copied().unwrap_or(0.0);
                    let starving_next = downstream_starved > 15.0 && busy_pct[i] > 75.0;
                    let saturated_solo =
                        busy_pct[i] > 90.0 && blocked_pct[i] < 5.0 && downstream_starved > 5.0;
                    if starving_next || saturated_solo {
                        let step = if active[i] >= 6 { 2 } else { 1 };
                        let next_w = (active[i] + step).min(s.ceiling);
                        if next_w > active[i] {
                            tuner.phase = TunePhase::ProbeUp {
                                stage: i,
                                prev_w: active[i],
                                prev_rate: rate,
                            };
                            resize = Some((i, next_w));
                            break;
                        }
                    }
                }
                // 2. Otherwise scale down a chronically blocked or idle stage to save RAM/CPU.
                if resize.is_none() {
                    for i in 0..self.stages.len() {
                        let s = &self.stages[i];
                        if !s.auto_tune || active[i] <= 1 || tuner.backoff[i] > 0 {
                            continue;
                        }
                        let downstream_starved = starved_pct.get(i + 1).copied().unwrap_or(0.0);
                        let over_provisioned = blocked_pct[i] > 35.0
                            || (busy_pct[i] < 45.0 && downstream_starved < 5.0);
                        if over_provisioned {
                            tuner.phase = TunePhase::ProbeDown {
                                stage: i,
                                prev_w: active[i],
                                prev_rate: rate,
                            };
                            resize = Some((i, active[i] - 1));
                            break;
                        }
                    }
                }
            }
        }
        drop(tuner);
        if let Some((stage, new_w)) = resize {
            self.set_stage_workers(stage, new_w);
        }
    }

    /// Feed one item (waits for room). Gives it back once the pipeline is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        self.queues[0].put(item)
    }

    /// The next finished item (waits); `None` once closed.
    pub fn take(&self) -> Option<T> {
        let out = self.queues.last()?.get();
        if out.is_some() {
            let count = self.items_out.fetch_add(1, Ordering::Relaxed) + 1;
            if self.tune_enabled && count >= self.tune_next_item.load(Ordering::Relaxed) {
                self.maybe_tune(count);
            }
        }
        out
    }

    /// Stop: every queue is closed, held items dropped, threads joined.
    pub fn shutdown(&self) {
        for s in &self.stages {
            s.closed.store(true, Ordering::Release);
            let _g = s.gate.lock();
            s.gate_cv.notify_all();
        }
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
        let elapsed = self.started.elapsed().as_secs_f64();
        let stages = self
            .stages
            .iter()
            .map(|s| {
                let c = s.counters.lock();
                let (workers, pool) = {
                    let log = s.width_log.lock();
                    let workers = s.active_workers.load(Ordering::Acquire).max(1);
                    (
                        workers,
                        log.0 + f64::from(workers) * log.1.elapsed().as_secs_f64(),
                    )
                };
                StageReport {
                    key: s.key.clone(),
                    name: s.name.clone(),
                    device: s.device.clone(),
                    workers,
                    items: c.items,
                    busy_seconds: c.busy,
                    blocked_seconds: c.blocked,
                    starved_seconds: c.starved,
                    utilisation: if pool > 0.0 { c.busy / pool } else { 0.0 },
                    device_bound: s.device_bound,
                }
            })
            .collect();
        PipelineReport {
            elapsed_seconds: elapsed,
            items: self.items_out.load(Ordering::Relaxed),
            stages,
            queues: self.queues.iter().map(|q| q.report(elapsed)).collect(),
        }
    }
}

impl<T: Send + 'static> Drop for Pipeline<T> {
    fn drop(&mut self) {
        for s in &self.stages {
            s.closed.store(true, Ordering::Release);
            let _g = s.gate.lock();
            s.gate_cv.notify_all();
        }
        for q in &self.queues {
            q.close();
        }
    }
}

fn worker<T: Send + 'static>(
    worker_id: u32,
    inq: Arc<Queue<T>>,
    outq: Arc<Queue<T>>,
    info: Arc<StageInfo>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
) {
    loop {
        if worker_id >= info.active_workers.load(Ordering::Acquire) {
            bunko_core::mem::release_thread_cache();
            let mut g = info.gate.lock();
            while worker_id >= info.active_workers.load(Ordering::Acquire)
                && !info.closed.load(Ordering::Acquire)
            {
                info.gate_cv.wait(&mut g);
            }
            if info.closed.load(Ordering::Acquire) {
                return;
            }
        }
        let item = match inq.try_get() {
            Ok(Some(item)) => (item, 0.0),
            Err(()) => {
                bunko_core::mem::release_thread_cache();
                return;
            }
            Ok(None) => {
                // Queue is drained: hand back this worker's mimalloc thread cache before
                // parking so idle workers do not retain tens of MiB of page/tensor buffers.
                bunko_core::mem::release_thread_cache();
                let waited = Instant::now();
                let Some(item) = inq.get() else {
                    return;
                };
                (item, waited.elapsed().as_secs_f64())
            }
        };
        let (item, starved) = item;
        let busy_from = Instant::now();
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
        let busy = busy_from.elapsed().as_secs_f64();
        // Counted before the hand-off: once the item is downstream, a report must
        // already include it.
        {
            let mut c = info.counters.lock();
            c.items += 1;
            c.busy += busy;
            c.starved += starved;
        }
        let blocked_from = Instant::now();
        let closed = match out {
            Some(out) => outq.put(out).is_err(),
            None => false,
        };
        info.counters.lock().blocked += blocked_from.elapsed().as_secs_f64();
        if closed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A stage widened late in a run is measured against the worker-seconds it had: one
    /// worker kept busy, then widened to four just before the report, is still about fully
    /// used, not a quarter.
    #[test]
    fn utilisation_counts_each_width_for_the_time_it_ran() {
        let slow: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_millis(20));
            x
        });
        let p = Pipeline::start(
            "t",
            vec![StageDef {
                key: "detect".into(),
                name: "d".into(),
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                ceiling: 4,
                auto_tune: false,
                capacity: 1,
                run: slow,
            }],
            1,
            None,
        )
        .unwrap();
        let feeder = {
            let p = p.clone();
            std::thread::spawn(move || {
                for i in 0..15u64 {
                    p.put(i).unwrap();
                }
            })
        };
        for _ in 0..15 {
            p.take().unwrap();
        }
        feeder.join().unwrap();
        p.set_stage_workers(0, 4);
        let r = p.report();
        assert_eq!(r.stages[0].workers, 4);
        assert!(r.stages[0].utilisation > 0.5, "{:?}", r.stages[0]);
        assert!(r.stages[0].utilisation <= 1.0, "{:?}", r.stages[0]);
        p.shutdown();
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

    #[test]
    fn online_tuner_scales_up_starving_stage_and_scales_down_blocked_stage() {
        // Stage 0 (detect) is slow (12 ms/item, starts at 1, ceiling 3) feeding fast
        // Stage 1 (engine, 4 ms/item): online tuner should widen Stage 0 automatically.
        let slow_detect: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_millis(12));
            x
        });
        let fast_engine: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_millis(4));
            x
        });
        let p = Pipeline::start_with_tune(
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
                    run: slow_detect,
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
                    run: fast_engine,
                },
            ],
            8,
            None,
            TuneConfig {
                min_items: 8,
                min_secs: 0.08,
            },
        )
        .unwrap();
        let feeder = {
            let p = p.clone();
            std::thread::spawn(move || {
                for i in 0..64u64 {
                    if p.put(i).is_err() {
                        break;
                    }
                }
            })
        };
        for _ in 0..64 {
            assert!(p.take().is_some());
        }
        feeder.join().unwrap();
        assert!(
            p.active_widths()[0] >= 2,
            "expected starving detect stage to scale up, got {:?}",
            p.active_widths()
        );
        p.shutdown();

        // Stage 0 (detect) is fast (0.2 ms/item, over-provisioned at 4) feeding slow
        // Stage 1 (engine, 12 ms/item): online tuner should narrow Stage 0 automatically.
        let fast_detect: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_micros(200));
            x
        });
        let slow_engine: StageFn<u64> = Arc::new(|x| {
            std::thread::sleep(Duration::from_millis(12));
            x
        });
        let p2 = Pipeline::start_with_tune(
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
                    capacity: 2,
                    run: fast_detect,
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
                    run: slow_engine,
                },
            ],
            8,
            None,
            TuneConfig {
                min_items: 6,
                min_secs: 0.06,
            },
        )
        .unwrap();
        let feeder2 = {
            let p2 = p2.clone();
            std::thread::spawn(move || {
                for i in 0..48u64 {
                    if p2.put(i).is_err() {
                        break;
                    }
                }
            })
        };
        for _ in 0..48 {
            assert!(p2.take().is_some());
        }
        feeder2.join().unwrap();
        assert!(
            p2.active_widths()[0] < 4,
            "expected blocked detect stage to scale down, got {:?}",
            p2.active_widths()
        );
        p2.shutdown();
    }
}
