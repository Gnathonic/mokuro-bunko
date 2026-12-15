//! Tests of the live width: the tuner's transitions driven through its events with a
//! simulated clock (no threads), then the wiring through a real [`LivePipeline`]
//! with a fake clock and a hook or gate at each race point.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::testkit::{FakeClock, Gate, OpenOnDrop, bounded, within};
#[cfg(target_os = "linux")]
use crate::testkit::{quiet, spawns};

fn cfg() -> TuneConfig {
    TuneConfig {
        min_items: 8,
        min_secs: 2.0,
        min_settle_secs: 2.0,
        ..TuneConfig::default()
    }
}

fn spec(planned: u32) -> LiveSpec {
    LiveSpec {
        stage: 0,
        floor: 1,
        planned,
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

/// The tuner driven by hand: a pipeline holding `flight` items, a clock, and
/// counters that grow with the current width. With `auto` set, workers follow every
/// width at once (each reporting itself active or parked, as real workers do);
/// without it a test moves them.
struct Sim {
    t: Tuner,
    now: Duration,
    obs: Obs,
    flight: VecDeque<u64>,
    widths: Vec<u32>,
    auto: bool,
}

const IN_FLIGHT: u64 = 4;

impl Sim {
    fn new(planned: u32) -> Sim {
        Sim::with(cfg(), planned)
    }

    fn with(cfg: TuneConfig, planned: u32) -> Sim {
        let mut s = Sim {
            t: Tuner::new(cfg, spec(planned), IN_FLIGHT),
            now: Duration::ZERO,
            obs: Obs {
                down_workers: 1,
                ..Obs::default()
            },
            flight: VecDeque::new(),
            widths: Vec::new(),
            auto: true,
        };
        s.sync_workers();
        s
    }

    /// One worker reports itself active (`true`) or parked.
    fn worker(&mut self, active: bool) {
        let o = (self.now, self.obs);
        let c = if active {
            self.t.worker_active(self.now, &mut || o)
        } else {
            self.t.worker_parked(self.now, &mut || o)
        };
        self.note(c);
    }

    fn sync_workers(&mut self) {
        while self.auto && self.t.active != self.t.width {
            let up = self.t.active < self.t.width;
            self.worker(up);
        }
    }

    fn note(&mut self, change: Option<u32>) {
        if let Some(w) = change {
            assert!((1..=self.t.spec.planned).contains(&w), "published {w}");
            self.widths.push(w);
        }
        self.sync_workers();
    }

    fn force_width(&mut self, to: u32) {
        let c = self.t.force_width(to);
        self.note(c);
    }

    fn tick(&mut self, dt: f64, sh: Shares) {
        self.now += Duration::from_secs_f64(dt);
        let ws = f64::from(self.t.active) * dt;
        self.obs.worker_seconds += ws;
        self.obs.busy += sh.busy * ws;
        self.obs.blocked += sh.blocked * ws;
        self.obs.starved += (1.0 - sh.busy - sh.blocked) * ws;
        self.obs.down_starved += sh.down * dt;
    }

    fn admit(&mut self) {
        let o = (self.now, self.obs);
        let (seq, c) = self.t.admit(self.now, &mut || o);
        self.flight.push_back(seq);
        self.note(c);
    }

    fn out_seq(&mut self, seq: u64, useful: bool) {
        let o = (self.now, self.obs);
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
            let got: Vec<Step> = self.t.steps[before..]
                .iter()
                .filter(|s| !matches!(s, Step::Settled { .. }))
                .cloned()
                .collect();
            if !got.is_empty() {
                return got;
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
    let mut s = Sim::new(2);
    s.tick(10.0, STARVING);
    assert!(!s.t.window_open(), "nothing admitted, nothing measured");
    s.fill();
    assert!(s.t.window_open());
    s.flow(7, 4.0, STARVING);
    assert_eq!(s.t.state, State::Warmup, "7 of 8 items");
    s.flow(1, 4.0, STARVING);
    assert_eq!(s.t.state, State::Observing);
}

/// The width never leaves `floor..=planned`, whatever the events: a starving GPU at
/// the plan never starts a probe up, a forced width past either end is clamped, and
/// a random mix of flow, failures, losses, cancellations, stalls, deadlines and
/// worker moves never publishes a width outside the range (R1, I6: growth past the
/// plan is not a capability any more, so no reading can authorise it).
#[test]
fn no_event_takes_the_width_past_the_plan_or_below_the_floor() {
    let mut s = Sim::new(3);
    s.settle_in(4.0, STARVING);
    for _ in 0..20 {
        s.window(8.0, STARVING);
    }
    assert_eq!(s.began(), 0, "nothing above the plan to probe");
    assert_eq!(s.t.width, 3);
    s.force_width(9);
    assert_eq!(s.t.width, 3, "clamped to the plan");
    s.force_width(0);
    assert_eq!(s.t.width, 1, "clamped to the floor");

    // A small deterministic generator (no dependency, same sequence every run).
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for planned in 2..=4 {
        let mut s = Sim::new(planned);
        s.fill();
        let mut sh = BLOCKED;
        for _ in 0..20_000 {
            if next(150) == 0 {
                sh = [STARVING, BLOCKED, INPUT_STARVED][next(3) as usize];
            }
            match next(100) {
                0 => {
                    let c = s.t.invalidate(s.now);
                    s.note(c);
                }
                1 if !s.flight.is_empty() => s.out(false),
                2 if !s.flight.is_empty() => {
                    let seq = s.flight.pop_front().unwrap();
                    let c = s.t.lost(s.now, seq);
                    s.note(c);
                }
                3 => s.tick(5.0 + next(60) as f64, sh),
                4 if s.flight.len() < 12 => s.admit(),
                _ => {
                    s.tick(1.0 / (1 + next(8)) as f64, sh);
                    if s.flight.is_empty() {
                        s.admit();
                    }
                    s.out(true);
                    s.admit();
                }
            }
            assert!(
                (1..=planned).contains(&s.t.width),
                "width {} outside 1..={planned}",
                s.t.width
            );
        }
        assert!(
            s.widths.iter().all(|w| (1..=planned).contains(w)),
            "{:?}",
            s.widths
        );
        assert!(s.began() > 0, "the run exercised probes");
    }
}

/// A narrowed feeder whose GPU starves gets its worker back, up to the plan, after
/// two windows each at least 3% faster.
#[test]
fn a_starving_gpu_gets_a_worker_back_up_to_the_plan() {
    let mut s = Sim::new(3);
    s.force_width(2);
    s.settle_in(4.0, STARVING);
    assert_eq!(s.widths, vec![2, 3], "probe back up to the plan");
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
/// rate stays within 2% of the baseline.
#[test]
fn a_blocked_feeder_gives_a_worker_back_within_two_percent() {
    let mut s = Sim::new(3);
    s.settle_in(4.0, BLOCKED);
    assert_eq!(s.widths, vec![2]);
    let got = s.windows_until(4.0, BLOCKED, ends_probe);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 2 }));
}

/// The acceptance bounds are inclusive and exact: 1.03 and 0.98 of the baseline keep
/// the step, anything under does not; and windows are judged by that predicate.
#[test]
fn acceptance_bounds_are_exact() {
    let s = Sim::new(2);
    assert!(s.t.keeps(Dir::Up, 1.03, 1.0));
    assert!(!s.t.keeps(Dir::Up, 1.0299999, 1.0));
    assert!(s.t.keeps(Dir::Down, 0.98, 1.0));
    assert!(!s.t.keeps(Dir::Down, 0.9799999, 1.0));
    // Through windows: 8 items in 2 s against a 4.0 baseline.
    for (sh, start, rate, kept) in [
        (STARVING, 1, 5.0, true),
        (STARVING, 1, 4.0, false),
        (BLOCKED, 2, 4.0, true),
        (BLOCKED, 2, 3.2, false),
    ] {
        let mut s = Sim::new(2);
        s.force_width(start);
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
    let mut s = Sim::new(2);
    s.force_width(1);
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
    let mut s = Sim::new(2);
    s.force_width(1);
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

/// After a change no window opens until every item admitted before the workers
/// settled has left, however deep the old backlog: those outputs are never
/// measured (I4).
#[test]
fn the_old_backlog_leaves_before_anything_is_measured() {
    let mut s = Sim::new(2);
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

/// R4: a window opens only once the workers the width asks for are actually
/// running. A woken worker that has not started (held before it reports active)
/// keeps every window shut however much work flows and however fast; when it
/// starts, everything admitted until then is old. In the other direction a
/// retiring worker that has not parked keeps windows shut too. The deadline runs
/// through both waits.
#[test]
fn a_window_waits_for_the_requested_workers() {
    // Up: back to the plan, the extra worker slow to start.
    let mut s = Sim::new(2);
    s.force_width(1);
    s.auto = false;
    s.settle_in(4.0, STARVING);
    assert_eq!(
        (s.t.width, s.t.active),
        (2, 1),
        "asked for two, one running"
    );
    for _ in 0..40 {
        s.tick(0.1, STARVING);
        s.out(true);
        s.admit();
        assert!(
            !s.t.window_open(),
            "one worker is not the width being probed"
        );
    }
    assert!(!s.steps().iter().any(|x| matches!(x, Step::Passed { .. })));
    s.worker(true);
    assert!(s.t.settled);
    assert_eq!(s.t.old_outstanding, IN_FLIGHT, "admitted before it started");
    for _ in 0..IN_FLIGHT {
        assert!(!s.t.window_open());
        s.tick(0.1, STARVING);
        s.out(true);
        s.admit();
    }
    assert!(s.t.window_open(), "measured from the start of both workers");
    s.auto = true;
    let got = s.windows_until(5.0, STARVING, ends_probe);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 2 }));

    // Never started: reverted at the deadline, with nothing measured.
    let mut s = Sim::new(2);
    s.force_width(1);
    s.auto = false;
    s.settle_in(4.0, STARVING);
    let State::Probing(p) = s.t.state.clone() else {
        panic!("{:?}", s.t.state)
    };
    while s.now < p.deadline {
        assert!(!s.t.window_open());
        s.tick(0.1, STARVING);
        s.out(true);
        s.admit();
    }
    assert_eq!(s.reverted(), vec![Why::Deadline]);
    assert_eq!(s.t.width, 1);

    // Down: the retiring worker still counts until it parks.
    let mut s = Sim::new(2);
    s.auto = false;
    s.settle_in(4.0, BLOCKED);
    assert_eq!((s.t.width, s.t.active), (1, 2));
    for _ in 0..40 {
        s.tick(0.1, BLOCKED);
        s.out(true);
        s.admit();
        assert!(!s.t.window_open());
    }
    s.worker(false);
    assert!(s.t.settled);
}

/// A change undone before any worker moved settles at once: the workers it asks
/// for are the ones already running.
#[test]
fn a_change_undone_before_any_worker_moved_is_settled() {
    let mut s = Sim::new(2);
    s.auto = false;
    s.settle_in(4.0, BLOCKED);
    assert_eq!((s.t.width, s.t.active, s.t.settled), (1, 2, false));
    let c = s.t.invalidate(s.now);
    s.note(c);
    assert_eq!(s.widths, vec![1, 2]);
    assert!(s.t.settled, "two asked for, two running");
}

/// A probe whose old work never clears (one old item held while others flow) ends
/// at its deadline, and with no outputs at all an admission after the deadline
/// reverts before its item is queued (N3).
#[test]
fn an_old_item_held_forever_cannot_keep_an_unconfirmed_width() {
    let mut s = Sim::new(2);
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

    let mut s = Sim::new(2);
    s.settle_in(4.0, BLOCKED);
    let State::Probing(p) = s.t.state.clone() else {
        panic!()
    };
    s.now = p.deadline;
    s.admit();
    assert_eq!(s.widths, vec![1, 2], "reverted by the admission itself");
}

/// Every discontinuity ends a probe and restarts warm-up: a failed or cancelled
/// output, a lost item, a cancellation, the pipeline draining, a stall (I5).
/// Outside a probe it drops the window and the baseline.
#[test]
fn every_discontinuity_reverts_a_probe() {
    type Hit = fn(&mut Sim);
    let cases: [(Why, Hit); 5] = [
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
        (Why::Stalled, |s| {
            let gap = s.t.gap_limit() + 0.5;
            s.tick(gap, BLOCKED);
            s.admit();
        }),
    ];
    for (why, hit) in cases {
        let mut s = Sim::new(2);
        s.settle_in(4.0, BLOCKED);
        hit(&mut s);
        assert_eq!(s.widths, vec![1, 2], "{why:?}");
        assert_eq!(s.reverted(), vec![why]);
        assert_eq!(s.t.state, State::Warmup);
        assert_eq!(s.t.backoff, 2, "a discontinuity backs off too");

        let mut s = Sim::new(2);
        s.fill();
        s.window(4.0, BLOCKED);
        s.window(4.0, BLOCKED);
        assert_eq!(s.t.state, State::Observing);
        hit(&mut s);
        assert_eq!(s.t.state, State::Warmup, "{why:?}");
        assert!(s.widths.is_empty());
    }
}

/// I5: a pause with work inside is a stall, measured against the pipeline's own
/// pace. Fast pages: a 5 s pause with one page out ends the probe at the next
/// event, an admission included, long before the deadline; a pause just under the
/// limit does not. Slow pages (8 s each): only the first two gaps, before any pace
/// is known, count as stalls; after that the tuner measures, and a pause of four
/// mean gaps is a stall again.
#[test]
fn a_stall_is_judged_against_the_pipelines_own_pace() {
    let mut s = Sim::new(2);
    s.settle_in(4.0, BLOCKED);
    let State::Probing(p) = s.t.state.clone() else {
        panic!()
    };
    assert_eq!(s.t.gap_limit(), 4.0);
    s.tick(3.9, BLOCKED);
    s.admit();
    assert!(s.reverted().is_empty(), "under the limit");
    s.tick(5.0, BLOCKED);
    assert!(s.now < p.deadline);
    s.admit();
    assert_eq!(s.reverted(), vec![Why::Stalled]);

    let mut s = Sim::new(2);
    s.fill();
    s.flow(60, 0.125, BLOCKED);
    let stalls = s
        .steps()
        .iter()
        .filter(|x| matches!(x, Step::Discarded(Why::Stalled)))
        .count();
    assert_eq!(stalls, 2, "{:?}", s.steps());
    assert_eq!(s.t.gap_limit(), 32.0);
    assert!(s.began() > 0, "a slow host still tunes");
    let before = s.steps().len();
    s.tick(33.0, BLOCKED);
    s.out(true);
    assert!(
        s.steps()[before..].iter().any(|x| matches!(
            x,
            Step::Discarded(Why::Stalled)
                | Step::Reverted {
                    why: Why::Stalled,
                    ..
                }
        )),
        "{:?}",
        &s.steps()[before..]
    );
}

/// The last item leaving and the next arriving are ordered by the tuner's lock, so
/// a refill can never hide a drain: in either order the outcome is exact (N5; the
/// physical order is tested through the real queues below).
#[test]
fn a_drain_is_seen_in_either_order_against_a_refill() {
    let mut s = Sim::new(2);
    s.settle_in(4.0, BLOCKED);
    while s.flight.len() > 1 {
        let seq = s.flight.pop_back().unwrap();
        s.out_seq(seq, true);
    }
    s.out(true);
    s.admit();
    assert_eq!(s.reverted(), vec![Why::Drained], "emptied, then refilled");

    let mut s = Sim::new(2);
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
    let mut s = Sim::new(2);
    s.fill();
    s.window(4.0, BLOCKED);
    for _ in 0..5 {
        assert_eq!(
            s.window(4.0, INPUT_STARVED),
            vec![Step::Discarded(Why::InputStarved)]
        );
    }
    assert_eq!(s.began(), 0);

    let mut s = Sim::new(2);
    s.settle_in(4.0, BLOCKED);
    s.window(4.0, INPUT_STARVED);
    assert_eq!(s.reverted(), vec![Why::InputStarved]);
}

/// Confirming in the other direction from the last confirmed step backs off, so the
/// pool does not swing; a gain in the same direction does not.
#[test]
fn a_change_of_direction_backs_off() {
    let mut s = Sim::new(3);
    s.force_width(2);
    s.settle_in(4.0, STARVING);
    s.windows_until(5.0, STARVING, ends_probe);
    assert_eq!((s.t.width, s.t.backoff), (3, 0));
    s.windows_until(5.0, BLOCKED, is_probe);
    assert_eq!(s.widths, vec![2, 3, 2]);
    let got = s.windows_until(5.0, BLOCKED, ends_probe);
    assert_eq!(got.last(), Some(&Step::Confirmed { width: 2 }));
    assert_eq!(s.t.backoff, 2, "a flip waits");
}

#[test]
fn stop_is_final() {
    let mut s = Sim::new(2);
    s.settle_in(4.0, BLOCKED);
    s.t.stop();
    s.flow(40, 1.0, BLOCKED);
    assert_eq!(s.t.invalidate(s.now), None);
    s.worker(false);
    s.worker(true);
    assert_eq!(s.widths, vec![1], "only the probe before the stop");
    assert_eq!(s.t.state, State::Stopped);
}

// --- wiring -----------------------------------------------------------------------

const PANIC: u64 = 666;

fn opts(clock: &Arc<FakeClock>, tune: TuneConfig) -> LiveOptions<u64> {
    LiveOptions {
        clock: clock.clone(),
        is_useful: Arc::new(|_: &u64| true),
        tune,
    }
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

fn live(detect: &Gate, engine: &Gate, planned: u32, o: LiveOptions<u64>) -> Arc<LivePipeline<u64>> {
    let p = LivePipeline::start(
        "lt",
        &defs(detect, engine, planned),
        2,
        None,
        spec(planned),
        o,
    )
    .unwrap();
    // Every worker has started: tests begin from a settled pipeline.
    within(|| settled(&p));
    p
}

fn settled(p: &LivePipeline<u64>) -> bool {
    p.with_tuner(|t, _| (t.settled, None))
}

fn steps(p: &LivePipeline<u64>) -> Vec<Step> {
    p.with_tuner(|t, _| (t.steps.clone(), None))
}

/// A blocking take, failing the test after the watchdog instead of hanging it.
fn take(p: &Arc<LivePipeline<u64>>) -> Option<u64> {
    let p = p.clone();
    bounded("a take", move || p.take())
}

/// The tuned stage's denominator is the integral of its active workers: one worker
/// for 9 s, then four for 1 s, is 13 worker-seconds, all busy, 100%; a mark at 8 s
/// leaves 5. Every cut is consistent: busy + blocked + starved = worker-seconds.
#[test]
fn utilisation_counts_each_width_for_the_time_it_ran() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    engine.open();
    let p = live(&detect, &engine, 4, opts(&clock, cfg()));
    p.with_tuner(|t, _| ((), t.force_width(1)));
    within(|| settled(&p) && p.acct().active() == 1);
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

/// I2: a live report is one cut. A reporter held inside its cut (every lock taken,
/// the clock not yet read) while the clock moves 10 s and the engine finishes a
/// 10 s page: the page is either wholly in the report or wholly out, and every row
/// is within its own elapsed time (no 125% engine, no queue deeper than it holds).
#[test]
fn a_live_report_is_one_cut() {
    let clock = FakeClock::new();
    let (detect, engine, cut) = (Gate::new(), Gate::new(), Gate::new());
    let _open = (
        OpenOnDrop(detect.clone()),
        OpenOnDrop(engine.clone()),
        OpenOnDrop(cut.clone()),
    );
    detect.open();
    let p = live(&detect, &engine, 2, opts(&clock, cfg()));
    p.put(1).unwrap();
    engine.wait_entered(1);
    clock.secs(8.0);
    let c = cut.clone();
    *p.in_cut.lock() = Some(Arc::new(move || c.pass()));
    let reporter = {
        let p = p.clone();
        std::thread::spawn(move || p.report())
    };
    cut.wait_entered(1);
    clock.secs(2.0);
    engine.release(1);
    let taker = {
        let p = p.clone();
        std::thread::spawn(move || p.take())
    };
    cut.release(1);
    let r = bounded("the report", move || reporter.join().unwrap());
    assert_eq!(r.elapsed_seconds, 10.0);
    for s in &r.stages {
        let pool = s
            .worker_seconds
            .unwrap_or(f64::from(s.workers) * r.elapsed_seconds);
        assert!(s.busy_seconds <= pool, "{s:?} in {}", r.elapsed_seconds);
        assert!(s.utilisation <= 1.0, "{s:?}");
    }
    let engine_row = &r.stages[1];
    assert!(
        (engine_row.items, engine_row.busy_seconds) == (0, 0.0)
            || (engine_row.items, engine_row.busy_seconds) == (1, 10.0),
        "{engine_row:?}"
    );
    for q in &r.queues {
        assert!(q.mean_depth <= f64::from(q.capacity), "{q:?}");
    }
    assert_eq!(bounded("the take", move || taker.join().unwrap()), Some(1));
    *p.in_cut.lock() = None;
    p.shutdown();
}

/// A shrink retires workers as they finish their item: none takes another, the
/// queue keeps what is left for the one admitted worker, and the retirees stop
/// counting; widening back to the plan wakes parked workers.
#[test]
fn retired_workers_take_nothing_more_and_parked_ones_wake_on_widening() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    engine.open();
    let p = live(&detect, &engine, 3, opts(&clock, cfg()));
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
    let mut got: Vec<u64> = (0..6).map(|_| take(&p).unwrap()).collect();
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
    let p = live(&detect, &engine, 2, opts(&clock, cfg()));
    p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
    assert_eq!(p.width(), 1);
    p.put(PANIC).unwrap();
    within(|| p.width() == 2);
    p.with_tuner(|t, _| {
        assert!(t.steps.contains(&Step::Reverted {
            to: 2,
            why: Why::Lost
        }));
        assert_eq!(t.outstanding, 0);
        ((), None)
    });
    p.shutdown();
}

/// R3, first schedule: the last page leaves the last queue and, before the tuner
/// hears of it (the router held at that instant), a feeder admits the next page.
/// The admission waits for the output (both are counted under the last queue's
/// lock), so the tuner sees the pipeline empty and reverts the probe. Without that
/// order the admission lands first and the drain is never seen.
#[cfg(target_os = "linux")]
#[test]
fn a_refill_cannot_hide_the_drain_before_it() {
    let clock = FakeClock::new();
    let (detect, engine, out) = (Gate::new(), Gate::new(), Gate::new());
    let _open = (
        OpenOnDrop(detect.clone()),
        OpenOnDrop(engine.clone()),
        OpenOnDrop(out.clone()),
    );
    detect.open();
    engine.open();
    let p = live(&detect, &engine, 2, opts(&clock, cfg()));
    p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
    within(|| settled(&p));
    p.put(1).unwrap();
    let o = out.clone();
    *p.at_output.lock() = Some(Arc::new(move || o.pass()));
    let router = {
        let p = p.clone();
        std::thread::Builder::new()
            .name("r3d-take".into())
            .spawn(move || p.take())
            .unwrap()
    };
    out.wait_entered(1); // page 1 is out of the pipeline; the tuner has not heard
    let feeder = {
        let p = p.clone();
        std::thread::Builder::new()
            .name("r3d-put".into())
            .spawn(move || p.put(2))
            .unwrap()
    };
    // The feeder has either finished its admission or is blocked waiting to make it.
    within(|| feeder.is_finished() || quiet("r3d-put", 1));
    out.open();
    assert_eq!(
        bounded("the router", move || router.join().unwrap()),
        Some(1)
    );
    assert!(bounded("the feeder", move || feeder.join().unwrap()).is_ok());
    let s = steps(&p);
    assert!(
        s.contains(&Step::Reverted {
            to: 2,
            why: Why::Drained
        }),
        "{s:?}"
    );
    *p.at_output.lock() = None;
    p.shutdown();
}

/// R3, second schedule: the page that would confirm a probe leaves the last queue,
/// and its volume is cancelled before the tuner hears of it. The tuner judges the
/// page at the instant it counts it, so the cancellation is seen: the probe
/// reverts instead of confirming. Without the cancellation the same page confirms.
#[test]
fn a_cancellation_before_the_output_is_counted_cannot_confirm() {
    for cancel in [true, false] {
        let clock = FakeClock::new();
        let (detect, engine, out) = (Gate::new(), Gate::new(), Gate::new());
        let _open = (
            OpenOnDrop(detect.clone()),
            OpenOnDrop(engine.clone()),
            OpenOnDrop(out.clone()),
        );
        engine.open();
        let cancelled = Arc::new(AtomicBool::new(false));
        let tune = TuneConfig {
            min_items: 1,
            min_secs: 1.0,
            confirm_windows: 1,
            // The page takes 10 s: not a stall here.
            max_gap_secs: 60.0,
            ..cfg()
        };
        let c = cancelled.clone();
        let o = LiveOptions {
            clock: clock.clone(),
            is_useful: Arc::new(move |_: &u64| !c.load(Ordering::SeqCst)),
            tune,
        };
        let p = live(&detect, &engine, 2, o);
        p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 0.01)));
        within(|| settled(&p) && p.all_waiting());
        p.put(1).unwrap(); // opens the probe's window at t = 0
        p.put(2).unwrap();
        detect.wait_entered(1);
        detect.release(1); // page 1 goes on; page 2 keeps detect busy
        detect.wait_entered(2);
        within(|| p.queues[2].report(0.0).depth == 1);
        clock.secs(10.0);
        let g = out.clone();
        *p.at_output.lock() = Some(Arc::new(move || g.pass()));
        let router = {
            let p = p.clone();
            std::thread::spawn(move || p.take())
        };
        out.wait_entered(1);
        if cancel {
            cancelled.store(true, Ordering::SeqCst);
        }
        out.open();
        assert_eq!(
            bounded("the router", move || router.join().unwrap()),
            Some(1)
        );
        let s = steps(&p);
        let confirmed = s.iter().any(|x| matches!(x, Step::Confirmed { .. }));
        assert_eq!(confirmed, !cancel, "cancel = {cancel}: {s:?}");
        if cancel {
            assert!(s.contains(&Step::Reverted {
                to: 2,
                why: Why::Failed
            }));
        }
        assert_eq!(p.width(), if cancel { 2 } else { 1 });
        *p.at_output.lock() = None;
        detect.open();
        p.shutdown();
    }
}

