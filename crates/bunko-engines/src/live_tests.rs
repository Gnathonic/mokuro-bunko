//! Tests of the live width: the tuner's transitions driven through its events with a
//! simulated clock (no threads), then the wiring through a real [`LivePipeline`]
//! with a fake clock and gates at each race point.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::pressure::Reading;
use crate::testkit::{FakeClock, Gate, OpenOnDrop, within};

const HEALTHY: Reading = Reading {
    cpu_pressure: 0.1,
    available_mb: 8192.0,
    rss_mb: 512.0,
    total_mb: 16384.0,
};
const STRAINED: Reading = Reading {
    cpu_pressure: 0.9,
    ..HEALTHY
};

fn cfg() -> TuneConfig {
    TuneConfig {
        min_items: 8,
        min_secs: 2.0,
        min_settle_secs: 2.0,
        ..TuneConfig::default()
    }
}

fn spec(planned: u32, ceiling: u32) -> LiveSpec {
    LiveSpec {
        stage: 0,
        floor: 1,
        planned,
        ceiling,
    }
}

/// How the tuned stage's workers spend a stretch of time; the rest is starved.
#[derive(Clone, Copy)]
struct Shares {
    busy: f64,
    blocked: f64,
    /// The GPU stage's starved share.
    down: f64,
}

/// A busy feeder starving the GPU.
const STARVING: Shares = Shares {
    busy: 0.95,
    blocked: 0.0,
    down: 0.5,
};
/// A feeder blocked on a saturated GPU.
const BLOCKED: Shares = Shares {
    busy: 0.6,
    blocked: 0.3,
    down: 0.0,
};
/// Waiting on its input most of the time.
const INPUT_STARVED: Shares = Shares {
    busy: 0.3,
    blocked: 0.0,
    down: 0.5,
};

/// The tuner driven by hand: a pipeline holding `flight` items, a clock, counters
/// that grow with the current width, and a pressure sample at every step when set.
struct Sim {
    t: Tuner,
    now: Duration,
    obs: Obs,
    flight: VecDeque<u64>,
    pressure: Option<Result<Reading, String>>,
    widths: Vec<u32>,
}

const IN_FLIGHT: u64 = 4;

impl Sim {
    fn new(planned: u32, ceiling: u32) -> Sim {
        Sim::with(cfg(), planned, ceiling)
    }

    fn with(cfg: TuneConfig, planned: u32, ceiling: u32) -> Sim {
        Sim {
            t: Tuner::new(cfg, Limits::default(), spec(planned, ceiling), IN_FLIGHT),
            now: Duration::ZERO,
            obs: Obs {
                down_workers: 1,
                ..Obs::default()
            },
            flight: VecDeque::new(),
            pressure: None,
            widths: Vec::new(),
        }
    }

    fn note(&mut self, change: Option<u32>) {
        if let Some(w) = change {
            self.widths.push(w);
        }
    }

    fn tick(&mut self, dt: f64, sh: Shares) {
        self.now += Duration::from_secs_f64(dt);
        let ws = f64::from(self.t.width) * dt;
        self.obs.worker_seconds += ws;
        self.obs.busy += sh.busy * ws;
        self.obs.blocked += sh.blocked * ws;
        self.obs.starved += (1.0 - sh.busy - sh.blocked) * ws;
        self.obs.down_starved += sh.down * dt;
        if let Some(reading) = self.pressure.clone() {
            let s = Sample {
                at: self.now,
                reading,
            };
            let c = self.t.sampled(s, self.now);
            self.note(c);
        }
    }

    fn admit(&mut self) {
        let o = self.obs;
        let (seq, c) = self.t.admit(self.now, &mut || o);
        self.flight.push_back(seq);
        self.note(c);
    }

    fn out_seq(&mut self, seq: u64, useful: bool) {
        let o = self.obs;
        let c = self.t.output(self.now, Some(seq), useful, &mut || o);
        self.note(c);
    }

    fn out(&mut self, useful: bool) {
        let seq = self.flight.pop_front().expect("an item in flight");
        self.out_seq(seq, useful);
    }

    fn fill(&mut self) {
        for _ in 0..IN_FLIGHT {
            self.admit();
        }
    }

