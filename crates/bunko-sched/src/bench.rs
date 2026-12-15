//! Benchmark arithmetic (0.5.2 `engine_runner.bench_fill` / `bench_window` /
//! `BenchRun._sized_repeat` and `bench.emission_window`; spec ocr-generations-bench
//! §6.7). The processor measures with it, the library keeps the same rules.
//!
//! A benchmark is timed by the instants its per-page results LEAVE the pipeline and by
//! nothing else: model load, warm-up and pipeline fill happen before or around those
//! instants and none of them can enter a rate (ADDENDUM 9).

use serde_json::{Map, Value};

use crate::congestion::MIN_PAGES;
use crate::py::{float_value, round_to};

/// A widening step must buy at least this much throughput to be kept.
pub const BENCH_GAIN: f64 = 0.03;
/// A narrowing step may cost at most this much (against the peak) to be kept.
pub const BENCH_HOLD: f64 = 0.01;
/// Width-search trials (the precision phase adds its own).
pub const BENCH_MAX_TRIALS: usize = 8;
/// The search's time budget; the library gives up `BENCH_SLACK_SECONDS` later.
pub const BENCH_BUDGET_SECONDS: f64 = 900.0;
/// Pages of the sample thrown away before the first trial.
pub const BENCH_WARMUP_PAGES: usize = 4;
/// `bench_progress` events are at least this far apart.
pub const BENCH_PROGRESS_INTERVAL: f64 = 1.0;
/// A trial re-feeds the sample until its measured window is this long...
pub const BENCH_MIN_WINDOW_SECONDS: f64 = 20.0;
/// ... or this many feeds have run.
pub const BENCH_MAX_PASSES: usize = 8;
/// How many times one feed may repeat the sample. Only a guard against a nonsense
/// rate: a feed stops by itself once its window is full, so a generous size costs
/// nothing. (It was 64, which a fast card outran on a small sample: every feed came
/// out short and the next grew by one, x64, x65, … at about 13 s each.)
pub const BENCH_MAX_REPEAT: usize = 4096;
/// The window a feed is sized for, over the one it must reach: one more feed fills it
/// even when the rate measured on a short feed was a little high.
pub const BENCH_SIZE_MARGIN: f64 = 1.5;
/// The search budget of a benchmark the library started by itself (autobench) while
/// volumes wait for its result: no trial starts after this, and the best measured so
/// far is used.
pub const BENCH_FIRST_RUN_BUDGET_SECONDS: f64 = 120.0;
/// A feed's own window is its steady-state rate only when it spans this much of it.
pub const BENCH_WINDOW_IS_THE_FEED: f64 = 0.25;
/// Under this the number is reported, flagged and never decided on.
pub const BENCH_SHORT_WINDOW_SECONDS: f64 = 10.0;
/// Proposed target post-fill window for a quick preview estimate.
pub const BENCH_QUICK_WINDOW_SECONDS: f64 = 5.0;
/// Maximum post-fill window when extending a noisy or sparse quick preview.
pub const BENCH_QUICK_MAX_WINDOW_SECONDS: f64 = 20.0;
/// Minimum post-fill emissions required for a confident quick preview estimate.
pub const BENCH_QUICK_MIN_PAGES: usize = 16;
/// Maximum relative difference between first-half and second-half rates for a quick preview.
pub const BENCH_QUICK_STABILITY: f64 = 0.03;
/// Default measurement budget for a quick preview (separate from full 900 s budget).
pub const BENCH_QUICK_BUDGET_SECONDS: f64 = 60.0;
/// Separate timeout for model loading and warm-up before measurement starts.
pub const BENCH_LOAD_WARMUP_TIMEOUT_SECONDS: f64 = 600.0;
/// Cancellation timeout when no page emissions arrive during a feed.
pub const BENCH_NO_EMISSION_TIMEOUT_SECONDS: f64 = 120.0;

/// `bench_fill(pages)`: emissions discarded as pipeline fill, `min(8, N/4)`, taken
/// off the head of the first pass only.
pub fn bench_fill(pages: usize) -> usize {
    (MIN_PAGES.max(0) as usize).min(pages / 4)
}

/// A rate and the window it is a rate over (`BenchWindow`).
#[derive(Debug, Clone, PartialEq)]
pub struct BenchWindow {
    pub pages_per_second: f64,
    pub window_seconds: f64,
    pub pages_measured: usize,
    pub passes: usize,
    pub short_window: bool,
    pub first_emission_at: Option<f64>,
    pub last_emission_at: Option<f64>,
}

