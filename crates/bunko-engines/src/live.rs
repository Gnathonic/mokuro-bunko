//! Live width for the GPU feeder: one CPU stage (detect) whose worker count follows
//! what the GPU stage after it can take, within a floor and a ceiling.
//!
//! # Fixed or live is decided once, at open
//!
//! [`WidthMode`] is chosen when the session opens. [`WidthMode::Fixed`] runs the
//! trunk's [`Pipeline`] and reports its accounting, unchanged; only
//! [`WidthMode::Live`] runs [`LivePipeline`]. In a live pipeline only the tuned stage
//! is live: every other stage runs the fixed-width worker and reports through the
//! same fixed-width code, and the tuned stage's row adds `worker_seconds`, the
//! integral of its active workers over time, which readers divide by.
//!
//! # The tuner
//!
//! [`Tuner`] is a state machine with no threads and no locks of its own. The
//! pipeline feeds it every event under one mutex and publishes any width it returns
//! before that mutex is released, so a decision and its publication are one step
//! that no other event can interleave with. Pressure readings are taken before the
//! lock and handed in as data ([`Tuner::sampled`]).
//!
//! Events: an item admitted ([`Tuner::admit`]), an item out of the last queue
//! ([`Tuner::output`], useful or not), an item lost inside the pipeline (a stage
//! panic or a shutdown: its token was dropped, [`Tuner::lost`]), a cancellation
//! ([`Tuner::invalidate`]), a pressure sample, and stop.
//!
//! Bookkeeping, all under the mutex: `outstanding` items (admitted and not yet out or
//! lost) and `old_outstanding`, those admitted before the last width change. A
//! measurement *window* opens only when no old item is left and the pipeline is not
//! empty, so it measures only work admitted at the current width. A window closes
//! after `min_items` useful outputs and `min_secs` (warm-up: at least a pipeline's
//! worth of items).
//!
//! A *discontinuity* is a failed or cancelled output, a lost item, a cancellation, or
//! the pipeline draining empty (`outstanding` reaching zero, which the same mutex
//! orders against the next admission). It drops the open window and the baseline.
//!
//! | State | Event | Guard | Next |
//! |---|---|---|---|
//! | any | stop | | `Stopped` (absorbing; no width change) |
//! | `Probing` | any event | `now ≥ deadline` | revert to `from`, back off, `Warmup` |
//! | `Probing` | discontinuity | | revert to `from`, back off, `Warmup` |
//! | `Warmup`, `Observing` | discontinuity | | `Warmup` |
//! | `Warmup` | window closes | | `Observing` |
//! | `Observing` | window closes, input-starved | | `Observing` (window discarded) |
//! | `Observing` | window closes | width > planned, pressure not `Good` | width − 1, `Warmup` (relief) |
//! | `Observing` | window closes | backing off | `Observing`, one window less to wait |
//! | `Observing` | window closes | 2 baseline windows, detect busy, GPU starved, width < ceiling, growing past planned only on `Good` | width + 1, `Probing(Up)` |
//! | `Observing` | window closes | 2 baseline windows, detect blocked, width > floor | width − 1, `Probing(Down)` |
//! | `Probing(Up)` | window closes | rate ≥ 1.03 × baseline, and past planned a `Good` sample taken since the probe began | one window confirmed |
//! | `Probing(Down)` | window closes | rate ≥ 0.98 × baseline | one window confirmed |
//! | `Probing` | window closes | otherwise (slower, input-starved, pressure) | revert to `from`, back off, `Warmup` |
//! | `Probing` | second window confirmed | | `Observing` at the new width |
//! | `Probing(Up)` past planned | sample `Bad` | | revert to `from`, back off, `Warmup` |
//! | `Warmup`, `Observing` | sample not `Good` | width > planned | width − 1, `Warmup` (relief) |
//!
//! Bounds: `Probing` ends by its deadline, set when it starts: the time to clear the
//! old backlog at the baseline rate (at least `min_settle_secs`) plus two window
//! budgets. Every event checks it first, and an admission checks it before its item
//! is queued, so an unconfirmed width never takes new work past its deadline. With no
//! events at all no work enters, and the next event (the next admission at the
//! latest) reverts it. `Warmup` and `Observing` hold a confirmed width and need no
//! bound. Back-off after a revert or a change of direction is 2, 4, ... 32 windows.
//!
//! Pressure ([`crate::pressure`]) fails closed: past the planned width the pool grows
//! and stays only on `Good` readings; at or below it, pressure is not consulted, and
//! narrowing is always allowed.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use bunko_processor::{PipelineReport, StageReport};
use parking_lot::{Condvar, Mutex};

use crate::pressure::{Limits, Pressure, Reading, Sample};
use crate::stages::{
    Clock, Dequeue, PanicFn, Pipeline, Queue, StageDef, StageFn, StageInfo, make_queues,
    panic_text, secs_between, worker,
};

/// Why a session runs at fixed widths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixedReason {
    /// A benchmark: widths are what it measures.
    Benchmark,
    /// `ocr.live_tune` is off, or the library did not ask for it (an older one).
    Off,
    /// The plan has no unpinned CPU detect pool feeding a GPU engine.
    Ineligible,
    /// The detect pool has nowhere to move (its floor is its ceiling).
    NoRange,
}

/// The tuned stage and the widths it may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSpec {
    /// Index of the tuned stage.
    pub stage: usize,
    pub floor: u32,
    /// The plan's width: where the stage starts, and the most it takes without a
    /// `Good` pressure reading.
    pub planned: u32,
    pub ceiling: u32,
}