    /// `n` items through a full pipeline at `rate` per second.
    fn flow(&mut self, n: usize, rate: f64, sh: Shares) {
        for _ in 0..n {
            self.tick(1.0 / rate, sh);
            self.out(true);
            self.admit();
        }
    }

    fn steps(&self) -> &[Step] {
        &self.t.steps
    }

    /// Flow items until the tuner records something (a window closed, a probe
    /// ended); returns what it recorded. Outputs of the old backlog record nothing.
    fn window(&mut self, rate: f64, sh: Shares) -> Vec<Step> {
        let before = self.t.steps.len();
        for _ in 0..1000 {
            self.tick(1.0 / rate, sh);
            self.out(true);
            self.admit();
            if self.t.steps.len() > before {
                return self.t.steps[before..].to_vec();
            }
        }
        panic!("no window closed: {:?}", self.t.state)
    }

    /// Windows until `stop` matches one of the recorded steps; returns them all.
    fn windows_until(&mut self, rate: f64, sh: Shares, stop: impl Fn(&Step) -> bool) -> Vec<Step> {
        let mut all = Vec::new();
        for _ in 0..200 {
            let got = self.window(rate, sh);
            let done = got.iter().any(&stop);
            all.extend(got);
            if done {
                return all;
            }
        }
        panic!("never reached: {all:?}")
    }

    fn began(&self) -> usize {
        self.steps()
            .iter()
            .filter(|s| matches!(s, Step::Began { .. }))
            .count()
    }

    fn reverted(&self) -> Vec<Why> {
        self.steps()
            .iter()
            .filter_map(|s| match s {
                Step::Reverted { why, .. } => Some(*why),
                _ => None,
            })
            .collect()
    }

    /// Fill the pipeline, warm up, and take the two baseline windows at `rate`.
    /// The second baseline window is where a decision can be made.
    fn settle_in(&mut self, rate: f64, sh: Shares) {
        self.fill();
        assert_eq!(self.window(rate, sh), vec![Step::WarmedUp]);
        assert_eq!(self.window(rate, sh), vec![Step::Observed { rate }]);
        let got = self.window(rate, sh);
        assert_eq!(got[0], Step::Observed { rate });
    }
}

fn is_probe(s: &Step) -> bool {
    matches!(s, Step::Began { .. })
}

fn ends_probe(s: &Step) -> bool {
    matches!(s, Step::Confirmed { .. } | Step::Reverted { .. })
}

// --- transitions ------------------------------------------------------------------

/// A warm-up window covers a pipeline's worth of items and `min_secs`; no window
/// opens on an empty pipeline.
#[test]
fn warmup_needs_a_full_window_and_a_nonempty_pipeline() {
    let mut s = Sim::new(2, 2);
    s.tick(10.0, STARVING);
    assert!(!s.t.window_open(), "nothing admitted, nothing measured");
    s.fill();
    assert!(s.t.window_open());
    s.flow(7, 4.0, STARVING);
    assert_eq!(s.t.state, State::Warmup, "7 of 8 items");
    s.flow(1, 4.0, STARVING);
    assert_eq!(s.t.state, State::Observing);
}

/// A busy feeder starving the GPU probes one wider and keeps it after two windows
/// each at least 3% faster, with a healthy reading taken since the probe began
/// (restores `online_tuner_scales_up_starving_stage`).
#[test]
fn a_starving_gpu_gets_one_more_feeder_after_two_faster_windows() {
    let mut s = Sim::new(2, 3);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    assert_eq!(s.widths, vec![3], "probe up from the plan");
    let got = s.windows_until(5.0, STARVING, ends_probe);
    let passed = got
        .iter()
        .filter(|x| matches!(x, Step::Passed { .. }))
        .count();
    assert_eq!(passed, 2);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 3 }));
    assert_eq!((s.t.width, s.t.state.clone()), (3, State::Observing));
}

/// A feeder blocked on a saturated GPU probes one narrower and keeps it while the
/// rate stays within 2% (restores the blocked-stage half).
#[test]
fn a_blocked_feeder_gives_a_worker_back_within_two_percent() {
    let mut s = Sim::new(3, 3);
    s.settle_in(4.0, BLOCKED);
    assert_eq!(s.widths, vec![2]);
    let got = s.windows_until(4.0, BLOCKED, ends_probe);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 2 }));
}

