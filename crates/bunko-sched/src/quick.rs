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
//! The window is ONE measurement after the fill, carried across every feed it takes.
//! It ends the first time it holds at least [`QUICK_MIN_PAGES`] pages over at least
//! [`QUICK_TARGET_SECONDS`] and its two halves agree within [`QUICK_STABILITY`]; or,
//! failing that, when it passes the ordinary window (20 s) with no estimate. The
//! estimate is the average in-feed rate over the window: a pause inside a feed is
//! part of that average (it lowers it), and the full search replaces it anyway.
//!
//! The pause between two passes over the sample (one feed ending, the next starting:
//! the sidecar written, threads joined, the archive opened again, the first page
//! through the pipeline) is no part of how fast the pipeline reads. Each such edge
//! (the last page of one feed to the first of the next: `boundaries`) is left out of
//! every statistic: both halves of the stability test and the rate.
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

/// Why a quick benchmark gave no estimate (`bench_done.reason`).
pub mod reason {
    /// Its two halves never agreed before the window's limit.
    pub const UNSTABLE: &str = "unstable";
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
    /// The seconds the rate is over (the window's in-feed gaps), unrounded.
    pub in_feed_seconds: f64,
}

impl QuickWindow {
    /// The wire form: the window's fields, `boundaries` / `boundary_seconds` (a
    /// millisecond, for display), and `in_feed_seconds` as measured, so the library
    /// checks the rate on exactly what the processor divided by.
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = self.window.to_map();
        m.insert("boundaries".into(), Value::from(self.boundaries));
        m.insert(
            "boundary_seconds".into(),
            crate::py::float_value(crate::py::round_to(self.boundary_seconds, 3)),
        );
        m.insert(
            "in_feed_seconds".into(),
            crate::py::float_value(self.in_feed_seconds),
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
        // on the pages that had come by then ([`quick_decided_len`]).
        // The reason, too, is the one those pages give (their own span, not the limit):
        // a page let out late changes nothing.
        let kept = &emissions[start..quick_decided_len(emissions, fill, max_seconds)];
        let span = match (kept.first(), kept.last()) {
            (Some(a), Some(b)) => b - a,
            _ => 0.0,
        };
        return QuickVerdict::NoEstimate(why_not(kept.len(), span, max_seconds));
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
            in_feed_seconds: time,
        });
    }
    if ended || span >= max_seconds {
        return QuickVerdict::NoEstimate(why_not(measured.len(), span, max_seconds));
    }
    QuickVerdict::Measuring
}

/// How many of `emissions` a verdict on them rests on: all of them, or past the limit
/// only those inside it (the fill, and the pages within `max_seconds` of the first
/// page after it). The pages a verdict is reported with are these.
pub fn quick_decided_len(emissions: &[f64], fill: usize, max_seconds: f64) -> usize {
    match emissions.get(fill) {
        None => emissions.len(),
        Some(first) => {
            fill + emissions[fill..]
                .iter()
                .take_while(|t| **t - first <= max_seconds)
                .count()
        }
    }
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

    /// A pause inside a feed is part of the average (ruling D):
    /// 100 ms pages with a 0.8 s pause every twentieth gap read 20 intervals in 2.7 s,
    /// steady over the window, so the estimate is about 7.4 pages/s, not 10.
    #[test]
    fn a_pause_inside_a_feed_is_part_of_the_average() {
        let mut e = vec![0.0];
        for i in 1..600 {
            e.push(e[i - 1] + if i % 20 == 0 { 0.8 } else { 0.1 });
        }
        let (v, _) = first_decision(&e, 0, 20.0);
        let QuickVerdict::Estimate(q) = v else {
            panic!("{v:?}")
        };
        let average = 20.0 / 2.7;
        assert!(
            (q.window.pages_per_second - average).abs() < 0.03 * average,
            "{q:?}"
        );
        assert_eq!(q.boundaries, 0);
        // The rate is the window's in-feed intervals over in-feed seconds, exactly.
        let n = q.window.pages_measured - 1;
        assert!((q.window.pages_per_second - n as f64 / q.in_feed_seconds).abs() < 1e-9);
    }

    /// A verdict rests on the pages inside the limit only: past it, the pages that
    /// came later are not its pages.
    #[test]
    fn a_verdict_rests_on_the_pages_inside_the_limit() {
        let e = steady(1.4, 30);
        assert_eq!(quick_decided_len(&e, 0, 20.0), 15, "0 to 19.6 s");
        assert_eq!(quick_decided_len(&e, 2, 20.0), 2 + 15);
        assert_eq!(quick_decided_len(&e[..10], 0, 20.0), 10);
        assert_eq!(
            quick_decided_len(&e[..1], 4, 20.0),
            1,
            "no page after the fill"
        );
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

    /// Pages leaving in batches of four at once, steady on average: estimated.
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
    /// an estimate.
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

    /// A steady 5 ms pipeline whose second feed starts 600 ms after its first ended
    /// (the sample written, threads joined, the archive opened again): the edge is a
    /// feed boundary, left out of everything but the clock, and the estimate is the
    /// in-feed rate. The same 600 ms one page to either side of the boundary is inside
    /// a feed and part of the average: it keeps the halves apart (unstable).
    #[test]
    fn a_refill_pause_at_a_feed_boundary_is_no_part_of_the_rate() {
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
        assert!((q.in_feed_seconds - (q.window.window_seconds - 0.6)).abs() < 1e-9);
        for inside in [at - 1, at + 1] {
            let e = build(inside);
            let (v, _) = first_decision_at(&e, &[at], 8, 20.0);
            assert_eq!(
                v,
                QuickVerdict::NoEstimate(reason::UNSTABLE),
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
        // Without the mark the pause is in the first half's time: unstable.
        let (v, _) = first_decision(&e, 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::UNSTABLE));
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
