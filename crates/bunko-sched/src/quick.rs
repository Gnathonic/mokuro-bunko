//! The quick first benchmark: one baseline at the settings the machine runs the row
//! with now, measured on one short window, which gives a first estimate of its speed
//! and decides nothing. The full search ([`crate::bench`]) follows, and only its result
//! is ever kept, applied or counted as the row's benchmark.
//!
//! A processor that runs it says so when it registers (`bench_modes` names
//! [`QUICK`]); the library asks for it with `BenchOp.mode` [`QUICK`] and only from
//! such a processor. Its `bench_done` says `outcome` [`ESTIMATE`], which the full
//! search's check never accepts, so it cannot be stored as a finished search even by
//! mistake.
//!
//! The window is ONE measurement after the fill, carried across every feed it takes:
//! a stall anywhere in it stays in it, and gives no estimate ([`stalled`]). It ends the
//! first time it holds at least [`QUICK_MIN_PAGES`] pages over at least
//! [`QUICK_TARGET_SECONDS`] and its two halves agree within [`QUICK_STABILITY`]; or,
//! failing that, when it passes the ordinary window (20 s) with no estimate.
//!
//! The pause between two passes over the sample (one feed ending, the next starting:
//! the sidecar written, threads joined, the archive opened again, the first page
//! through the pipeline) is no part of how fast the pipeline reads. Each such edge
//! (the last page of one feed to the first of the next: `boundaries`) is left out of
//! every statistic: the stall test, both halves of the stability test and the rate.
//! Only the clock limits (the 5 s target, the 20 s limit) count it. Pages from two
//! volumes overlapping inside one feed are no boundary.

use crate::bench::{BenchWindow, bench_window, evidence};
use serde_json::{Map, Value};

/// `BenchOp.mode` and the `bench_modes` word of a processor that runs it.
pub const QUICK: &str = "quick";
/// `bench_done.outcome` of a quick benchmark: an estimate, never a finished search.
pub const ESTIMATE: &str = "estimate";

/// The window an estimate needs at least (seconds after the fill, by the clock).
pub const QUICK_TARGET_SECONDS: f64 = 5.0;
/// The pages the window holds (its first included) an estimate needs at least.
pub const QUICK_MIN_PAGES: usize = 16;
/// The most the window's two halves may differ in rate, against the faster.
pub const QUICK_STABILITY: f64 = 0.03;
/// A pause is a stall when it is longer than this...
pub const QUICK_STALL_SECONDS: f64 = 0.5;
/// ...and more than this many times the pipeline's ordinary long gaps (the third
/// longest gap in the window, [`stalled`]).
pub const QUICK_STALL_FACTOR: f64 = 4.0;

/// Why a quick benchmark gave no estimate (`bench_done.reason`).
pub mod reason {
    /// Its two halves never agreed before the window's limit.
    pub const UNSTABLE: &str = "unstable";
    /// The pipeline stalled inside the window ([`super::stalled`]).
    pub const STALLED: &str = "stalled";
    /// Too few pages left the pipeline before the window's limit.
    pub const SPARSE: &str = "sparse";
    /// The pages it fed ran out before the window was long enough.
    pub const SHORT_WINDOW: &str = super::evidence::SHORT_WINDOW;
    /// A page failed inside the window.
    pub const FAILED_PAGES: &str = super::evidence::FAILED_PAGES;
    /// The runner did not run what was asked (another runtime read for its format).
    pub const UNVERIFIED: &str = super::evidence::UNVERIFIED;
}

/// A quick estimate's window: the ordinary window (its clock span and pages), with the
/// rate read over the pages inside feeds only, and what was left out for it.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickWindow {
    /// `pages_per_second` is the in-feed rate: in-feed intervals over in-feed time.
    pub window: BenchWindow,
    /// Feed boundaries inside the window (edges left out).
    pub boundaries: usize,
    /// Their seconds, left out of the rate.
    pub boundary_seconds: f64,
}

impl QuickWindow {
    /// The wire form: the window's fields, and `boundaries` / `boundary_seconds`.
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = self.window.to_map();
        m.insert("boundaries".into(), Value::from(self.boundaries));
        m.insert(
            "boundary_seconds".into(),
            crate::py::float_value(crate::py::round_to(self.boundary_seconds, 3)),
        );
        m
    }
}

/// Where a quick measurement stands.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickVerdict {
    /// Keep measuring.
    Measuring,
    /// A stable window: the estimate is its rate.
    Estimate(QuickWindow),
    /// No estimate, and why ([`reason`]).
    NoEstimate(&'static str),
}