impl BenchWindow {
    /// `BenchWindow.as_dict()`: the window fields of a trial / baseline / best.
    pub fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(
            "window_seconds".into(),
            float_value(round_to(self.window_seconds, 3)),
        );
        m.insert("pages_measured".into(), Value::from(self.pages_measured));
        m.insert("passes".into(), Value::from(self.passes));
        m.insert("short_window".into(), Value::Bool(self.short_window));
        for (key, at) in [
            ("first_emission_at", self.first_emission_at),
            ("last_emission_at", self.last_emission_at),
        ] {
            m.insert(
                key.into(),
                at.map_or(Value::Null, |t| float_value(round_to(t, 3))),
            );
        }
        m
    }
}

/// `bench_window(emissions, fill, passes)`: `(M - 1) / (t_last - t_first)` over the
/// emissions after the fill. A degenerate window yields 0.0, and either way
/// `short_window` (window < `short_seconds`) says it must not be decided on.
pub fn bench_window(
    emissions: &[f64],
    fill: usize,
    passes: usize,
    short_seconds: f64,
) -> BenchWindow {
    let measured = emissions.get(fill..).unwrap_or(&[]);
    let first = measured.first().copied();
    let last = measured.last().copied();
    let window = match (first, last) {
        (Some(a), Some(b)) => b - a,
        _ => 0.0,
    };
    let rate = if window > 0.0 && measured.len() > 1 {
        (measured.len() - 1) as f64 / window
    } else {
        0.0
    };
    BenchWindow {
        pages_per_second: rate,
        window_seconds: window.max(0.0),
        pages_measured: measured.len(),
        passes,
        short_window: window < short_seconds,
        first_emission_at: first,
        last_emission_at: last,
    }
}

/// The rules a measurement runs by (0.5.2's constants; tests shrink them).
#[derive(Debug, Clone, PartialEq)]
pub struct WindowRules {
    pub min_window_seconds: f64,
    pub short_window_seconds: f64,
    pub max_repeat: usize,
    pub window_is_the_feed: f64,
}

impl Default for WindowRules {
    fn default() -> Self {
        WindowRules {
            min_window_seconds: BENCH_MIN_WINDOW_SECONDS,
            short_window_seconds: BENCH_SHORT_WINDOW_SECONDS,
            max_repeat: BENCH_MAX_REPEAT,
            window_is_the_feed: BENCH_WINDOW_IS_THE_FEED,
        }
    }
}

/// `_sized_repeat(pages, feed, seconds, was)`: how many times to feed the sample so
/// ONE feed fills the window. Sized from the feed's steady-state rate where its window
/// spans the feed, else from its wall clock.
pub fn sized_repeat(
    pages: usize,
    feed: &[f64],
    seconds: f64,
    was: usize,
    rules: &WindowRules,
) -> usize {
    let done = feed.len();
    let wall_rate = if seconds > 0.0 && done > 0 {
        done as f64 / seconds
    } else {
        0.0
    };
    let window = bench_window(feed, bench_fill(pages), 1, rules.short_window_seconds);
    let mut rate = wall_rate;
    if window.window_seconds >= rules.window_is_the_feed * seconds
        && window.pages_per_second > wall_rate
    {
        rate = window.pages_per_second;
    }
    if rate <= 0.0 {
        return rules.max_repeat.min((was + 1).max(was * 2));
    }
    let wanted =
        bench_fill(pages) + (rules.min_window_seconds * BENCH_SIZE_MARGIN * rate) as usize + 1;
    let needed = wanted.div_ceil(pages.max(1));
    (was + 1).max(rules.max_repeat.min(needed))
}

/// Why a quick preview window is or is not a confident estimate.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickVerdict {
    /// Stable, non-stalled, non-degenerate window meeting the quick threshold.
    Stable,
    /// Not enough post-fill emissions or span yet; keep feeding up to the quick limit.
    NeedMore,
    /// Zero or negative span (bursty equal timestamps).
    ZeroSpan,
    /// A stall disrupted the measurement window.
    Stall,
    /// Split-half rates diverged beyond the stability tolerance.
    Unstable,
}