/// Fixed widths, or one live stage. Chosen once, when the session opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidthMode {
    Fixed(FixedReason),
    Live(LiveSpec),
}

/// Cadence and thresholds of the tuner.
#[derive(Debug, Clone, Copy)]
pub struct TuneConfig {
    /// Useful outputs a window needs.
    pub min_items: u64,
    /// Seconds a window needs.
    pub min_secs: f64,
    /// Consecutive passing windows that confirm a probe.
    pub confirm_windows: usize,
    /// A wider pool is kept at this rate over the baseline or better.
    pub widen_gain: f64,
    /// A narrower pool is kept at this share of the baseline or better.
    pub narrow_keep: f64,
    /// A window where the tuned stage waited for input more than this share is not a
    /// measurement of the pipeline.
    pub input_starved_max: f64,
    /// Least time a probe allows its old backlog to clear.
    pub min_settle_secs: f64,
    /// Detect busy at least this share, blocked under `widen_blocked_max`, and the
    /// GPU stage starved at least `widen_down_starved`: try one more worker.
    pub widen_busy: f64,
    pub widen_blocked_max: f64,
    pub widen_down_starved: f64,
    /// Detect blocked at least this share: try one fewer.
    pub narrow_blocked: f64,
    pub backoff_min: u32,
    pub backoff_max: u32,
    /// How often the pipeline takes a pressure sample while outputs flow.
    pub sample_every: Duration,
}

impl Default for TuneConfig {
    fn default() -> Self {
        Self {
            min_items: 16,
            min_secs: 4.0,
            confirm_windows: 2,
            widen_gain: 1.03,
            narrow_keep: 0.98,
            input_starved_max: 0.25,
            min_settle_secs: 8.0,
            widen_busy: 0.90,
            widen_blocked_max: 0.05,
            widen_down_starved: 0.05,
            narrow_blocked: 0.20,
            backoff_min: 2,
            backoff_max: 32,
            sample_every: Duration::from_secs(1),
        }
    }
}

/// Cumulative counters the tuner reads at a window's edges: the tuned stage's phase
/// integrals and the GPU stage's starved seconds and width.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Obs {
    pub busy: f64,
    pub blocked: f64,
    pub starved: f64,
    pub worker_seconds: f64,
    pub down_starved: f64,
    pub down_workers: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dir {
    Up,
    Down,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Probe {
    pub dir: Dir,
    pub from: u32,
    pub to: u32,
    pub baseline: f64,
    pub started: Duration,
    pub deadline: Duration,
    pub rates: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum State {
    Warmup,
    Observing,
    Probing(Probe),
    Stopped,
}

/// Why a window or a probe ended without a decision for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    Deadline,
    Failed,
    Lost,
    Cancelled,
    Drained,
    InputStarved,
    NoWorkerTime,
    Slower,
    Pressure,
}

/// What the tuner did, for tests and logs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Step {
    WarmedUp,
    Observed { rate: f64 },
    Discarded(Why),
    Began { dir: Dir, from: u32, to: u32 },
    Passed { rate: f64 },
    Confirmed { width: u32 },
    Reverted { to: u32, why: Why },
    Relief { to: u32 },
}

#[derive(Debug, Clone, Copy)]
struct Window {
    start: Duration,
    items: u64,
    obs: Obs,
}

/// One window's figures.
struct Stats {
    rate: f64,
    busy: f64,
    blocked: f64,
    down_starved: f64,
    invalid: Option<Why>,
}

impl Stats {
    fn of(w: &Window, end: &Obs, now: Duration, cfg: &TuneConfig) -> Stats {
        let dt = secs_between(w.start, now);
        let ws = end.worker_seconds - w.obs.worker_seconds;
        let share = |a: f64, b: f64| if ws > 0.0 { (a - b).max(0.0) / ws } else { 0.0 };
        let starved = share(end.starved, w.obs.starved);
        let down_pool = f64::from(end.down_workers) * dt;
        let invalid = if dt <= 0.0 || ws <= 0.0 {
            Some(Why::NoWorkerTime)
        } else if starved > cfg.input_starved_max {
            Some(Why::InputStarved)
        } else {
            None
        };
        Stats {
            rate: if dt > 0.0 { w.items as f64 / dt } else { 0.0 },
            busy: share(end.busy, w.obs.busy),
            blocked: share(end.blocked, w.obs.blocked),
            down_starved: if down_pool > 0.0 {
                (end.down_starved - w.obs.down_starved).max(0.0) / down_pool
            } else {
                0.0
            },
            invalid,
        }
    }
}

/// The tuner's state machine (see the module docs). Pure: every method takes the
/// time and the counters it needs and returns the width to publish, if any.
pub(crate) struct Tuner {
    cfg: TuneConfig,
    limits: Limits,
    spec: LiveSpec,
    /// Items the pipeline can hold at once: a warm-up window covers at least this
    /// many, and the backlog after a change is at most this many.
    in_flight: u64,
    pub(crate) state: State,
    pub(crate) width: u32,
    seq: u64,
    pub(crate) outstanding: u64,
    old_bound: u64,
    pub(crate) old_outstanding: u64,
    window: Option<Window>,
    baseline: Vec<f64>,
    pub(crate) backoff: u32,
    backoff_next: u32,
    last_confirmed: Option<Dir>,
    sample: Option<Sample>,
    #[cfg(test)]
    pub(crate) steps: Vec<Step>,
}