/// Judge the emissions so far (seconds, in order; the first `fill` are pipeline fill),
/// with the window limited to `max_seconds` (the ordinary window). `boundaries`: the
/// indices into `emissions` of each first page of a feed after another feed (the edge
/// from the page before it is a feed boundary). `ended`: no more pages are coming (the
/// feeds ran out), so it is decided now.
pub fn quick_verdict(
    emissions: &[f64],
    boundaries: &[usize],
    fill: usize,
    max_seconds: f64,
    ended: bool,
) -> QuickVerdict {
    let start = fill.min(emissions.len());
    let measured = &emissions[start..];
    // Boundaries as indices into `measured` (an edge inside it: not its first page).
    let inside: Vec<usize> = boundaries
        .iter()
        .filter(|b| **b > start)
        .map(|b| b - start)
        .collect();
    let span = match (measured.first(), measured.last()) {
        (Some(a), Some(b)) => b - a,
        _ => 0.0,
    };
    if span > max_seconds {
        // Past the limit, whatever the latest page shows: the decision was owed at it,
        // on the pages that had come by then.
        let n = measured
            .iter()
            .take_while(|t| **t - measured[0] <= max_seconds)
            .count();
        if stalled(&measured[..n], &inside) {
            return QuickVerdict::NoEstimate(reason::STALLED);
        }
        return QuickVerdict::NoEstimate(why_not(n, max_seconds, max_seconds));
    }
    // The stall is judged from when the window can decide (its target span reached, or
    // no more pages coming), and on every page from then on: before that a batched
    // pipeline has fewer than three of its ordinary long gaps, so its first batch
    // period would read as a pause. A stall from before then is still in the window.
    if (span >= QUICK_TARGET_SECONDS || ended) && stalled(measured, &inside) {
        return QuickVerdict::NoEstimate(reason::STALLED);
    }
    let gaps = gaps(measured, &inside);
    if span >= QUICK_TARGET_SECONDS && measured.len() >= QUICK_MIN_PAGES && halves_agree(&gaps) {
        let (count, time) = in_feed(&gaps);
        let mut window = bench_window(emissions, fill, 1, QUICK_TARGET_SECONDS);
        window.pages_per_second = count as f64 / time;
        let left_out = gaps.iter().filter(|(_, b)| *b);
        return QuickVerdict::Estimate(QuickWindow {
            window,
            boundaries: left_out.clone().count(),
            boundary_seconds: left_out.map(|(g, _)| g).sum(),
        });
    }
    if ended || span >= max_seconds {
        return QuickVerdict::NoEstimate(why_not(measured.len(), span, max_seconds));
    }
    QuickVerdict::Measuring
}

/// When the window that began at the first page after the fill ends however the pages
/// come (`max_seconds` after that page): None until that page left.
pub fn quick_cutoff(emissions: &[f64], fill: usize, max_seconds: f64) -> Option<f64> {
    emissions.get(fill).map(|first| first + max_seconds)
}

/// Each gap between consecutive pages of `measured`, and whether it is a feed boundary
/// (`boundaries`: indices into `measured` of the page after one).
fn gaps(measured: &[f64], boundaries: &[usize]) -> Vec<(f64, bool)> {
    (1..measured.len())
        .map(|i| (measured[i] - measured[i - 1], boundaries.contains(&i)))
        .collect()
}

/// The in-feed intervals of `gaps` and their seconds.
fn in_feed(gaps: &[(f64, bool)]) -> (usize, f64) {
    gaps.iter()
        .filter(|(_, b)| !b)
        .fold((0, 0.0), |(n, t), (g, _)| (n + 1, t + g))
}

/// The window stalled. Over the gaps between consecutive pages inside feeds (every
/// page counts, pages leaving together included; feed boundaries left out), let G1
/// be the longest gap and G3 the third longest: stalled when G1 is over
/// [`QUICK_STALL_SECONDS`] and over [`QUICK_STALL_FACTOR`] times G3. In plain words,
/// a pause is a stall when it is longer than half a second and more than four times
/// the pipeline's ordinary long gaps. A batched pipeline has many gaps as long as its
/// batch period, so its ordinary rhythm never qualifies. Halves that agree can hide a
/// stall (held pages arriving together make up the time); this cannot.
/// `boundaries`: indices into `measured` of each first page of a later feed.
pub fn stalled(measured: &[f64], boundaries: &[usize]) -> bool {
    let mut long: Vec<f64> = gaps(measured, boundaries)
        .into_iter()
        .filter(|(_, b)| !b)
        .map(|(g, _)| g)
        .collect();
    if long.len() < 3 {
        return false;
    }
    long.sort_by(|a, b| b.total_cmp(a));
    let (g1, g3) = (long[0], long[2]);
    g1 > QUICK_STALL_SECONDS && g1 > QUICK_STALL_FACTOR * g3
}