/// Evaluate post-fill `emissions` for a quick preview estimate.
///
/// Rejects zero spans, insufficient data (`< min_pages` or span `< min_window`),
/// stalls across the window (either inside a half or across the midpoint), and
/// split-half rate divergence exceeding `max_drift`.
pub fn evaluate_quick_window(
    emissions: &[f64],
    fill: usize,
    min_window: f64,
    min_pages: usize,
    max_drift: f64,
) -> QuickVerdict {
    let measured = emissions.get(fill..).unwrap_or(&[]);
    let required_pages = min_pages.max(4);
    if measured.len() < 2 {
        return QuickVerdict::NeedMore;
    }
    let first = measured[0];
    let last = measured[measured.len() - 1];
    let span = last - first;
    if !span.is_finite() || span <= 0.0 {
        return if measured.len() >= required_pages {
            QuickVerdict::ZeroSpan
        } else {
            QuickVerdict::NeedMore
        };
    }
    if measured.len() < required_pages || span < min_window {
        return QuickVerdict::NeedMore;
    }
    let intervals = (measured.len() - 1) as f64;
    let overall_rate = intervals / span;
    if !overall_rate.is_finite() || overall_rate <= 0.0 {
        return QuickVerdict::ZeroSpan;
    }
    let mean_gap = span / intervals;
    let mut max_gap = 0.0_f64;
    for pair in measured.windows(2) {
        let gap = pair[1] - pair[0];
        if !gap.is_finite() || gap < 0.0 {
            return QuickVerdict::ZeroSpan;
        }
        if gap > max_gap {
            max_gap = gap;
        }
    }
    // A single gap that is both much larger than the mean cadence and a noticeable
    // fraction of the target preview window is a stall, even if it lands on the midpoint
    // or the sample later extends to the 20 s limit.
    if max_gap > (mean_gap * 5.0).max(min_window * 0.10) {
        return QuickVerdict::Stall;
    }
    let mid = measured.len() / 2;
    let span1 = measured[mid - 1] - measured[0];
    let span2 = measured[measured.len() - 1] - measured[mid];
    if !span1.is_finite() || !span2.is_finite() || span1 <= 0.0 || span2 <= 0.0 {
        return QuickVerdict::ZeroSpan;
    }
    let rate1 = (mid - 1) as f64 / span1;
    let rate2 = (measured.len() - 1 - mid) as f64 / span2;
    if !rate1.is_finite() || !rate2.is_finite() || rate1 <= 0.0 || rate2 <= 0.0 {
        return QuickVerdict::ZeroSpan;
    }
    let within = |a: f64, b: f64| (a - b).abs() / a.max(b) <= max_drift;
    if !within(rate1, rate2) || !within(rate1, overall_rate) || !within(rate2, overall_rate) {
        return QuickVerdict::Unstable;
    }
    QuickVerdict::Stable
}