/// The acceptance bounds are inclusive and exact: 1.03 and 0.98 of the baseline keep
/// the step, anything under does not; and windows are judged by that predicate.
#[test]
fn acceptance_bounds_are_exact() {
    let s = Sim::new(2, 3);
    assert!(s.t.keeps(Dir::Up, 1.03, 1.0));
    assert!(!s.t.keeps(Dir::Up, 1.0299999, 1.0));
    assert!(s.t.keeps(Dir::Down, 0.98, 1.0));
    assert!(!s.t.keeps(Dir::Down, 0.9799999, 1.0));
    // Through windows: 8 items in 2 s against a 4.0 baseline.
    for (sh, planned, ceiling, rate, kept) in [
        (STARVING, 1, 2, 5.0, true),
        (STARVING, 1, 2, 4.0, false),
        (BLOCKED, 2, 2, 4.0, true),
        (BLOCKED, 2, 2, 3.2, false),
    ] {
        let mut s = Sim::new(planned, ceiling);
        s.pressure = Some(Ok(HEALTHY));
        s.settle_in(4.0, sh);
        let got = s.windows_until(rate, sh, ends_probe);
        let confirmed = matches!(got.last(), Some(Step::Confirmed { .. }));
        assert_eq!(confirmed, kept, "{rate}: {got:?}");
    }
}

/// One slow window reverts; back-off then skips 2, 4, 8, 16, 32 whole windows
/// before the next probe, and stays at 32.
#[test]
fn a_failed_probe_reverts_and_backs_off_two_to_thirty_two_windows() {
    let mut s = Sim::new(1, 2);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    let mut waits = Vec::new();
    for _ in 0..6 {
        let got = s.windows_until(4.0, STARVING, ends_probe);
        assert_eq!(
            got.last(),
            Some(&Step::Reverted {
                to: 1,
                why: Why::Slower
            })
        );
        let backoff = s.t.backoff;
        let got = s.windows_until(4.0, STARVING, is_probe);
        let observed = got
            .iter()
            .filter(|x| matches!(x, Step::Observed { .. }))
            .count();
        waits.push((backoff, observed));
    }
    // A probe needs two baseline windows and `backoff` skipped ones.
    assert_eq!(
        waits,
        vec![(2, 3), (4, 5), (8, 9), (16, 17), (32, 33), (32, 33)],
        "(back-off, observed windows until the next probe)"
    );
}

/// Alternating fast and slow windows never confirm: the two probe windows must
/// both pass, one after the other (I4).
#[test]
fn alternating_noise_cannot_confirm_a_probe() {
    let mut s = Sim::new(1, 2);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    for _ in 0..4 {
        if !matches!(s.t.state, State::Probing(_)) {
            s.windows_until(4.0, STARVING, is_probe);
        }
        assert!(matches!(s.window(5.0, STARVING)[..], [Step::Passed { .. }]));
        assert!(
            matches!(s.t.state, State::Probing(_)),
            "one pass is not enough"
        );
        let got = s.window(4.0, STARVING);
        assert!(matches!(got[..], [Step::Reverted { .. }]), "{got:?}");
    }
    assert!(
        !s.steps()
            .iter()
            .any(|x| matches!(x, Step::Confirmed { .. }))
    );
}

/// After a change no window opens until every item admitted before it has left,
/// however deep the old backlog: those outputs are never measured (I4).
#[test]
fn the_old_backlog_leaves_before_anything_is_measured() {
    let mut s = Sim::new(2, 2);
    s.fill();
    s.window(4.0, BLOCKED);
    // Thirty more items queue at the old width, then the probe starts.
    for _ in 0..30 {
        s.admit();
    }
    let c = s.t.force_probe(s.now, Dir::Down, 4.0);
    s.note(c);
    assert_eq!(s.t.old_outstanding, 34);
    s.admit(); // admitted at the new width
    for _ in 0..33 {
        s.tick(0.01, BLOCKED);
        s.out(true);
        assert!(!s.t.window_open(), "old work is never measured");
    }
    s.tick(0.01, BLOCKED);
    s.out(true);
    assert_eq!(s.t.old_outstanding, 0);
    assert!(s.t.window_open(), "measured from the last old item on");
}