/// Lazily read counters for a window edge.
pub(crate) type ObsFn<'a> = &'a mut dyn FnMut() -> Obs;

impl Tuner {
    pub(crate) fn new(cfg: TuneConfig, limits: Limits, spec: LiveSpec, in_flight: u64) -> Self {
        Self {
            cfg,
            limits,
            spec,
            in_flight: in_flight.max(1),
            state: State::Warmup,
            width: spec.planned,
            seq: 0,
            outstanding: 0,
            old_bound: 0,
            old_outstanding: 0,
            window: None,
            baseline: Vec::new(),
            backoff: 0,
            backoff_next: cfg.backoff_min,
            last_confirmed: None,
            sample: None,
            #[cfg(test)]
            steps: Vec::new(),
        }
    }

    fn step(&mut self, step: Step) {
        tracing::debug!(?step, width = self.width, "live width");
        #[cfg(test)]
        self.steps.push(step);
    }

    fn pressure(&self, now: Duration, after: Option<Duration>) -> Pressure {
        self.limits.classify(self.sample.as_ref(), now, after)
    }

    /// Whether growing to `to` is allowed by pressure (a reading taken after `after`).
    fn may_grow_to(&self, to: u32, now: Duration, after: Option<Duration>) -> bool {
        to <= self.spec.planned || self.pressure(now, after) == Pressure::Good
    }

    /// Whether a probe window at `rate` keeps the step, against `baseline`. The
    /// bounds are inclusive.
    pub(crate) fn keeps(&self, dir: Dir, rate: f64, baseline: f64) -> bool {
        match dir {
            Dir::Up => rate >= self.cfg.widen_gain * baseline,
            Dir::Down => rate >= self.cfg.narrow_keep * baseline,
        }
    }

    fn set_width(&mut self, to: u32) -> Option<u32> {
        self.window = None;
        if to == self.width {
            return None;
        }
        self.width = to;
        // Everything admitted so far is old work from now on.
        self.old_bound = self.seq;
        self.old_outstanding = self.outstanding;
        Some(to)
    }

    fn back_off(&mut self) {
        self.backoff = self.backoff_next;
        self.backoff_next = (self.backoff_next * 2).min(self.cfg.backoff_max);
    }

    fn revert(&mut self, why: Why) -> Option<u32> {
        let State::Probing(p) = &self.state else {
            return None;
        };
        let from = p.from;
        self.state = State::Warmup;
        self.baseline.clear();
        self.back_off();
        self.step(Step::Reverted { to: from, why });
        self.set_width(from)
    }

    fn relief(&mut self) -> Option<u32> {
        let to = self.width - 1;
        self.state = State::Warmup;
        self.baseline.clear();
        self.step(Step::Relief { to });
        self.set_width(to)
    }

    fn discontinuity(&mut self, why: Why) -> Option<u32> {
        if matches!(self.state, State::Probing(_)) {
            return self.revert(why);
        }
        self.window = None;
        self.baseline.clear();
        self.state = State::Warmup;
        self.step(Step::Discarded(why));
        None
    }

    /// A probe past its deadline is reverted, whatever the event.
    fn overdue(&mut self, now: Duration) -> Option<Option<u32>> {
        match &self.state {
            State::Probing(p) if now >= p.deadline => Some(self.revert(Why::Deadline)),
            _ => None,
        }
    }

    fn maybe_open(&mut self, now: Duration, obs: ObsFn) {
        if self.window.is_none()
            && self.old_outstanding == 0
            && self.outstanding > 0
            && self.state != State::Stopped
        {
            self.window = Some(Window {
                start: now,
                items: 0,
                obs: obs(),
            });
        }
    }

    fn leave(&mut self, seq: u64) {
        debug_assert!(self.outstanding > 0, "more items left than entered");
        self.outstanding = self.outstanding.saturating_sub(1);
        if seq <= self.old_bound {
            self.old_outstanding = self.old_outstanding.saturating_sub(1);
        }
    }

    /// An item is about to be queued; returns its sequence number. A width this
    /// returns is published before the item is queued.
    pub(crate) fn admit(&mut self, now: Duration, obs: ObsFn) -> (u64, Option<u32>) {
        self.seq += 1;
        self.outstanding += 1;
        let seq = self.seq;
        if self.state == State::Stopped {
            return (seq, None);
        }
        if let Some(change) = self.overdue(now) {
            return (seq, change);
        }
        self.maybe_open(now, obs);
        (seq, None)
    }

    /// An item came out of the pipeline. `seq` is `None` for an item the pipeline
    /// made itself (a panic replacement), which was never admitted.
    pub(crate) fn output(
        &mut self,
        now: Duration,
        seq: Option<u64>,
        useful: bool,
        obs: ObsFn,
    ) -> Option<u32> {
        if let Some(seq) = seq {
            self.leave(seq);
        }
        if self.state == State::Stopped {
            return None;
        }
        if let Some(change) = self.overdue(now) {
            return change;
        }
        if !useful {
            return self.discontinuity(Why::Failed);
        }
        if self.outstanding == 0 {
            return self.discontinuity(Why::Drained);
        }
        match &mut self.window {
            Some(w) => w.items += 1,
            None => {
                self.maybe_open(now, obs);
                return None;
            }
        }
        self.maybe_close(now, obs)
    }