/// `emission_window(emissions, passes)`: the library's copy of the window rule over
/// UNSORTED instants (`{pages_per_second, window_seconds, pages_measured, passes,
/// short_window, first_emission_at, last_emission_at}`; the instants are 0.0 when
/// nothing was measured).
pub fn emission_window(emissions: &[f64], passes: usize) -> Map<String, Value> {
    let mut ordered = emissions.to_vec();
    ordered.sort_by(f64::total_cmp);
    let fill = (MIN_PAGES.max(0) as usize).min(ordered.len() / 4);
    let w = bench_window(&ordered, fill, passes, BENCH_SHORT_WINDOW_SECONDS);
    let mut m = Map::new();
    m.insert("pages_per_second".into(), float_value(w.pages_per_second));
    m.insert("window_seconds".into(), float_value(w.window_seconds));
    m.insert("pages_measured".into(), Value::from(w.pages_measured));
    m.insert("passes".into(), Value::from(passes));
    m.insert("short_window".into(), Value::Bool(w.short_window));
    m.insert(
        "first_emission_at".into(),
        float_value(w.first_emission_at.unwrap_or(0.0)),
    );
    m.insert(
        "last_emission_at".into(),
        float_value(w.last_emission_at.unwrap_or(0.0)),
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_is_a_quarter_up_to_eight() {
        assert_eq!(bench_fill(0), 0);
        assert_eq!(bench_fill(7), 1);
        assert_eq!(bench_fill(32), 8);
        assert_eq!(bench_fill(512), 8);
    }

    #[test]
    fn window_counts_intervals_not_emissions() {
        // 11 emissions, one a second: 10 intervals over 10 s.
        let e: Vec<f64> = (0..11).map(f64::from).collect();
        let w = bench_window(&e, 0, 1, 10.0);
        assert_eq!(w.pages_per_second, 1.0);
        assert_eq!(w.window_seconds, 10.0);
        assert!(!w.short_window);
        // The fill comes off the head.
        let w = bench_window(&e, 2, 1, 10.0);
        assert_eq!(w.pages_measured, 9);
        assert_eq!(w.first_emission_at, Some(2.0));
        assert!(w.short_window);
        // A burst has no span: no rate rather than a six-figure one.
        let w = bench_window(&[5.0, 5.0, 5.0], 0, 1, 10.0);
        assert_eq!(w.pages_per_second, 0.0);
        assert!(w.short_window);
        let m = bench_window(&[], 0, 2, 10.0).to_map();
        assert_eq!(m["first_emission_at"], Value::Null);
        assert_eq!(m["passes"], 2);
    }

    #[test]
    fn repeat_is_sized_to_fill_the_window() {
        let rules = WindowRules::default();
        // 32 pages at 4 p/s over 8 s: wants 8 + 120 + 1 = 129 pages = 5 feeds.
        let feed: Vec<f64> = (0..32).map(|i| f64::from(i) * 0.25).collect();
        assert_eq!(sized_repeat(32, &feed, 8.0, 1, &rules), 5);
        // Nothing measured: double.
        assert_eq!(sized_repeat(32, &[], 0.0, 3, &rules), 6);
        // A burst's window says nothing: the wall clock sizes it (3.2 p/s -> 105 pages).
        let burst: Vec<f64> = (0..32).map(|i| f64::from(i) * 0.0001).collect();
        assert_eq!(sized_repeat(32, &burst, 10.0, 1, &rules), 4);
        // Never less than one more.
        let slow: Vec<f64> = (0..32).map(|i| f64::from(i) * 100.0).collect();
        assert_eq!(sized_repeat(32, &slow, 3100.0, 5, &rules), 6);
    }

    /// A fast card on a small sample: the next feed is sized from the measured rate
    /// and fills the window in one step (with margin), never creeping by one.
    #[test]
    fn a_fast_card_on_a_small_sample_fills_the_window_in_one_more_feed() {
        let rules = WindowRules::default();
        // 3 pages fed 64 times at 15 pages/s: 192 pages over 12.8 s, a short window.
        let feed: Vec<f64> = (0..192).map(|i| f64::from(i) / 15.0).collect();
        let next = sized_repeat(3, &feed, 12.8, 64, &rules);
        // 20 s x 1.5 x 15 p/s = 450 pages (+1) over 3 pages a feed.
        assert_eq!(next, 151);
        // That feed's window: 453 pages at 15 p/s, past the 20 s it needs.
        assert!((next * 3) as f64 / 15.0 >= rules.min_window_seconds);
        // The first, tiny feed (one pass of 3 pages in 0.4 s: 7.5 p/s by the clock)
        // jumps straight to the size of its rate (x76), not to x2.
        let first = [0.0, 0.2, 0.4];
        assert_eq!(sized_repeat(3, &first, 0.4, 1, &rules), 76);
        // A nonsense rate stays bounded.
        let burst: Vec<f64> = (0..3).map(|i| f64::from(i) * 1e-9).collect();
        assert_eq!(sized_repeat(3, &burst, 1e-9, 1, &rules), BENCH_MAX_REPEAT);
    }

    #[test]
    fn emission_window_sorts_and_reports_zeros() {
        let m = emission_window(&[3.0, 1.0, 2.0, 0.0], 1);
        assert_eq!(m["pages_per_second"], 1.0);
        assert_eq!(m["first_emission_at"], 1.0);
        let m = emission_window(&[], 1);
        assert_eq!(m["first_emission_at"], 0.0);
        assert_eq!(m["short_window"], true);
    }

    #[test]
    fn quick_window_evaluation_checks_stability_stalls_and_spans() {
        // Steady 5 s window with 26 post-fill pages (5 p/s): stable.
        let steady: Vec<f64> = (0..30).map(|i| f64::from(i) * 0.2).collect();
        assert_eq!(
            evaluate_quick_window(&steady, 4, 5.0, 16, 0.03),
            QuickVerdict::Stable
        );
        // Preserves 10 s short_window flag even when quick preview is stable.
        let w = bench_window(&steady, 4, 1, BENCH_SHORT_WINDOW_SECONDS);
        assert!(w.short_window);
        assert!(w.window_seconds >= 5.0);

        // Bursty equal timestamps -> ZeroSpan.
        let burst = vec![1.0; 24];
        assert_eq!(
            evaluate_quick_window(&burst, 4, 5.0, 16, 0.03),
            QuickVerdict::ZeroSpan
        );

        // Sparse (too few pages) -> NeedMore.
        let sparse: Vec<f64> = (0..12).map(|i| f64::from(i) * 1.0).collect();
        assert_eq!(
            evaluate_quick_window(&sparse, 2, 5.0, 16, 0.03),
            QuickVerdict::NeedMore
        );

        // Steady prefix then slowdown -> Unstable.
        let mut slowing = Vec::new();
        let mut t = 0.0;
        for _ in 0..16 {
            slowing.push(t);
            t += 0.2;
        }
        for _ in 0..16 {
            slowing.push(t);
            t += 0.4;
        }
        assert_eq!(
            evaluate_quick_window(&slowing, 4, 5.0, 16, 0.03),
            QuickVerdict::Unstable
        );

        // Midpoint 0.7 s stall -> Stall.
        let mut stalled = Vec::new();
        let mut t = 0.0;
        for i in 0..50 {
            stalled.push(t);
            t += if i == 25 { 0.7 } else { 0.12 };
        }
        assert_eq!(
            evaluate_quick_window(&stalled, 4, 5.0, 16, 0.03),
            QuickVerdict::Stall
        );
    }
}