/// A probe whose old work never clears (one old item held while others flow) ends
/// at its deadline, and with no outputs at all an admission after the deadline
/// reverts before its item is queued (N3).
#[test]
fn an_old_item_held_forever_cannot_keep_an_unconfirmed_width() {
    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    let State::Probing(p) = s.t.state.clone() else {
        panic!("{:?}", s.t.state)
    };
    let held = s.flight.pop_front().unwrap();
    while s.now < p.deadline {
        assert_eq!(s.t.width, 1);
        assert!(!s.t.window_open());
        s.tick(0.25, BLOCKED);
        let seq = s.flight.pop_back().unwrap();
        s.out_seq(seq, true);
        s.admit();
    }
    assert_eq!(s.t.width, 2, "reverted at the deadline");
    assert_eq!(s.reverted(), vec![Why::Deadline]);
    s.out_seq(held, true);

    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    let State::Probing(p) = s.t.state.clone() else {
        panic!()
    };
    s.now = p.deadline;
    s.admit();
    assert_eq!(s.widths, vec![1, 2], "reverted by the admission itself");
}

/// Every discontinuity ends a probe and restarts warm-up: a failed or cancelled
/// output, a lost item, a cancellation, the pipeline draining (I5). Outside a probe
/// it drops the window and the baseline.
#[test]
fn every_discontinuity_reverts_a_probe() {
    type Hit = fn(&mut Sim);
    let cases: [(Why, Hit); 4] = [
        (Why::Failed, |s| s.out(false)),
        (Why::Lost, |s| {
            let seq = s.flight.pop_front().unwrap();
            let c = s.t.lost(s.now, seq);
            s.note(c);
        }),
        (Why::Cancelled, |s| {
            let c = s.t.invalidate(s.now);
            s.note(c);
        }),
        (Why::Drained, |s| {
            while !s.flight.is_empty() {
                s.out(true);
            }
        }),
    ];
    for (why, hit) in cases {
        let mut s = Sim::new(2, 2);
        s.settle_in(4.0, BLOCKED);
        hit(&mut s);
        assert_eq!(s.widths, vec![1, 2], "{why:?}");
        assert_eq!(s.reverted(), vec![why]);
        assert_eq!(s.t.state, State::Warmup);
        assert_eq!(s.t.backoff, 2, "a discontinuity backs off too");

        let mut s = Sim::new(2, 2);
        s.fill();
        s.window(4.0, BLOCKED);
        s.window(4.0, BLOCKED);
        assert_eq!(s.t.state, State::Observing);
        hit(&mut s);
        assert_eq!(s.t.state, State::Warmup, "{why:?}");
        assert!(s.widths.is_empty());
    }
}

/// The last item leaving and the next arriving are ordered by the tuner's lock, so
/// a refill can never hide a drain: in either order the outcome is exact (N5).
#[test]
fn a_drain_is_seen_in_either_order_against_a_refill() {
    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    while s.flight.len() > 1 {
        let seq = s.flight.pop_back().unwrap();
        s.out_seq(seq, true);
    }
    s.out(true);
    s.admit();
    assert_eq!(s.reverted(), vec![Why::Drained], "emptied, then refilled");

    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    while s.flight.len() > 1 {
        let seq = s.flight.pop_back().unwrap();
        s.out_seq(seq, true);
    }
    let last = s.flight.pop_front().unwrap();
    s.admit();
    s.out_seq(last, true);
    assert!(s.reverted().is_empty(), "refilled first: never empty");
    assert!(matches!(s.t.state, State::Probing(_)));
}

/// An input-starved window measures the feeder's source, not the pipeline: it is
/// discarded while observing and reverts a probe.
#[test]
fn input_starved_windows_are_not_measurements() {
    let mut s = Sim::new(2, 2);
    s.fill();
    s.window(4.0, BLOCKED);
    for _ in 0..5 {
        assert_eq!(
            s.window(4.0, INPUT_STARVED),
            vec![Step::Discarded(Why::InputStarved)]
        );
    }
    assert_eq!(s.began(), 0);

    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    s.window(4.0, INPUT_STARVED);
    assert_eq!(s.reverted(), vec![Why::InputStarved]);
}