    /// An admitted item was dropped inside the pipeline.
    pub(crate) fn lost(&mut self, now: Duration, seq: u64) -> Option<u32> {
        self.leave(seq);
        if self.state == State::Stopped {
            return None;
        }
        if let Some(change) = self.overdue(now) {
            return change;
        }
        self.discontinuity(Why::Lost)
    }

    /// A volume was cancelled or failed: what is in flight no longer measures work.
    pub(crate) fn invalidate(&mut self, now: Duration) -> Option<u32> {
        if self.state == State::Stopped {
            return None;
        }
        if let Some(change) = self.overdue(now) {
            return change;
        }
        self.discontinuity(Why::Cancelled)
    }

    /// A pressure sample (taken before the lock; it is only data here).
    pub(crate) fn sampled(&mut self, sample: Sample, now: Duration) -> Option<u32> {
        self.sample = Some(sample);
        if self.state == State::Stopped {
            return None;
        }
        if let Some(change) = self.overdue(now) {
            return change;
        }
        if self.width <= self.spec.planned {
            return None;
        }
        match &self.state {
            State::Probing(p) if p.dir == Dir::Up => {
                if self.pressure(now, None) == Pressure::Bad {
                    return self.revert(Why::Pressure);
                }
                None
            }
            State::Probing(_) => None,
            _ if self.pressure(now, None) != Pressure::Good => self.relief(),
            _ => None,
        }
    }

    pub(crate) fn stop(&mut self) {
        self.state = State::Stopped;
        self.window = None;
    }

    fn maybe_close(&mut self, now: Duration, obs: ObsFn) -> Option<u32> {
        let w = self.window?;
        let need = if self.state == State::Warmup {
            self.cfg.min_items.max(self.in_flight)
        } else {
            self.cfg.min_items
        };
        if w.items < need || secs_between(w.start, now) < self.cfg.min_secs {
            return None;
        }
        let end = obs();
        let stats = Stats::of(&w, &end, now, &self.cfg);
        self.window = Some(Window {
            start: now,
            items: 0,
            obs: end,
        });
        match self.state {
            State::Warmup => {
                self.state = State::Observing;
                self.step(Step::WarmedUp);
                None
            }
            State::Observing => self.observed(now, stats),
            State::Probing(_) => self.probed(now, stats),
            State::Stopped => None,
        }
    }

    fn observed(&mut self, now: Duration, s: Stats) -> Option<u32> {
        if let Some(why) = s.invalid {
            self.baseline.clear();
            self.step(Step::Discarded(why));
            return None;
        }
        self.step(Step::Observed { rate: s.rate });
        self.baseline.push(s.rate);
        if self.baseline.len() > 2 {
            self.baseline.remove(0);
        }
        if self.width > self.spec.planned && self.pressure(now, None) != Pressure::Good {
            return self.relief();
        }
        if self.backoff > 0 {
            self.backoff -= 1;
            return None;
        }
        if self.baseline.len() < 2 {
            return None;
        }
        let base = self.baseline.iter().copied().fold(0.0, f64::max);
        let cfg = self.cfg;
        let widen = s.busy >= cfg.widen_busy
            && s.blocked < cfg.widen_blocked_max
            && s.down_starved >= cfg.widen_down_starved;
        if widen && self.width < self.spec.ceiling && self.may_grow_to(self.width + 1, now, None) {
            return self.begin(now, Dir::Up, base);
        }
        if s.blocked >= cfg.narrow_blocked && self.width > self.spec.floor {
            return self.begin(now, Dir::Down, base);
        }
        None
    }

    fn begin(&mut self, now: Duration, dir: Dir, baseline: f64) -> Option<u32> {
        let from = self.width;
        let to = match dir {
            Dir::Up => from + 1,
            Dir::Down => from - 1,
        };
        let cfg = &self.cfg;
        let settle = cfg
            .min_settle_secs
            .max(3.0 * self.in_flight as f64 / baseline);
        let window = (4.0 * cfg.min_secs).max(2.0 * cfg.min_items as f64 / baseline);
        let budget = settle + cfg.confirm_windows as f64 * window;
        self.state = State::Probing(Probe {
            dir,
            from,
            to,
            baseline,
            started: now,
            deadline: now + Duration::from_secs_f64(budget),
            rates: Vec::new(),
        });
        self.step(Step::Began { dir, from, to });
        self.set_width(to)
    }

    fn probed(&mut self, now: Duration, s: Stats) -> Option<u32> {
        let State::Probing(p) = &self.state else {
            return None;
        };
        if let Some(why) = s.invalid {
            return self.revert(why);
        }
        let (dir, to, started, baseline) = (p.dir, p.to, p.started, p.baseline);
        if !self.keeps(dir, s.rate, baseline) {
            return self.revert(Why::Slower);
        }
        if dir == Dir::Up && !self.may_grow_to(to, now, Some(started)) {
            return self.revert(Why::Pressure);
        }
        self.step(Step::Passed { rate: s.rate });
        let State::Probing(p) = &mut self.state else {
            return None;
        };
        p.rates.push(s.rate);
        if p.rates.len() < self.cfg.confirm_windows {
            return None;
        }
        let rates = std::mem::take(&mut p.rates);
        self.state = State::Observing;
        self.baseline = rates.iter().rev().take(2).rev().copied().collect();
        if self.last_confirmed.is_some_and(|d| d != dir) {
            self.back_off();
        } else {
            self.backoff = 0;
            self.backoff_next = self.cfg.backoff_min;
        }
        self.last_confirmed = Some(dir);
        self.step(Step::Confirmed { width: to });
        None
    }
}