/// R4 through the real workers: a worker woken by a width back up to the plan and
/// held before it starts keeps every window shut while pages flow through the
/// other; once it starts, the tuner settles. The same for a retiring worker held
/// before it parks.
#[test]
fn a_held_worker_keeps_windows_shut_in_either_direction() {
    for up in [true, false] {
        let clock = FakeClock::new();
        let (detect, engine, hold) = (Gate::new(), Gate::new(), Gate::new());
        let _open = (
            OpenOnDrop(detect.clone()),
            OpenOnDrop(engine.clone()),
            OpenOnDrop(hold.clone()),
        );
        detect.open();
        engine.open();
        let tune = TuneConfig {
            min_items: 1,
            min_secs: 0.5,
            ..cfg()
        };
        let p = live(&detect, &engine, 2, opts(&clock, tune));
        if up {
            p.with_tuner(|t, _| ((), t.force_width(1)));
            within(|| settled(&p));
        }
        within(|| p.all_waiting());
        let h = hold.clone();
        let hook: Arc<dyn Fn(u32) + Send + Sync> = Arc::new(move |_| h.pass());
        if up {
            *p.hooks().before_active.lock() = Some(hook);
            p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Up, 0.01)));
        } else {
            *p.hooks().before_parked.lock() = Some(hook);
            p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 0.01)));
        }
        hold.wait_entered(1);
        // One page always inside (an empty pipeline is a discontinuity of its own).
        p.put(1).unwrap();
        for i in 1..=10 {
            p.put(i + 1).unwrap();
            clock.secs(1.0);
            assert_eq!(take(&p), Some(i));
            let (open, settled) = p.with_tuner(|t, _| ((t.window_open(), t.settled), None));
            assert!(!open && !settled, "up = {up}: page {i} measured");
        }
        let s = steps(&p);
        assert!(matches!(
            p.with_tuner(|t, _| (t.state.clone(), None)),
            State::Probing(_)
        ));
        assert!(!s.iter().any(|x| matches!(x, Step::Passed { .. })), "{s:?}");
        hold.open();
        within(|| settled(&p));
        // Page 11 was admitted before the worker moved: old, never measured.
        p.put(12).unwrap();
        assert!(!p.with_tuner(|t, _| (t.window_open(), None)), "up = {up}");
        assert_eq!(take(&p), Some(11));
        assert!(p.with_tuner(|t, _| (t.window_open(), None)), "up = {up}");
        assert_eq!(take(&p), Some(12));
        *p.hooks().before_active.lock() = None;
        *p.hooks().before_parked.lock() = None;
        p.shutdown();
    }
}