/// Pressure fails closed (I6): past the planned width the pool grows only on a
/// `Good` reading, keeps the step only on one taken after the probe began, reverts
/// on a `Bad` one, and steps back down on anything but `Good`. At or below the plan
/// pressure is not consulted, and narrowing never needs it.
#[test]
fn pressure_gates_only_growth_past_the_plan() {
    for pressure in [None, Some(Err("no psi".into())), Some(Ok(STRAINED))] {
        let mut s = Sim::new(2, 4);
        s.pressure = pressure.clone();
        s.settle_in(4.0, STARVING);
        for _ in 0..10 {
            s.window(4.0, STARVING);
        }
        assert_eq!(s.began(), 0, "{pressure:?}");
    }
    // Back up to the plan needs no reading.
    let mut s = Sim::new(2, 2);
    s.t.force_width(1);
    s.settle_in(4.0, STARVING);
    assert_eq!(s.widths, vec![2]);
    // Nor does narrowing.
    let mut s = Sim::new(3, 4);
    s.settle_in(4.0, BLOCKED);
    assert_eq!(s.widths, vec![2]);

    // Healthy at the start, strained during the probe: reverted at once.
    let mut s = Sim::new(2, 4);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    s.pressure = Some(Ok(STRAINED));
    s.tick(0.1, STARVING);
    assert_eq!(s.reverted(), vec![Why::Pressure]);
    assert_eq!(s.t.width, 2);

    // Healthy up to the start, no reading after it: the faster window is not kept.
    let mut s = Sim::new(2, 4);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    s.pressure = None;
    s.window(5.0, STARVING);
    assert_eq!(s.reverted(), vec![Why::Pressure]);

    // Kept past the plan, then the readings fail: relief back to the plan, and no
    // further growth.
    let mut s = Sim::new(2, 3);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    s.windows_until(5.0, STARVING, ends_probe);
    assert_eq!(s.t.width, 3);
    s.pressure = Some(Err("cgroup gone".into()));
    s.tick(0.1, STARVING);
    assert_eq!(s.t.width, 2);
    assert!(s.steps().contains(&Step::Relief { to: 2 }));
    for _ in 0..10 {
        s.window(4.0, STARVING);
    }
    assert_eq!(s.t.width, 2);
}

/// Confirming in the other direction from the last confirmed step backs off, so the
/// pool does not swing; a gain in the same direction does not.
#[test]
fn a_change_of_direction_backs_off() {
    let mut s = Sim::new(2, 3);
    s.pressure = Some(Ok(HEALTHY));
    s.settle_in(4.0, STARVING);
    s.windows_until(5.0, STARVING, ends_probe);
    assert_eq!((s.t.width, s.t.backoff), (3, 0));
    s.windows_until(5.0, BLOCKED, is_probe);
    assert_eq!(s.widths, vec![3, 2]);
    let got = s.windows_until(5.0, BLOCKED, ends_probe);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 2 }));
    assert_eq!(s.t.backoff, 2, "a flip waits");
}

#[test]
fn stop_is_final() {
    let mut s = Sim::new(2, 2);
    s.settle_in(4.0, BLOCKED);
    s.t.stop();
    s.flow(40, 1.0, BLOCKED);
    assert_eq!(s.t.invalidate(s.now), None);
    assert_eq!(s.widths, vec![1], "only the probe before the stop");
    assert_eq!(s.t.state, State::Stopped);
}

// --- wiring -----------------------------------------------------------------------

const FAILED: u64 = 999;
const PANIC: u64 = 666;

fn opts(clock: &Arc<FakeClock>, tune: TuneConfig, probe: ProbeFn) -> LiveOptions<u64> {
    LiveOptions {
        clock: clock.clone(),
        is_useful: Arc::new(|x: &u64| *x != FAILED),
        probe,
        tune,
        limits: Limits::default(),
    }
}

fn no_probe() -> ProbeFn {
    Arc::new(|| Err("none".into()))
}