/// Wiring tests put the tuner in a state directly; its transitions are tested
/// through the event methods above.
#[cfg(test)]
impl Tuner {
    pub(crate) fn force_width(&mut self, to: u32) -> Option<u32> {
        self.state = State::Warmup;
        self.baseline.clear();
        self.set_width(to)
    }

    pub(crate) fn force_probe(&mut self, now: Duration, dir: Dir, baseline: f64) -> Option<u32> {
        self.begin(now, dir, baseline)
    }

    pub(crate) fn force_observing(&mut self, baseline: Vec<f64>) {
        self.state = State::Observing;
        self.baseline = baseline;
    }

    pub(crate) fn window_open(&self) -> bool {
        self.window.is_some()
    }
}

// --- the live stage ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starved,
    Busy,
    Blocked,
    /// Not admitted at the current width: counts toward nothing.
    Parked,
    Gone,
}

impl Phase {
    fn slot(self) -> Option<usize> {
        match self {
            Phase::Starved => Some(0),
            Phase::Busy => Some(1),
            Phase::Blocked => Some(2),
            Phase::Parked | Phase::Gone => None,
        }
    }
}

/// The tuned stage's accounting: workers per phase and each phase's integral, up to
/// `last`. Every change and every read takes the time inside the lock, so a cut is
/// consistent: busy + blocked + starved = worker-seconds.
#[derive(Debug, Clone, Copy, Default)]
struct Acct {
    n: [u32; 3],
    secs: [f64; 3],
    worker_seconds: f64,
    items: u64,
    last: Duration,
}

impl Acct {
    fn accrue(&mut self, now: Duration) {
        let dt = secs_between(self.last, now);
        for i in 0..3 {
            self.secs[i] += f64::from(self.n[i]) * dt;
        }
        self.worker_seconds += f64::from(self.n.iter().sum::<u32>()) * dt;
        self.last = self.last.max(now);
    }

    fn active(&self) -> u32 {
        self.n.iter().sum()
    }
}

struct LiveStage {
    key: String,
    name: String,
    device: String,
    device_bound: bool,
    /// Workers `0..target` are admitted. Written only under the stage's input queue
    /// lock (see [`Shared::apply`]).
    target: AtomicU32,
    closed: AtomicBool,
    park: Mutex<()>,
    park_cv: Condvar,
    acct: Mutex<Acct>,
    clock: Arc<dyn Clock>,
}

impl LiveStage {
    fn target(&self) -> u32 {
        self.target.load(Ordering::SeqCst)
    }

    fn set(&self, phase: &mut Phase, to: Phase, item_done: bool) {
        let mut a = self.acct.lock();
        let now = self.clock.now();
        a.accrue(now);
        if let Some(i) = phase.slot() {
            a.n[i] -= 1;
        }
        if let Some(i) = to.slot() {
            a.n[i] += 1;
        }
        if item_done {
            a.items += 1;
        }
        *phase = to;
    }

    fn snapshot(&self) -> (Duration, Acct) {
        let mut a = self.acct.lock();
        let now = self.clock.now();
        a.accrue(now);
        (now, *a)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let _g = self.park.lock();
        self.park_cv.notify_all();
    }

    fn row(&self, a: &Acct) -> StageReport {
        StageReport {
            key: self.key.clone(),
            name: self.name.clone(),
            device: self.device.clone(),
            workers: a.active().max(1),
            items: a.items,
            busy_seconds: a.secs[1],
            blocked_seconds: a.secs[2],
            starved_seconds: a.secs[0],
            worker_seconds: Some(a.worker_seconds),
            utilisation: if a.worker_seconds > 0.0 {
                a.secs[1] / a.worker_seconds
            } else {
                0.0
            },
            device_bound: self.device_bound,
        }
    }
}

/// Tells the tuner an admitted item is gone without coming out.
trait LostSink: Send + Sync {
    fn lost(&self, seq: u64);
}

/// An admitted item's ticket. Dropping it anywhere but the sink reports the item lost.
pub(crate) struct Token {
    seq: Option<u64>,
    sink: Option<Weak<dyn LostSink>>,
}

impl Token {
    fn consume(&mut self) -> Option<u64> {
        self.sink = None;
        self.seq
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        if let (Some(seq), Some(sink)) = (self.seq, self.sink.take().and_then(|w| w.upgrade())) {
            sink.lost(seq);
        }
    }
}

/// An item with its ticket, as it travels through a live pipeline.
pub(crate) struct Envelope<T> {
    item: T,
    token: Token,
}

impl<T> Envelope<T> {
    /// An item the pipeline made (a panic's replacement): never admitted, not counted.
    fn untracked(item: T) -> Self {
        Envelope {
            item,
            token: Token {
                seq: None,
                sink: None,
            },
        }
    }
}

/// Whether an output item is a completed, wanted page.
pub type UsefulFn<T> = Arc<dyn Fn(&T) -> bool + Send + Sync>;

/// Takes a pressure reading (see [`crate::pressure::read_host`]).
pub type ProbeFn = Arc<dyn Fn() -> Result<Reading, String> + Send + Sync>;

/// What a live pipeline needs beyond its stages.
pub struct LiveOptions<T> {
    pub clock: Arc<dyn Clock>,
    pub is_useful: UsefulFn<T>,
    pub probe: ProbeFn,
    pub tune: TuneConfig,
    pub limits: Limits,
}

