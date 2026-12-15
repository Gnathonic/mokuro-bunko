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

use crate::bench::{BenchWindow, bench_window, evidence};

/// `BenchOp.mode` and the `bench_modes` word of a processor that runs it.
pub const QUICK: &str = "quick";
/// `bench_done.outcome` of a quick benchmark: an estimate, never a finished search.
pub const ESTIMATE: &str = "estimate";

/// The window an estimate needs at least (seconds after the fill).
pub const QUICK_TARGET_SECONDS: f64 = 5.0;
/// The pages the window holds (its first included) an estimate needs at least.
pub const QUICK_MIN_PAGES: usize = 16;
/// The most the window's two halves may differ in rate, against the faster.
pub const QUICK_STABILITY: f64 = 0.03;
/// A gap between two instants pages left at is a stall when it is longer than this...
pub const QUICK_STALL_SECONDS: f64 = 0.5;
/// ...and longer than this many times the window's median such gap.
pub const QUICK_STALL_FACTOR: f64 = 4.0;
/// Pages leaving this close together left at one instant (one batch).
pub const QUICK_SAME_INSTANT: f64 = 1e-3;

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
    let measured = &emissions[fill.min(emissions.len())..];
    if span > max_seconds {
        // Past the limit, whatever the latest page shows: the decision was owed at it,
        // on the pages that had come by then.
        let within: Vec<f64> = measured
            .iter()
            .copied()
            .filter(|t| *t - measured[0] <= max_seconds)
            .collect();
        if stalled(&within) {
            return QuickVerdict::NoEstimate(reason::STALLED);
        }
        return QuickVerdict::NoEstimate(why_not(within.len(), max_seconds, max_seconds));
    }
    if stalled(measured) {
        return QuickVerdict::NoEstimate(reason::STALLED);
    }
    if span >= QUICK_TARGET_SECONDS
        && window.pages_measured >= QUICK_MIN_PAGES
        && halves_agree(measured)
    {
        return QuickVerdict::Estimate(window);
    }
    if ended || span >= max_seconds {
        return QuickVerdict::NoEstimate(why_not(window.pages_measured, span, max_seconds));
    }
    QuickVerdict::Measuring
}

/// When the window that began at the first page after the fill ends however the pages
/// come (`max_seconds` after that page): None until that page left.
pub fn quick_cutoff(emissions: &[f64], fill: usize, max_seconds: f64) -> Option<f64> {
    emissions.get(fill).map(|first| first + max_seconds)
}

/// The window stalled: between two instants pages left at (pages leaving together, in
/// one batch, are one instant), a gap longer than [`QUICK_STALL_SECONDS`] and longer
/// than [`QUICK_STALL_FACTOR`] times the median such gap. Halves that agree can hide a
/// stall (held pages arriving together make up the time); this cannot.
pub fn stalled(measured: &[f64]) -> bool {
    let mut instants: Vec<f64> = Vec::with_capacity(measured.len());
    for t in measured {
        if instants
            .last()
            .is_none_or(|last| *t - *last > QUICK_SAME_INSTANT)
        {
            instants.push(*t);
        }
    }
    let gaps: Vec<f64> = instants.windows(2).map(|w| w[1] - w[0]).collect();
    if gaps.is_empty() {
        return false;
    }
    let mut sorted = gaps.clone();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    };
    gaps.iter()
        .any(|g| *g > QUICK_STALL_SECONDS && *g > QUICK_STALL_FACTOR * median)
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

    /// A slow engine, steady (1.3 s gaps): its sixteenth page comes at 19.5 s, inside
    /// the limit, and is an estimate. At 1.4 s a page the sixteenth comes at 21 s,
    /// steady, and would pass every other test: past the limit it is not taken.
    #[test]
    fn sixteen_pages_inside_the_limit_are_an_estimate_and_the_limit_holds() {
        let (v, n) = first_decision(&steady(1.3, 40), 0, 20.0);
        let QuickVerdict::Estimate(w) = v else {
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

    /// Pages leaving in batches of four at once, steady on average: estimated (a batch
    /// is one instant, so its gaps are 0.4 s, all alike: no stall).
    #[test]
    fn bursty_pages_that_are_steady_on_average_are_estimated() {
        let e: Vec<f64> = (0..800).map(|i| (i / 4) as f64 * 0.4).collect();
        let (v, _) = first_decision(&e, 8, 20.0);
        let QuickVerdict::Estimate(w) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 10.0).abs() < 0.5, "{w:?}");
    }

    /// A slow engine that hands its pages out four at a time, 0.8 s apart: each batch
    /// is one instant, so the gaps are all 0.8 s and nothing stalled; an estimate.
    #[test]
    fn slow_batches_of_four_are_estimated() {
        let e: Vec<f64> = (0..400).map(|i| (i / 4) as f64 * 0.8).collect();
        let (v, _) = first_decision(&e, 8, 20.0);
        let QuickVerdict::Estimate(w) = v else {
            panic!("{v:?}")
        };
        assert!((w.pages_per_second - 5.0).abs() < 0.3, "{w:?}");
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