/// detect (CPU, `planned`) gated by `detect`, then a GPU engine gated by `engine`.
fn defs(detect: &Gate, engine: &Gate, planned: u32) -> Vec<StageDef<u64>> {
    let (d, e) = (detect.clone(), engine.clone());
    vec![
        StageDef {
            key: "detect".into(),
            name: "detect".into(),
            device: "cpu".into(),
            device_bound: false,
            workers: planned,
            capacity: 4,
            run: Arc::new(move |x| {
                d.pass();
                if x == PANIC {
                    panic!("boom");
                }
                x
            }),
        },
        StageDef {
            key: "engine".into(),
            name: "engine".into(),
            device: "gpu:0".into(),
            device_bound: true,
            workers: 1,
            capacity: 4,
            run: Arc::new(move |x| {
                e.pass();
                x
            }),
        },
    ]
}

fn live(
    _clock: &Arc<FakeClock>,
    detect: &Gate,
    engine: &Gate,
    planned: u32,
    ceiling: u32,
    o: LiveOptions<u64>,
) -> Arc<LivePipeline<u64>> {
    LivePipeline::start(
        "lt",
        &defs(detect, engine, planned),
        2,
        None,
        spec(planned, ceiling),
        o,
    )
    .unwrap()
}

/// The tuned stage's denominator is the integral of its active workers: one worker
/// for 9 s, then four for 1 s, is 13 worker-seconds, all busy, 100%; a mark at 8 s
/// leaves 5. Every cut is consistent: busy + blocked + starved = worker-seconds
/// (restores `utilisation_counts_each_width_for_the_time_it_ran`).
#[test]
fn utilisation_counts_each_width_for_the_time_it_ran() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    engine.open();
    let p = live(
        &clock,
        &detect,
        &engine,
        1,
        4,
        opts(&clock, cfg(), no_probe()),
    );
    p.put(1).unwrap();
    detect.wait_entered(1);
    clock.secs(8.0);
    let mark = p.report();
    clock.secs(1.0);
    p.with_tuner(|t, _| ((), t.force_width(4)));
    for i in 2..=4 {
        p.put(i).unwrap();
    }
    detect.wait_entered(4);
    clock.secs(1.0);
    let r = p.report();
    let row = &r.stages[0];
    assert_eq!(row.worker_seconds, Some(13.0));
    assert_eq!(
        (row.busy_seconds, row.utilisation, row.workers),
        (13.0, 1.0, 4)
    );
    assert_eq!(
        row.busy_seconds + row.blocked_seconds + row.starved_seconds,
        13.0
    );
    assert_eq!(r.stages[1].worker_seconds, None, "fixed stages as before");
    let d = r.since(Some(&mark));
    assert_eq!(d.stages[0].worker_seconds, Some(5.0));
    assert_eq!(d.stages[0].utilisation, 1.0);
    detect.open();
    p.shutdown();
}

/// A shrink retires workers as they finish their item: none takes another, the
/// queue keeps what is left for the one admitted worker, and the retirees stop
/// counting; widening wakes parked workers.
#[test]
fn retired_workers_take_nothing_more_and_parked_ones_wake_on_widening() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    engine.open();
    let p = live(
        &clock,
        &detect,
        &engine,
        3,
        3,
        opts(&clock, cfg(), no_probe()),
    );
    for i in 1..=3 {
        p.put(i).unwrap();
    }
    detect.wait_entered(3);
    p.with_tuner(|t, _| ((), t.force_width(1)));
    p.put(4).unwrap();
    p.put(5).unwrap();
    detect.release(3);
    // One worker takes item 4; the other two park; item 5 waits for the one.
    detect.wait_entered(4);
    within(|| p.acct().active() == 1);
    assert_eq!(p.queues[0].report(0.0).depth, 1, "item 5 is still queued");
    assert_eq!(detect.entered(), 4);
    p.with_tuner(|t, _| ((), t.force_width(3)));
    p.put(6).unwrap();
    detect.wait_entered(5);
    within(|| detect.entered() == 6 || p.acct().active() == 3);
    detect.open();
    let mut got: Vec<u64> = (0..6).map(|_| p.take().unwrap()).collect();
    got.sort();
    assert_eq!(got, vec![1, 2, 3, 4, 5, 6]);
    p.shutdown();
}