struct Shared<T> {
    tuner: Mutex<Tuner>,
    stage: Arc<LiveStage>,
    input: Arc<Queue<Envelope<T>>>,
    down: Option<Arc<StageInfo>>,
    clock: Arc<dyn Clock>,
    probe: ProbeFn,
    /// Whether pressure can matter (the ceiling is above the planned width).
    samples: bool,
    sample_every: Duration,
    last_sample: AtomicU64,
}

impl<T: Send + 'static> Shared<T> {
    fn obs(&self) -> Obs {
        let (_, a) = self.stage.snapshot();
        let (down_starved, down_workers) = match &self.down {
            Some(d) => (d.counters.lock().starved, d.workers),
            None => (0.0, 0),
        };
        Obs {
            busy: a.secs[1],
            blocked: a.secs[2],
            starved: a.secs[0],
            worker_seconds: a.worker_seconds,
            down_starved,
            down_workers,
        }
    }

    /// Run one tuner event and publish its width, all under the tuner's lock.
    fn event<R>(&self, f: impl FnOnce(&mut Tuner, Duration, ObsFn) -> (R, Option<u32>)) -> R {
        let mut t = self.tuner.lock();
        let now = self.clock.now();
        let (r, change) = f(&mut t, now, &mut || self.obs());
        if let Some(width) = change {
            // Published under the input queue's lock: a worker checks its admission
            // under that lock as it takes an item, so no retired worker takes another.
            self.input
                .locked(|| self.stage.target.store(width, Ordering::SeqCst));
            let _g = self.stage.park.lock();
            self.stage.park_cv.notify_all();
            tracing::info!(stage = %self.stage.key, width, "live width");
        }
        r
    }

    /// A pressure sample if one is due, taken with no lock held.
    fn maybe_sample(&self) -> Option<Sample> {
        if !self.samples {
            return None;
        }
        let now = self.clock.now();
        let last = Duration::from_nanos(self.last_sample.load(Ordering::SeqCst));
        if last != Duration::ZERO && now.saturating_sub(last) < self.sample_every {
            return None;
        }
        self.last_sample
            .store(now.as_nanos().max(1) as u64, Ordering::SeqCst);
        Some(Sample {
            at: now,
            reading: (self.probe)(),
        })
    }
}

impl<T: Send + 'static> LostSink for Shared<T> {
    fn lost(&self, seq: u64) {
        self.event(|t, now, _| ((), t.lost(now, seq)));
    }
}

/// A pipeline whose one tuned stage changes width live (see the module docs).
pub struct LivePipeline<T: Send + 'static> {
    queues: Vec<Arc<Queue<Envelope<T>>>>,
    /// Per stage: the fixed-width stages' info (`None` at the tuned stage).
    fixed: Vec<Option<Arc<StageInfo>>>,
    index: usize,
    shared: Arc<Shared<T>>,
    lost_sink: Weak<dyn LostSink>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    started: Duration,
    items_out: Mutex<u64>,
    is_useful: UsefulFn<T>,
}

