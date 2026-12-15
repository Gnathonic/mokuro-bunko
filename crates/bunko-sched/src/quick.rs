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
//! a stall anywhere in it stays in it. It ends the first time it holds at least
//! [`QUICK_MIN_PAGES`] pages over at least [`QUICK_TARGET_SECONDS`] and its two halves
//! agree within [`QUICK_STABILITY`]; or, failing that, when it passes the ordinary
//! window (20 s) with no estimate.

use crate::bench::{BenchWindow, bench_window, evidence};

/// `BenchOp.mode` and the `bench_modes` word of a processor that runs it.
pub const QUICK: &str = "quick";
/// `bench_done.outcome` of a quick benchmark: an estimate, never a finished search.
pub const ESTIMATE: &str = "estimate";

/// The window an estimate needs at least (seconds after the fill).
pub const QUICK_TARGET_SECONDS: f64 = 5.0;
/// The pages measured (after the window's first) an estimate needs at least.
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

/// Where a quick measurement stands.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickVerdict {
    /// Keep measuring.
    Measuring,
    /// A stable window: the estimate is its rate.
    Estimate(BenchWindow),
    /// No estimate, and why ([`reason`]).
    NoEstimate(&'static str),
}

/// Judge the emissions so far (seconds, in order; the first `fill` are pipeline fill),
/// with the window limited to `max_seconds` (the ordinary window). `ended`: no more
/// pages are coming (the feeds ran out), so it is decided now.
pub fn quick_verdict(
    emissions: &[f64],
    fill: usize,
    max_seconds: f64,
    ended: bool,
) -> QuickVerdict {
    let window = bench_window(emissions, fill, 1, QUICK_TARGET_SECONDS);
    let span = window.window_seconds;
    let intervals = window.pages_measured.saturating_sub(1);
    if span > max_seconds {
        // Past the limit, whatever the latest page shows: the decision was owed at it,
        // on the pages that had come by then.
        let measured = &emissions[fill.min(emissions.len())..];
        let within = measured
            .iter()
            .filter(|t| **t - measured[0] <= max_seconds)
            .count()
            .saturating_sub(1);
        return QuickVerdict::NoEstimate(why_not(within, max_seconds, max_seconds));
    }
    if span >= QUICK_TARGET_SECONDS
        && intervals >= QUICK_MIN_PAGES
        && halves_agree(&emissions[fill.min(emissions.len())..])
    {
        return QuickVerdict::Estimate(window);
    }
    if ended || span >= max_seconds {
        return QuickVerdict::NoEstimate(why_not(intervals, span, max_seconds));
    }
    QuickVerdict::Measuring
}

fn why_not(intervals: usize, span: f64, max_seconds: f64) -> &'static str {
    if intervals < QUICK_MIN_PAGES {
        reason::SPARSE
    } else if span < QUICK_TARGET_SECONDS.min(max_seconds) {
        reason::SHORT_WINDOW
    } else {
        reason::UNSTABLE
    }
}

/// The window split at its middle page: the two halves' rates within
/// [`QUICK_STABILITY`] of the faster. A half with no span (pages leaving together) is
/// no rate, so no agreement.
fn halves_agree(measured: &[f64]) -> bool {
    let intervals = measured.len().saturating_sub(1);
    if intervals < 2 {
        return false;
    }
    let mid = intervals / 2;
    let (first, middle, last) = (measured[0], measured[mid], measured[intervals]);
    let (a, b) = (middle - first, last - middle);
    if a <= 0.0 || b <= 0.0 {
        return false;
    }
    let r1 = mid as f64 / a;
    let r2 = (intervals - mid) as f64 / b;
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
        for n in 1..=emissions.len() {
            match quick_verdict(&emissions[..n], fill, max, n == emissions.len()) {
                QuickVerdict::Measuring => {}
                v => return (v, n),
            }
        }
        unreachable!("the last page decides")
    }

    #[test]
    fn a_steady_pipeline_is_estimated_after_five_seconds() {
        let (v, n) = first_decision(&steady(0.1, 1000), 8, 20.0);
        let QuickVerdict::Estimate(w) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 10.0).abs() < 1e-9, "{w:?}");
        assert!((w.window_seconds - 5.0).abs() < 1e-9, "{w:?}");
        assert_eq!(n, 8 + 51, "the first page at five seconds after the fill");
    }

    /// Too slow for sixteen pages in twenty seconds: no estimate. At 1.3 s a page the
    /// sixteenth page after the first comes at 20.8 s, steady, and would pass every
    /// other test: past the limit it is not taken.
    #[test]
    fn a_slow_pipeline_has_no_estimate_and_the_limit_holds() {
        let (v, n) = first_decision(&steady(1.3, 40), 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::SPARSE));
        assert_eq!(n, 17, "decided at the first page past 20 s (20.8 s): {n}");
        let (v, _) = first_decision(&steady(1.4, 40), 0, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::SPARSE));
    }

    /// A 0.7 s stall right after the fill, then steady pages: the stall stays in the
    /// one window, so its halves never agree within 3% and there is no estimate (an
    /// estimate from a later steady stretch alone would hide it).
    #[test]
    fn a_stall_early_in_the_window_is_never_forgotten() {
        let mut e = steady(0.1, 20);
        let after = *e.last().unwrap() + 0.7;
        e.extend((0..400).map(|i| after + i as f64 * 0.1));
        let (v, _) = first_decision(&e, 8, 20.0);
        assert_eq!(v, QuickVerdict::NoEstimate(reason::UNSTABLE), "{v:?}");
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
        let QuickVerdict::Estimate(w) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 10.0).abs() < 0.5, "{w:?}");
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
        let QuickVerdict::Estimate(w) = v else {
            panic!("{v:?}")
        };
        assert!(w.window_seconds > 5.0, "extended: {w:?}");
        assert!(w.window_seconds <= 20.0, "{w:?}");
        assert!((w.pages_per_second - 10.0).abs() < 1.0, "{w:?}");
    }

    #[test]
    fn pages_that_run_out_short_of_the_window_are_no_estimate() {
        assert_eq!(
            quick_verdict(&steady(0.1, 30), 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SHORT_WINDOW)
        );
        assert_eq!(
            quick_verdict(&steady(0.1, 5), 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SPARSE)
        );
        assert_eq!(
            quick_verdict(&[], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SPARSE)
        );
        assert_eq!(
            quick_verdict(&steady(0.1, 5), 0, 20.0, false),
            QuickVerdict::Measuring
        );
    }

    /// Every page at the same instant: no span, no rate, no estimate.
    #[test]
    fn pages_with_no_span_are_no_estimate() {
        assert_eq!(
            quick_verdict(&[3.0; 64], 0, 20.0, true),
            QuickVerdict::NoEstimate(reason::SHORT_WINDOW)
        );
    }
}