/// A panic in the tuned stage loses its item: the token reports it at once, from
/// the worker, and the probe is reverted with no other traffic (I5).
#[test]
fn a_panicking_page_reverts_a_probe_without_any_other_traffic() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    detect.open();
    let p = live(
        &clock,
        &detect,
        &engine,
        1,
        2,
        opts(&clock, cfg(), no_probe()),
    );
    p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Up, 1.0)));
    assert_eq!(p.width(), 2);
    p.put(PANIC).unwrap();
    within(|| p.width() == 1);
    p.with_tuner(|t, _| {
        assert!(t.steps.contains(&Step::Reverted {
            to: 1,
            why: Why::Lost
        }));
        assert_eq!(t.outstanding, 0);
        ((), None)
    });
    p.shutdown();
}

/// A pressure sample is taken with no lock held and handed in as data. A
/// cancellation that lands while the router is inside the sampler is processed at
/// once, and the output that follows cannot start a probe from the cancelled
/// window (N4, first schedule). Without the cancellation the same output does.
#[test]
fn a_cancel_during_sampling_cannot_start_a_probe() {
    for cancel in [true, false] {
        let clock = FakeClock::new();
        let (detect, engine, sampler) = (Gate::new(), Gate::new(), Gate::new());
        let _open = (
            OpenOnDrop(detect.clone()),
            OpenOnDrop(engine.clone()),
            OpenOnDrop(sampler.clone()),
        );
        engine.open();
        let s = sampler.clone();
        let probe: ProbeFn = Arc::new(move || {
            s.pass();
            Ok(HEALTHY)
        });
        let tune = TuneConfig {
            min_items: 1,
            min_secs: 1.0,
            ..cfg()
        };
        let p = live(&clock, &detect, &engine, 1, 2, opts(&clock, tune, probe));
        within(|| p.all_waiting());
        p.put(1).unwrap(); // opens a window at t = 0
        p.with_tuner(|t, _| {
            t.force_observing(vec![0.01, 0.01]);
            ((), None)
        });
        p.put(2).unwrap();
        detect.wait_entered(1);
        clock.secs(10.0); // detect busy, the GPU starved
        detect.release(1);
        let router = {
            let p = p.clone();
            std::thread::spawn(move || p.take())
        };
        sampler.wait_entered(1);
        if cancel {
            p.invalidate();
        }
        sampler.release(1);
        assert_eq!(router.join().unwrap(), Some(1));
        let began = p.with_tuner(|t, _| {
            let began = t.steps.iter().any(|s| matches!(s, Step::Began { .. }));
            (began, None)
        });
        assert_eq!(began, !cancel, "cancel = {cancel}");
        assert_eq!(p.width(), if cancel { 1 } else { 2 });
        detect.open();
        p.shutdown();
    }
}

/// A page lost while the router samples for a confirming window reverts the probe
/// first; the healthy sample that follows confirms nothing (N4, second schedule).
/// Without the panic the same window confirms.
#[test]
fn a_panic_during_a_confirming_sample_is_not_lost() {
    for panic in [true, false] {
        let clock = FakeClock::new();
        let (ok, bad, engine, sampler) = (Gate::new(), Gate::new(), Gate::new(), Gate::new());
        let _open = (
            OpenOnDrop(ok.clone()),
            OpenOnDrop(bad.clone()),
            OpenOnDrop(engine.clone()),
            OpenOnDrop(sampler.clone()),
        );
        engine.open();
        let s = sampler.clone();
        let probe: ProbeFn = Arc::new(move || {
            s.pass();
            Ok(HEALTHY)
        });
        let tune = TuneConfig {
            min_items: 1,
            min_secs: 1.0,
            confirm_windows: 1,
            ..cfg()
        };
        let (o, b) = (ok.clone(), bad.clone());
        let mut d = defs(&Gate::new(), &engine, 1);
        d[0].run = Arc::new(move |x| {
            if x == PANIC {
                b.pass();
                panic!("boom");
            }
            o.pass();
            x
        });
        let p =
            LivePipeline::start("lt", &d, 2, None, spec(1, 2), opts(&clock, tune, probe)).unwrap();
        p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Up, 0.01)));
        within(|| p.all_waiting());
        p.put(1).unwrap();
        p.put(PANIC).unwrap();
        ok.wait_entered(1);
        bad.wait_entered(1);
        clock.secs(10.0); // both workers busy
        ok.release(1);
        let router = {
            let p = p.clone();
            std::thread::spawn(move || p.take())
        };
        sampler.wait_entered(1);
        if panic {
            bad.release(1);
            within(|| p.width() == 1);
        }
        sampler.release(1);
        assert_eq!(router.join().unwrap(), Some(1));
        let confirmed = p.with_tuner(|t, _| {
            let c = t.steps.iter().any(|s| matches!(s, Step::Confirmed { .. }));
            (c, None)
        });
        assert_eq!(confirmed, !panic, "panic = {panic}");
        bad.open();
        p.shutdown();
    }
}