fn why_not(pages: usize, span: f64, max_seconds: f64) -> &'static str {
    if pages < QUICK_MIN_PAGES {
        reason::SPARSE
    } else if span < QUICK_TARGET_SECONDS.min(max_seconds) {
        reason::SHORT_WINDOW
    } else {
        reason::UNSTABLE
    }
}

/// The window's gaps split at its middle: the two halves' in-feed rates (a feed
/// boundary left out of both the time and the count of its half) within
/// [`QUICK_STABILITY`] of the faster. A half with no in-feed span (pages leaving
/// together, or only a boundary) is no rate, so no agreement.
fn halves_agree(gaps: &[(f64, bool)]) -> bool {
    if gaps.len() < 2 {
        return false;
    }
    let (a, b) = gaps.split_at(gaps.len() / 2);
    let rate = |half: &[(f64, bool)]| {
        let (n, t) = in_feed(half);
        (n > 0 && t > 0.0).then(|| n as f64 / t)
    };
    let (Some(r1), Some(r2)) = (rate(a), rate(b)) else {
        return false;
    };
    (r1 - r2).abs() <= QUICK_STABILITY * r1.max(r2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pages leaving every `step` seconds from 0, `n` of them.
    fn steady(step: f64, n: usize) -> Vec<f64> {
        (0..n).map(|i| i as f64 * step).collect()
    }

    /// The first verdict that is not `Measuring`, judged page by page as the processor
    /// does, and the page count it was reached at.
    fn first_decision(emissions: &[f64], fill: usize, max: f64) -> (QuickVerdict, usize) {
        first_decision_at(emissions, &[], fill, max)
    }

    /// [`first_decision`], with feed boundaries at `boundaries`.
    fn first_decision_at(
        emissions: &[f64],
        boundaries: &[usize],
        fill: usize,
        max: f64,
    ) -> (QuickVerdict, usize) {
        for n in 1..=emissions.len() {
            let known: Vec<usize> = boundaries.iter().copied().filter(|b| *b < n).collect();
            match quick_verdict(&emissions[..n], &known, fill, max, n == emissions.len()) {
                QuickVerdict::Measuring => {}
                v => return (v, n),
            }
        }
        unreachable!("the last page decides")
    }

    #[test]
    fn a_steady_pipeline_is_estimated_after_five_seconds() {
        let (v, n) = first_decision(&steady(0.1, 1000), 8, 20.0);
        let QuickVerdict::Estimate(QuickWindow { window: w, .. }) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 10.0).abs() < 1e-9, "{w:?}");
        assert!((w.window_seconds - 5.0).abs() < 1e-9, "{w:?}");
        assert_eq!(n, 8 + 51, "the first page at five seconds after the fill");
    }

    /// A slow engine, steady (1.3 s gaps): its sixteenth page comes at 19.5 s, inside
    /// the limit, and is an estimate. At 1.4 s a page the sixteenth comes at 21 s,
    /// steady, and would pass every other test: past the limit it is not taken.
    #[test]
    fn sixteen_pages_inside_the_limit_are_an_estimate_and_the_limit_holds() {
        let (v, n) = first_decision(&steady(1.3, 40), 0, 20.0);
        let QuickVerdict::Estimate(QuickWindow { window: w, .. }) = v else {
            panic!("{v:?}")
        };
        assert_eq!(n, 16, "the sixteenth page decides");
        assert_eq!(w.pages_measured, 16);
        assert!((w.pages_per_second - 1.0 / 1.3).abs() < 1e-9, "{w:?}");
        let (v, n) = first_decision(&steady(1.4, 40), 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::SPARSE));
        assert_eq!(n, 16, "decided at the first page past 20 s (21 s): {n}");
    }

    /// A 0.7 s stall right after the fill, then steady pages: the stall stays in the
    /// one window, and there is no estimate (an estimate from a later steady stretch
    /// alone would hide it).
    #[test]
    fn a_stall_early_in_the_window_is_never_forgotten() {
        let mut e = steady(0.1, 20);
        let after = *e.last().unwrap() + 0.7;
        e.extend((0..400).map(|i| after + i as f64 * 0.1));
        let (v, _) = first_decision(&e, 8, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::STALLED), "{v:?}");
    }

    /// The #163 round-two trace: after the fill and the first page, a 0.7 s stall,
    /// 18 pages at 110 ms, 19 at 127 ms and one 400 ms gap. Its halves agree within
    /// 0.3% at 5.493 s; the stall gives no estimate all the same.
    #[test]
    fn the_round_two_stall_gives_no_estimate() {
        let mut e = steady(0.05, 8);
        let mut t = *e.last().unwrap() + 0.05;
        e.push(t);
        let gaps = std::iter::once(0.7)
            .chain(std::iter::repeat_n(0.110, 18))
            .chain(std::iter::repeat_n(0.127, 19))
            .chain(std::iter::once(0.4))
            .chain(std::iter::repeat_n(0.12, 200));
        for g in gaps {
            t += g;
            e.push(t);
        }
        let (v, _) = first_decision(&e, 8, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::STALLED), "{v:?}");
    }

    /// 100 ms pages, a pause from 1.5 s to 2.2 s, the held pages arriving together at
    /// 2.2 s, then 100 ms again: at 5 s both halves read exactly 10 pages/s. Stalled.
    #[test]
    fn held_pages_arriving_together_do_not_hide_a_pause() {
        let e: Vec<f64> = (0..400)
            .map(|i| {
                let t = i as f64 * 0.1;
                if t > 1.5 + 1e-9 && t < 2.2 - 1e-9 {
                    2.2
                } else {
                    t
                }
            })
            .collect();
        let (v, _) = first_decision(&e, 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::STALLED), "{v:?}");
    }

    #[test]
    fn the_cutoff_is_the_limit_after_the_first_page_after_the_fill() {
        assert_eq!(quick_cutoff(&[1.0, 2.0, 3.0], 1, 20.0), Some(22.0));
        assert_eq!(quick_cutoff(&[1.0], 1, 20.0), None);
    }

    /// A slowdown after a steady start: the halves differ, and stay apart.
    #[test]
    fn a_slowdown_after_a_steady_start_has_no_estimate() {
        let mut e = steady(0.1, 40);
        let t = *e.last().unwrap();
        e.extend((1..400).map(|i| t + i as f64 * 0.12));
        let (v, _) = first_decision(&e, 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::UNSTABLE), "{v:?}");
    }

    /// Pages leaving in batches of four at once, steady on average: estimated (many
    /// gaps are the batch period, 0.4 s, so the longest is no more than the third
    /// longest: no stall).
    #[test]
    fn bursty_pages_that_are_steady_on_average_are_estimated() {
        let e: Vec<f64> = (0..800).map(|i| (i / 4) as f64 * 0.4).collect();
        let (v, _) = first_decision(&e, 8, 20.0);
        let QuickVerdict::Estimate(QuickWindow { window: w, .. }) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 10.0).abs() < 0.5, "{w:?}");
    }

    /// A slow engine that hands its pages out four at a time, 0.8 s apart, each page
    /// of a batch at its own sub-millisecond time (the sink reads the clock per page):
    /// its long gaps are all the batch period, so nothing stalled; an estimate.
    #[test]
    fn slow_batches_of_four_are_estimated() {
        let e: Vec<f64> = (0..400)
            .map(|i| (i / 4) as f64 * 0.8 + (i % 4) as f64 * 0.0002)
            .collect();
        let (v, _) = first_decision(&e, 8, 20.0);
        let QuickVerdict::Estimate(QuickWindow { window: w, .. }) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 5.0).abs() < 0.3, "{w:?}");
        // The same at exactly equal times inside a batch.
        let e: Vec<f64> = (0..400).map(|i| (i / 4) as f64 * 0.8).collect();
        assert!(matches!(
            first_decision(&e, 8, 20.0).0,
            QuickVerdict::Estimate(_)
        ));
    }

    /// The round-two review's vector: three pages every 200 ms (at 0, 0.2 and 0.4 ms
    /// into each batch), the nine due at 1.2, 1.4 and 1.6 s held and released at
    /// 1.7000..1.7008 s, 0.1 ms apart, then on from 1.8 s. The 0.6996 s pause is 3.5
    /// batch periods: under four times the third longest gap (0.1996 s), so by this
    /// rule's own 4x threshold it is NOT a stall. That is the rule as set, not an
    /// oversight: a pause must be more than four of the pipeline's ordinary long gaps.
    #[test]
    fn a_pause_of_three_and_a_half_batch_periods_is_not_a_stall() {
        let mut e = Vec::new();
        for batch in 0..60 {
            for k in 0..3 {
                e.push(match batch {
                    // Held: released together, 0.1 ms apart, from 1.7 s.
                    6..=8 => 1.7 + 0.0001 * ((batch - 6) * 3 + k) as f64,
                    _ => batch as f64 * 0.2 + k as f64 * 0.0002,
                });
            }
        }
        // Longest gap 0.6996 s; third longest 0.1996 s (the ordinary rhythm); four
        // times that is 0.7984 s, more than the pause. Not a stall, by design.
        assert!(
            !stalled(&e, &[]),
            "3.5 batch periods is under the 4x threshold"
        );
        // At 4.5 batch periods (the pause 0.2 s longer) it is one.
        let longer: Vec<f64> = e
            .iter()
            .map(|t| if *t >= 1.7 - 1e-9 { t + 0.2 } else { *t })
            .collect();
        assert!(stalled(&longer, &[]));
    }

    /// A steady 5 ms pipeline whose second feed starts 600 ms after its first ended
    /// (the sample written, threads joined, the archive opened again): the edge is a
    /// feed boundary, left out of everything but the clock, and the estimate is the
    /// in-feed rate. The same 600 ms one page to either side of the boundary is inside
    /// a feed: a stall.
    #[test]
    fn a_refill_pause_at_a_feed_boundary_is_no_stall_and_no_part_of_the_rate() {
        let at = 300;
        let build = |pause_at: usize| -> Vec<f64> {
            let mut e = vec![0.0];
            for i in 1..2000 {
                let gap = if i == pause_at { 0.6 } else { 0.005 };
                e.push(e[i - 1] + gap);
            }
            e
        };
        let e = build(at);
        let (v, _) = first_decision_at(&e, &[at], 8, 20.0);
        let QuickVerdict::Estimate(q) = v else {
            panic!("{v:?}")
        };
        assert!((q.window.pages_per_second - 200.0).abs() < 1e-6, "{q:?}");
        assert_eq!(q.boundaries, 1);
        assert!((q.boundary_seconds - 0.6).abs() < 1e-9, "{q:?}");
        assert!(q.window.window_seconds >= 5.0, "the clock counts it: {q:?}");
        for inside in [at - 1, at + 1] {
            let e = build(inside);
            let (v, _) = first_decision_at(&e, &[at], 8, 20.0);
            assert_eq!(
                v,
                QuickVerdict::NoEstimate(reason::STALLED),
                "pause at {inside}"
            );
        }
    }

    /// An early refill pause (inside the first half) at a boundary does not split the
    /// halves either: each half's rate leaves it out of its time and its count.
    #[test]
    fn an_early_boundary_does_not_unsettle_the_halves() {
        let mut e = vec![0.0];
        for i in 1..1200 {
            e.push(e[i - 1] + if i == 20 { 0.6 } else { 0.005 });
        }
        let (v, _) = first_decision_at(&e, &[20], 0, 20.0);
        assert!(matches!(v, QuickVerdict::Estimate(_)), "{v:?}");
        // Without the mark it is a stall.
        let (v, _) = first_decision(&e, 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::STALLED));
    }

    /// A rate that swings slowly (a 4 s cycle, 30% either way): five seconds hold
    /// unequal parts of the cycle, so measuring goes on; a longer window averages it,
    /// and the estimate comes before the limit, near the mean rate.
    #[test]
    fn noise_extends_the_window_up_to_the_limit() {
        let mut e = vec![0.0f64];
        while e.len() < 1000 {
            let t = *e.last().unwrap();
            let step = 0.1 * (1.0 + 0.3 * (std::f64::consts::TAU * t / 4.0).sin());
            e.push(t + step);
        }
        let (v, _) = first_decision(&e, 0, 20.0);
        let QuickVerdict::Estimate(QuickWindow { window: w, .. }) = v else {
            panic!("{v:?}")
        };
        assert!(w.window_seconds > 5.0, "extended: {w:?}");
        assert!(w.window_seconds <= 20.0, "{w:?}");
        assert!((w.pages_per_second - 10.0).abs() < 1.0, "{w:?}");
    }

    #[test]
    fn pages_that_run_out_short_of_the_window_are_no_estimate() {
        assert_eq!(
            quick_verdict(&steady(0.1, 30), &[], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SHORT_WINDOW)
        );
        assert_eq!(
            quick_verdict(&steady(0.1, 5), &[], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SPARSE)
        );
        assert_eq!(
            quick_verdict(&[], &[], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SPARSE)
        );
        assert_eq!(
            quick_verdict(&steady(0.1, 5), &[], 0, 20.0, false),
            QuickVerdict::Measuring
        );
    }

    /// Every page at the same instant: no span, no rate, no estimate.
    #[test]
    fn pages_with_no_span_are_no_estimate() {
        assert_eq!(
            quick_verdict(&[3.0; 64], &[], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SHORT_WINDOW)
        );
    }
}