impl<T: Send + 'static> LivePipeline<T> {
    pub fn start(
        thread_prefix: &str,
        defs: &[StageDef<T>],
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        spec: LiveSpec,
        opts: LiveOptions<T>,
    ) -> std::io::Result<Arc<Self>> {
        let LiveOptions {
            clock,
            is_useful,
            probe,
            tune,
            limits,
        } = opts;
        let index = spec.stage;
        let tuned = &defs[index];
        let queues: Vec<Arc<Queue<Envelope<T>>>> = make_queues(defs, source_capacity, &clock);
        let fixed: Vec<Option<Arc<StageInfo>>> = defs
            .iter()
            .enumerate()
            .map(|(i, d)| (i != index).then(|| StageInfo::of(d)))
            .collect();
        let in_flight = u64::from(source_capacity)
            + defs
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let w = if i == index {
                        spec.ceiling
                    } else {
                        d.workers.max(1)
                    };
                    u64::from(d.capacity) + u64::from(w)
                })
                .sum::<u64>();
        let started = clock.now();
        let stage = Arc::new(LiveStage {
            key: tuned.key.clone(),
            name: tuned.name.clone(),
            device: tuned.device.clone(),
            device_bound: tuned.device_bound,
            target: AtomicU32::new(spec.planned),
            closed: AtomicBool::new(false),
            park: Mutex::new(()),
            park_cv: Condvar::new(),
            acct: Mutex::new(Acct {
                n: [spec.planned, 0, 0],
                last: started,
                ..Acct::default()
            }),
            clock: clock.clone(),
        });
        let shared = Arc::new(Shared {
            tuner: Mutex::new(Tuner::new(tune, limits, spec, in_flight)),
            stage,
            input: queues[index].clone(),
            down: fixed.get(index + 1).cloned().flatten(),
            clock: clock.clone(),
            probe,
            samples: spec.ceiling > spec.planned,
            sample_every: tune.sample_every,
            last_sample: AtomicU64::new(0),
        });
        let as_sink: Arc<dyn LostSink> = shared.clone();
        let pipeline = Arc::new(Self {
            queues,
            fixed,
            index,
            lost_sink: Arc::downgrade(&as_sink),
            shared,
            threads: Mutex::new(Vec::new()),
            started,
            items_out: Mutex::new(0),
            is_useful,
        });
        if let Err(e) = pipeline.spawn_all(thread_prefix, defs, on_panic, spec, &clock) {
            pipeline.shutdown();
            return Err(e);
        }
        Ok(pipeline)
    }

    fn spawn_all(
        self: &Arc<Self>,
        thread_prefix: &str,
        defs: &[StageDef<T>],
        on_panic: Option<PanicFn<T>>,
        spec: LiveSpec,
        clock: &Arc<dyn Clock>,
    ) -> std::io::Result<()> {
        let wrapped_panic: Option<PanicFn<Envelope<T>>> = on_panic.clone().map(|f| {
            Arc::new(move |msg: String| f(msg).map(Envelope::untracked)) as PanicFn<Envelope<T>>
        });
        for (i, def) in defs.iter().enumerate() {
            let inq = self.queues[i].clone();
            let outq = self.queues[i + 1].clone();
            if i == self.index {
                for id in 0..spec.ceiling {
                    let (inq, outq) = (inq.clone(), outq.clone());
                    let stage = self.shared.stage.clone();
                    let run = def.run.clone();
                    let on_panic = on_panic.clone();
                    let phase = if id < spec.planned {
                        Phase::Starved
                    } else {
                        Phase::Parked
                    };
                    let handle = std::thread::Builder::new()
                        .name(format!("{thread_prefix}-{}-{id}", def.key))
                        .spawn(move || live_worker(id, inq, outq, stage, run, on_panic, phase))?;
                    self.threads.lock().push(handle);
                }
                continue;
            }
            let run = def.run.clone();
            // The token rides along; a panic drops it and reports the item lost.
            let run: StageFn<Envelope<T>> = Arc::new(move |e: Envelope<T>| {
                let Envelope { item, token } = e;
                Envelope {
                    item: run(item),
                    token,
                }
            });
            let info = self.fixed[i].clone().expect("a fixed stage");
            for w in 0..def.workers.max(1) {
                let (inq, outq, info, run) = (inq.clone(), outq.clone(), info.clone(), run.clone());
                let (on_panic, clock) = (wrapped_panic.clone(), clock.clone());
                let handle = std::thread::Builder::new()
                    .name(format!("{thread_prefix}-{}-{w}", def.key))
                    .spawn(move || worker(inq, outq, info, run, on_panic, clock))?;
                self.threads.lock().push(handle);
            }
        }
        Ok(())
    }

    /// Feed one item (waits for room). Gives it back once the pipeline is closed.
    pub fn put(&self, item: T) -> Result<(), T> {
        let seq = self.shared.event(|t, now, obs| t.admit(now, obs));
        let env = Envelope {
            item,
            token: Token {
                seq: Some(seq),
                sink: Some(self.lost_sink.clone()),
            },
        };
        self.queues[0].put(env).map_err(|e| e.item)
    }

    /// The next finished item (waits); `None` once closed.
    pub fn take(&self) -> Option<T> {
        let env = self.queues.last()?.get()?;
        *self.items_out.lock() += 1;
        let useful = (self.is_useful)(&env.item);
        if let Some(sample) = self.shared.maybe_sample() {
            self.shared.event(|t, now, _| ((), t.sampled(sample, now)));
        }
        let Envelope { item, mut token } = env;
        let seq = token.consume();
        self.shared
            .event(|t, now, obs| ((), t.output(now, seq, useful, obs)));
        Some(item)
    }

    /// What is in flight no longer measures the pipeline (a volume was cancelled).
    pub fn invalidate(&self) {
        self.shared.event(|t, now, _| ((), t.invalidate(now)));
    }

    /// Stop: the tuner stops deciding, every queue is closed, held items dropped,
    /// threads (parked ones too) joined.
    pub fn shutdown(&self) {
        self.shared.tuner.lock().stop();
        self.shared.stage.close();
        for q in &self.queues {
            q.close();
        }
        let threads = std::mem::take(&mut *self.threads.lock());
        for t in threads {
            let _ = t.join();
        }
    }

    /// The width the tuned stage runs at now.
    pub fn width(&self) -> u32 {
        self.shared.stage.target()
    }

    /// Cumulative counters since the pipeline started, cut at one instant for the
    /// tuned stage; the other stages report as fixed-width stages do.
    pub fn report(&self) -> PipelineReport {
        let (now, acct) = self.shared.stage.snapshot();
        let elapsed = secs_between(self.started, now);
        let stages = self
            .fixed
            .iter()
            .map(|s| match s {
                Some(info) => info.report(elapsed),
                None => self.shared.stage.row(&acct),
            })
            .collect();
        PipelineReport {
            elapsed_seconds: elapsed,
            items: *self.items_out.lock(),
            stages,
            queues: self.queues.iter().map(|q| q.report(elapsed)).collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_tuner<R>(
        &self,
        f: impl FnOnce(&mut Tuner, Duration) -> (R, Option<u32>),
    ) -> R {
        self.shared.event(|t, now, _| f(t, now))
    }

    /// Every admitted worker is waiting for work (so a test may move the clock).
    #[cfg(test)]
    pub(crate) fn all_waiting(&self) -> bool {
        let target = self.width() as usize;
        self.fixed.iter().enumerate().all(|(i, s)| {
            let want = s.as_ref().map_or(target, |s| s.workers as usize);
            self.queues[i].waiting().1 >= want
        })
    }

    #[cfg(test)]
    fn acct(&self) -> Acct {
        self.shared.stage.snapshot().1
    }
}

impl<T: Send + 'static> Drop for LivePipeline<T> {
    fn drop(&mut self) {
        self.shared.tuner.lock().stop();
        self.shared.stage.close();
        for q in &self.queues {
            q.close();
        }
    }
}