/// Shutdown with a probe open and its width change still settling (a retiring
/// worker holding an item) joins every worker, parked ones included, in either
/// order against the change; afterwards nothing changes width (M4).
#[test]
fn shutdown_during_a_probe_joins_every_worker() {
    for shutdown_first in [false, true] {
        let clock = FakeClock::new();
        let (detect, engine) = (Gate::new(), Gate::new());
        let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
        let p = live(
            &clock,
            &detect,
            &engine,
            2,
            3,
            opts(&clock, cfg(), no_probe()),
        );
        p.put(1).unwrap();
        p.put(2).unwrap();
        detect.wait_entered(2);
        let stopper = {
            let p = p.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                p.shutdown();
                tx.send(()).unwrap();
            });
            (h, rx)
        };
        if shutdown_first {
            within(|| p.with_tuner(|t, _| (t.state == State::Stopped, None)));
            let c = p.with_tuner(|t, now| (t.force_probe(now, Dir::Down, 1.0), None));
            assert!(c.is_some(), "the forced step itself");
        } else {
            p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
        }
        detect.open();
        engine.open();
        stopper
            .1
            .recv_timeout(crate::testkit::WATCHDOG)
            .expect("shutdown joined every worker");
        stopper.0.join().unwrap();
        assert!(p.put(3).is_err());
        p.invalidate();
        assert_eq!(p.acct().active(), 0, "every worker gone");
    }
}

/// Probe windows wait for the backlog in a real queue: with the GPU held and its
/// input queue full of items admitted at the old width, no window opens until the
/// last of them is out (I4, through the real queues).
#[test]
fn a_probe_waits_out_a_full_gpu_queue() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    detect.open();
    let p = live(
        &clock,
        &detect,
        &engine,
        2,
        2,
        opts(&clock, cfg(), no_probe()),
    );
    let feeder = {
        let p = p.clone();
        std::thread::spawn(move || {
            for i in 1..=8 {
                p.put(i).unwrap();
            }
        })
    };
    // engine holds 1, its queue 4, detect's two workers 1 each (blocked), and the
    // last one waits in detect's input queue: all eight are admitted.
    feeder.join().unwrap();
    engine.wait_entered(1);
    within(|| p.queues[1].report(0.0).depth == 4);
    p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
    let old = p.with_tuner(|t, _| (t.old_outstanding, None));
    assert_eq!(old, 8, "everything admitted before the change");
    let mut taken = Vec::new();
    for n in 1..=8u64 {
        if n == 4 {
            // The five old pages left all sit past detect (the engine holds its
            // fourth, its queue the other four): one page admitted now at the new
            // width is behind every one of them.
            engine.wait_entered(4);
            within(|| p.queues[1].report(0.0).depth == 4 && p.queues[0].report(0.0).depth == 0);
            p.put(9).unwrap();
        }
        engine.release(1);
        taken.push(p.take().unwrap());
        let (open, old) = p.with_tuner(|t, _| ((t.window_open(), t.old_outstanding), None));
        assert_eq!(old, 8 - n);
        assert_eq!(
            open,
            n == 8,
            "the window opens when the last old page is out"
        );
    }
    engine.release(1);
    taken.push(p.take().unwrap());
    assert_eq!(taken[8], 9);
    taken.sort_unstable();
    assert_eq!(taken, (1..=9).collect::<Vec<_>>());
    p.shutdown();
}