/// R5: a live start that cannot start one of its threads stops and joins the ones
/// it did start before the error comes back, wherever the failure falls; a session
/// then falls back to the fixed pipeline and says so (`StartFailed`). Dropping the
/// last handle of a live pipeline joins every worker, parked ones included.
#[cfg(target_os = "linux")]
#[test]
fn every_live_worker_is_joined_on_a_failed_start_and_on_drop() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    detect.open();
    engine.open();
    // Three threads: two detect workers, one engine.
    for fail_at in 0..3 {
        let threads = Arc::new(spawns::Threads::default());
        let (t, d, e, c) = (
            threads.clone(),
            detect.clone(),
            engine.clone(),
            clock.clone(),
        );
        let started = spawns::joins("r5-live", &threads, fail_at, move || {
            spawns::track_into(t, Some(fail_at), || {
                LivePipeline::start("lt", &defs(&d, &e, 2), 2, None, spec(2), opts(&c, cfg()))
                    .map(|_| ())
            })
        });
        assert!(started.is_err(), "{fail_at}");
        assert_eq!(threads.started(), fail_at);
        assert_eq!(threads.running(), 0, "joined before the error ({fail_at})");
    }

    let threads = Arc::new(spawns::Threads::default());
    let (t, d, e, c) = (
        threads.clone(),
        detect.clone(),
        engine.clone(),
        clock.clone(),
    );
    // The live start's one worker is joined before the fixed pipeline starts.
    let (p, mode) = spawns::joins("r5-back", &threads, 1, move || {
        spawns::track_into(t, Some(1), || {
            StagePipeline::start(
                "lt",
                defs(&d, &e, 2),
                2,
                None,
                WidthMode::Live(spec(2)),
                opts(&c, cfg()),
            )
            .unwrap()
        })
    });
    assert!(!p.is_live());
    assert_eq!(mode, WidthMode::Fixed(FixedReason::StartFailed));
    assert_eq!(
        threads.started(),
        1 + 3,
        "one live worker, then the fixed three"
    );
    assert_eq!(threads.running(), 3, "the live one was joined");
    p.put(5).unwrap();
    assert_eq!(p.take(), Some(5));
    spawns::joins("r5-fdrop", &threads, 3, move || drop(p));
    assert_eq!(threads.running(), 0, "the fixed pipeline's drop joins");

    let (p, threads) = spawns::track(None, || live(&detect, &engine, 3, opts(&clock, cfg())));
    p.with_tuner(|t, _| ((), t.force_width(1)));
    within(|| p.acct().active() == 1);
    assert_eq!(threads.running(), 4);
    spawns::joins("r5-ldrop", &threads, 4, move || drop(p));
    assert_eq!(
        threads.running(),
        0,
        "drop joins parked and working threads"
    );
}