/// A worker of the tuned stage. Workers `0..target` take work; the rest park. A
/// worker over the target finishes the item it holds, hands it on, and parks.
fn live_worker<T: Send + 'static>(
    id: u32,
    inq: Arc<Queue<Envelope<T>>>,
    outq: Arc<Queue<Envelope<T>>>,
    stage: Arc<LiveStage>,
    run: StageFn<T>,
    on_panic: Option<PanicFn<T>>,
    mut phase: Phase,
) {
    loop {
        if phase == Phase::Parked {
            {
                let mut g = stage.park.lock();
                while !stage.closed.load(Ordering::SeqCst) && id >= stage.target() {
                    stage.park_cv.wait(&mut g);
                }
            }
            if stage.closed.load(Ordering::SeqCst) {
                stage.set(&mut phase, Phase::Gone, false);
                return;
            }
            stage.set(&mut phase, Phase::Starved, false);
        }
        let env = match inq.get_admitted(
            || id < stage.target(),
            bunko_core::mem::release_thread_cache,
        ) {
            Dequeue::Item(env) => env,
            Dequeue::Retired => {
                bunko_core::mem::release_thread_cache();
                stage.set(&mut phase, Phase::Parked, false);
                continue;
            }
            Dequeue::Done => {
                stage.set(&mut phase, Phase::Gone, false);
                return;
            }
        };
        stage.set(&mut phase, Phase::Busy, false);
        let Envelope { item, token } = env;
        let out = match catch_unwind(AssertUnwindSafe(|| run(item))) {
            Ok(item) => Some(Envelope { item, token }),
            Err(panic) => {
                let msg = panic_text(&*panic);
                tracing::error!(stage = %stage.key, "stage panicked: {msg}");
                // The item is gone: the tuner hears it now, not when a page times out.
                drop(token);
                on_panic
                    .as_ref()
                    .and_then(|f| f(msg))
                    .map(Envelope::untracked)
            }
        };
        stage.set(&mut phase, Phase::Blocked, true);
        // A refused hand-off (closed) drops the envelope here, with no lock held.
        let closed = out.is_some_and(|e| outq.put(e).is_err());
        if closed {
            stage.set(&mut phase, Phase::Gone, false);
            return;
        }
        stage.set(&mut phase, Phase::Starved, false);
    }
}

// --- the one switch ---------------------------------------------------------------

/// The pipeline a session runs: the trunk's fixed-width one, or a live one.
pub enum StagePipeline<T: Send + 'static> {
    Fixed(Arc<Pipeline<T>>),
    Live(Arc<LivePipeline<T>>),
}

impl<T: Send + 'static> Clone for StagePipeline<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Fixed(p) => Self::Fixed(p.clone()),
            Self::Live(p) => Self::Live(p.clone()),
        }
    }
}

impl<T: Send + 'static> StagePipeline<T> {
    /// Start the pipeline `mode` names. A live pipeline that cannot start its threads
    /// is replaced by the fixed one (its parked workers are the extra threads).
    pub fn start(
        thread_prefix: &str,
        defs: Vec<StageDef<T>>,
        source_capacity: u32,
        on_panic: Option<PanicFn<T>>,
        mode: WidthMode,
        opts: LiveOptions<T>,
    ) -> std::io::Result<Self> {
        let clock = opts.clock.clone();
        if let WidthMode::Live(spec) = mode {
            match LivePipeline::start(
                thread_prefix,
                &defs,
                source_capacity,
                on_panic.clone(),
                spec,
                opts,
            ) {
                Ok(p) => return Ok(Self::Live(p)),
                Err(e) => tracing::warn!("live widths unavailable, running fixed: {e}"),
            }
        }
        Pipeline::start_with_clock(thread_prefix, defs, source_capacity, on_panic, clock)
            .map(Self::Fixed)
    }

    pub fn put(&self, item: T) -> Result<(), T> {
        match self {
            Self::Fixed(p) => p.put(item),
            Self::Live(p) => p.put(item),
        }
    }

    pub fn take(&self) -> Option<T> {
        match self {
            Self::Fixed(p) => p.take(),
            Self::Live(p) => p.take(),
        }
    }

    pub fn report(&self) -> PipelineReport {
        match self {
            Self::Fixed(p) => p.report(),
            Self::Live(p) => p.report(),
        }
    }

    /// A volume stopped early: nothing to do at fixed widths.
    pub fn invalidate(&self) {
        if let Self::Live(p) = self {
            p.invalidate();
        }
    }

    pub fn shutdown(&self) {
        match self {
            Self::Fixed(p) => p.shutdown(),
            Self::Live(p) => p.shutdown(),
        }
    }

    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live(_))
    }

    #[cfg(test)]
    pub(crate) fn all_waiting(&self) -> bool {
        match self {
            Self::Fixed(p) => p.all_waiting(),
            Self::Live(p) => p.all_waiting(),
        }
    }

    #[cfg(test)]
    pub(crate) fn takers_waiting(&self) -> usize {
        match self {
            Self::Fixed(p) => p.takers_waiting(),
            Self::Live(p) => p.queues.last().map_or(0, |q| q.waiting().1),
        }
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