/// M4: shutdown against a width change, both orders forced. Probe first: the
/// change is published before shutdown starts, a retiring worker still holds its
/// page. Stop first: shutdown has stopped the tuner (it waits to join a worker
/// holding a page) before real events arrive: an admission, a cancellation, a lost
/// page and the worker's own exit. Either way the width never changes after the
/// stop, and shutdown returns only after every thread the pipeline started has
/// exited.
#[cfg(target_os = "linux")]
#[test]
fn shutdown_against_a_width_change_in_either_order() {
    for probe_first in [true, false] {
        let clock = FakeClock::new();
        let (detect, engine) = (Gate::new(), Gate::new());
        let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
        let (p, threads) = spawns::track(None, || live(&detect, &engine, 2, opts(&clock, cfg())));
        p.put(1).unwrap();
        p.put(2).unwrap();
        detect.wait_entered(2); // both workers hold a page
        if probe_first {
            p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
            assert_eq!(p.width(), 1);
        }
        threads.hold_exits();
        let stopper = {
            let p = p.clone();
            std::thread::Builder::new()
                .name("m4-stop".into())
                .spawn(move || p.shutdown())
                .unwrap()
        };
        // The stopper is asleep in its join (a worker holds a page): the tuner is
        // stopped and every queue closed.
        within(|| quiet("m4-stop", 1));
        assert!(p.with_tuner(|t, _| (t.state == State::Stopped, None)));
        let width = p.width();
        let before = steps(&p);
        // Real events after the stop.
        assert_eq!(p.put(3), Err(3), "closed: the page comes back");
        p.invalidate();
        detect.open(); // the workers finish; their pages are refused downstream
        engine.open();
        // Every thread is at its exit and held there: shutdown is still joining.
        within(|| threads.held() == 3);
        within(|| stopper.is_finished() || quiet("m4-stop", 1));
        assert!(
            !stopper.is_finished(),
            "shutdown returned before its threads exited"
        );
        threads.release();
        bounded("shutdown", move || stopper.join().unwrap());
        assert_eq!(p.width(), width, "probe_first = {probe_first}");
        assert_eq!(steps(&p), before, "nothing decided after the stop");
        assert_eq!(threads.running(), 0, "every thread exited");
        assert_eq!(threads.started(), 3);
        assert_eq!(p.with_tuner(|t, _| (t.active, None)), 0);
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
    let p = live(&detect, &engine, 2, opts(&clock, cfg()));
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
    bounded("the feeder", move || feeder.join().unwrap());
    engine.wait_entered(1);
    within(|| p.queues[1].report(0.0).depth == 4);
    p.with_tuner(|t, now| ((), t.force_probe(now, Dir::Down, 1.0)));
    let old = p.with_tuner(|t, _| (t.old_outstanding, None));
    assert_eq!(old, 8, "everything admitted before the change");
    let mut taken = Vec::new();
    for n in 1..=8u64 {
        if n == 4 {
            // The five old pages left all sit past detect (the engine holds its
            // fourth, its queue the other four), and the retired worker has parked:
            // one page admitted now at the new width is behind every one of them.
            engine.wait_entered(4);
            within(|| {
                p.queues[1].report(0.0).depth == 4
                    && p.queues[0].report(0.0).depth == 0
                    && settled(&p)
            });
            p.put(9).unwrap();
        }
        engine.release(1);
        taken.push(take(&p).unwrap());
        let (open, old) = p.with_tuner(|t, _| ((t.window_open(), t.old_outstanding), None));
        assert_eq!(old, 8 - n);
        assert_eq!(
            open,
            n == 8,
            "the window opens when the last old page is out"
        );
    }
    engine.release(1);
    taken.push(take(&p).unwrap());
    assert_eq!(taken[8], 9);
    taken.sort_unstable();
    assert_eq!(taken, (1..=9).collect::<Vec<_>>());
    p.shutdown();
}

/// Every width passes one gate, and that gate keeps it within the plan: a width
/// asked for past the plan or below the floor is published clamped (R1, I6, N6).
#[test]
fn the_publication_gate_clamps_to_the_plan() {
    let clock = FakeClock::new();
    let (detect, engine) = (Gate::new(), Gate::new());
    let _open = (OpenOnDrop(detect.clone()), OpenOnDrop(engine.clone()));
    let p = live(&detect, &engine, 3, opts(&clock, cfg()));
    p.shared.publish(9);
    assert_eq!(p.width(), 3);
    p.shared.publish(0);
    assert_eq!(p.width(), 1);
    p.shared.publish(2);
    assert_eq!(p.width(), 2);
    p.shutdown();
}
