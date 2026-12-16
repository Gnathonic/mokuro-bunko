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

/// The words of a finished benchmark's evidence (`bench_done`'s `outcome`, `reason` and
/// `coverage`; `BenchOp.evidence` 1), shared by the processor that writes them and the
/// library that checks them. The library never takes a processor's word that a search
/// finished: it derives what the row needed from the request it sent and checks the
/// recorded trials ([`evidence::finished`] only names the stops that can end a phase
/// whole).
pub mod evidence {
    pub const COMPLETE: &str = "complete";
    pub const INCOMPLETE: &str = "incomplete";

    /// `coverage`'s phases.
    pub const PRECISION: &str = "precision";
    pub const ENGINE_PLACEMENT: &str = "engine_placement";
    pub const DETECT_PLACEMENT: &str = "detect_placement";
    pub const WIDTH: &str = "width";

    // Why a phase ended. A whole phase:
    /// Every candidate measured on a full window, or would not run here.
    pub const DONE: &str = "done";
    /// Nothing to try for this row on this machine.
    pub const NOT_APPLICABLE: &str = "not_applicable";
    /// The width search: its documented trial cap ended it.
    pub const TRIAL_CAP: &str = "trial_cap";
    /// The width search: nothing on the road can be widened (one trial).
    pub const NOT_TUNABLE: &str = "not_tunable";
    // A cut one:
    /// The search's time ran out first.
    pub const DEADLINE: &str = "deadline";
    /// A trial's window was shorter than the target.
    pub const SHORT_WINDOW: &str = "short_window";
    /// A page failed inside a trial.
    pub const FAILED_PAGES: &str = "failed_pages";
    /// A trial measured no rate (no span between its pages).
    pub const NO_RATE: &str = "no_rate";
    /// A candidate loaded, then its measurement failed.
    pub const MEASUREMENT_FAILED: &str = "measurement_failed";
    /// A candidate on a GPU could not be shown warm (its first pass over the sample
    /// did not end, or not enough came after it, within the bound): what it measured
    /// is the GPU library's one-time work, not its speed.
    pub const NOT_WARM: &str = "not_warm";
    /// The runner did not say what it ran (its format or device), so no trial of it
    /// can be credited.
    pub const UNVERIFIED: &str = "unverified";
    /// An earlier phase ended the search before this one.
    pub const NOT_REACHED: &str = "not_reached";

    /// A phase that ended this way covered everything it had to.
    pub fn finished(stop: &str) -> bool {
        matches!(stop, DONE | NOT_APPLICABLE | TRIAL_CAP | NOT_TUNABLE)
    }
}

/// What a full search of a row has to try, decided the same way by the processor that
/// runs it and by the library that checks its result: the formats of the precision
/// phase and the two sides of each placement phase, from the row, the catalog and
/// where the first load put each stage.
pub mod phases {
    use std::collections::BTreeMap;

    use crate::precision as policy;

    /// A catalog device's formats, as [`row_precision_candidates`] reads them.
    #[derive(Debug, Clone, Copy)]
    pub struct DeviceFormats<'a> {
        pub formats: &'a [String],
        pub format_engines: &'a BTreeMap<String, Vec<String>>,
        pub provider: Option<&'a str>,
        pub arch: Option<&'a str>,
    }

    /// The formats `device` (None: a device the catalog does not list, fp32 only) runs
    /// a row of `engine` in precision `mode` at, as the machine reports it
    /// (`policy::device_formats`: bf16 only where native for the auto modes; a format
    /// only some engines run there counts for those only).
    pub fn row_device_formats(
        engine: &str,
        mode: &str,
        device: Option<DeviceFormats<'_>>,
    ) -> std::collections::BTreeSet<String> {
        match device {
            Some(d) => policy::device_formats(
                mode,
                &policy::formats_for_engine(d.formats, d.format_engines, Some(engine)),
                d.provider.or(Some("cpu")),
                d.arch,
            ),
            None => std::collections::BTreeSet::from([policy::FP32.to_string()]),
        }
    }

    /// The precision candidates a row of `engine` in precision `mode` tries on `device`
    /// (empty: nothing to try): what its mode can resolve to there, when that needs a
    /// benchmark (balanced/speed with more than one, or another backend of the format).
    pub fn row_precision_candidates(
        engine: &str,
        mode: &str,
        device: Option<DeviceFormats<'_>>,
    ) -> Vec<String> {
        if !policy::is_precision_engine(engine) {
            return Vec::new();
        }
        let mode = policy::normalize_mode(Some(mode)).unwrap_or(policy::DEFAULT_MODE);
        let formats = row_device_formats(engine, mode, device);
        let usable = policy::resolve_mode(engine, mode, Some(&formats), None, "").usable;
        if policy::needs_bench(mode, &usable) {
            usable
        } else {
            Vec::new()
        }
    }

    fn unpinned(asked: Option<&str>) -> bool {
        asked.is_none_or(|a| a.is_empty() || a == "auto")
    }

    /// The engine-stage placements a benchmark tries for this row: `[placed, "cpu"]` for
    /// a text-box recognizer (charspot-small, nar-small) that the engines `placed` on a
    /// GPU while the row left its engine stage unpinned (`asked` None or `auto`: a
    /// benchmark keeps the row's device pins), else none. On the CPU a text-box
    /// recognizer is a pool over every core, so a weak card can be slower than the host
    /// it sits in.
    pub fn engine_candidates(engine: &str, asked: Option<&str>, placed: &str) -> Vec<String> {
        let textbox = matches!(engine, "charspot-small" | "nar-small");
        if textbox && unpinned(asked) && placed.starts_with("gpu") {
            vec![placed.to_string(), "cpu".to_string()]
        } else {
            Vec::new()
        }
    }

    /// The detect-stage placements a benchmark tries for this row: `[placed, "cpu"]` for
    /// the AnimeText block detector (`animetext-blocks`) that the engines `placed` on a
    /// GPU while the row left its detect stage unpinned, else none. A weak card beside a
    /// busy engine can detect slower than the host's cores.
    pub fn detect_candidates(detector: &str, asked: Option<&str>, placed: &str) -> Vec<String> {
        if detector == "animetext-blocks" && unpinned(asked) && placed.starts_with("gpu") {
            vec![placed.to_string(), "cpu".to_string()]
        } else {
            Vec::new()
        }
    }

    /// Whether the CPU side of a placement phase wins: the GPU keeps a tie within
    /// [`policy::PRECISION_TIE`] (5%), as the more accurate format does in
    /// `pick_precision`.
    pub fn cpu_beats_gpu(gpu_pps: f64, cpu_pps: f64) -> bool {
        gpu_pps < cpu_pps * (1.0 - policy::PRECISION_TIE)
    }
}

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

/// A candidate that has just met its GPU at its format is judged cold when the pages
/// after its first complete pass over the sample come out faster than the pages of that
/// pass (after the fill) by more than this. A GPU library that searches kernels per
/// input shape (MIOpen on ROCm) makes the first pass several times slower than the
/// next, one whose cache was warm makes them alike: the two halves differ only by
/// which sample pages they hold.
pub const BENCH_WARM_GAIN: f64 = 0.5;
/// The pages after the first pass a warm or cold judgement needs at least.
pub const BENCH_WARM_PAGES: usize = MIN_PAGES as usize;
/// How long a candidate may take to finish its first pass over the sample, from its
/// first page: past it, it cannot be shown warm and its trial decides nothing.
pub const BENCH_WARM_LIMIT_SECONDS: f64 = 300.0;

/// Whether a trial's pages were measured warm, judged on its emissions so far
/// ([`warmth`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Warmth {
    /// The first pass has not ended, or too few pages came after it.
    Measuring,
    /// The first pass ran as fast as what followed: the window is the ordinary one.
    Warm { first_pass: f64, after: f64 },
    /// The first pass was slower than what followed by more than [`BENCH_WARM_GAIN`]:
    /// the window starts at `from` (the page that ended the first pass).
    Cold {
        from: usize,
        first_pass: f64,
        after: f64,
    },
}

/// Where the trial's first complete pass over the sample ended: the index of the page
/// that completed the first volume fed (`volumes[i]` is the volume, a pass over the
/// sample, page `i` came from). None until every page of that volume came out.
pub fn first_pass_end(volumes: &[usize], pages: usize) -> Option<usize> {
    let first = *volumes.first()?;
    let mut seen = 0usize;
    for (i, v) in volumes.iter().enumerate() {
        if *v == first {
            seen += 1;
            if seen >= pages.max(1) {
                return Some(i);
            }
        }
    }
    None
}

/// `(M - 1) / span` over `emissions` (None: fewer than two, or no span).
fn rate_of(emissions: &[f64]) -> Option<f64> {
    let (first, last) = (emissions.first()?, emissions.last()?);
    let span = last - first;
    (emissions.len() > 1 && span > 0.0).then(|| (emissions.len() - 1) as f64 / span)
}

/// Judge a trial's emissions (`volumes`: the pass each came from) on a sample of `pages`
/// pages whose first `fill` emissions are pipeline fill. The first pass (after the fill)
/// against the pages from its end on: once [`BENCH_WARM_PAGES`] came after it, the
/// candidate is warm when they run no more than [`BENCH_WARM_GAIN`] faster than it did,
/// cold otherwise (a first pass with no rate of its own is not shown warm).
pub fn warmth(emissions: &[f64], volumes: &[usize], pages: usize, fill: usize) -> Warmth {
    let Some(end) = first_pass_end(volumes, pages) else {
        return Warmth::Measuring;
    };
    let after = &emissions[end.min(emissions.len())..];
    if after.len() <= BENCH_WARM_PAGES {
        return Warmth::Measuring;
    }
    let Some(after_rate) = rate_of(after) else {
        return Warmth::Measuring;
    };
    let pass = &emissions[fill.min(end)..=end.min(emissions.len().saturating_sub(1))];
    match rate_of(pass) {
        Some(first) if after_rate <= first * (1.0 + BENCH_WARM_GAIN) => Warmth::Warm {
            first_pass: first,
            after: after_rate,
        },
        first => Warmth::Cold {
            from: end,
            first_pass: first.unwrap_or(0.0),
            after: after_rate,
        },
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

    /// The first pass ends at the page that completes the first volume fed, whatever
    /// the second volume let out meanwhile.
    #[test]
    fn the_first_pass_ends_with_the_first_volumes_last_page() {
        assert_eq!(first_pass_end(&[], 4), None);
        assert_eq!(first_pass_end(&[7, 7, 7], 4), None);
        assert_eq!(first_pass_end(&[7, 7, 7, 7, 8], 4), Some(3));
        // Two volumes overlapping: the second's pages come out between the first's.
        assert_eq!(first_pass_end(&[7, 7, 8, 7, 8, 7, 8], 4), Some(5));
    }

    /// A cold card: 16 pages a second slow in the first pass (1 p/s), fast after it
    /// (10 p/s). The window must start at the end of the first pass. A warm one (both
    /// alike, or within the gain) keeps the ordinary window.
    #[test]
    fn a_first_pass_much_slower_than_the_next_is_cold() {
        let pages = 16;
        let fill = bench_fill(pages);
        let mut emissions: Vec<f64> = (0..pages).map(|i| i as f64).collect();
        let end = *emissions.last().unwrap();
        emissions.extend((1..=20).map(|i| end + i as f64 * 0.1));
        let volumes: Vec<usize> = (0..emissions.len())
            .map(|i| if i < pages { 1 } else { 2 })
            .collect();
        match warmth(&emissions, &volumes, pages, fill) {
            Warmth::Cold {
                from,
                first_pass,
                after,
            } => {
                assert_eq!(from, pages - 1);
                assert!((first_pass - 1.0).abs() < 1e-9, "{first_pass}");
                assert!((after - 10.0).abs() < 1e-6, "{after}");
            }
            other => panic!("{other:?}"),
        }
        // Not judged before enough pages came after the first pass.
        let short = BENCH_WARM_PAGES;
        assert_eq!(
            warmth(
                &emissions[..pages + short - 1],
                &volumes[..pages + short - 1],
                pages,
                fill
            ),
            Warmth::Measuring
        );
        // Warm: the next pass 30% faster (other pages) is no sign of a cold card.
        let mut warm: Vec<f64> = (0..pages).map(|i| i as f64 * 0.13).collect();
        let end = *warm.last().unwrap();
        warm.extend((1..=20).map(|i| end + i as f64 * 0.1));
        assert!(matches!(
            warmth(&warm, &volumes, pages, fill),
            Warmth::Warm { .. }
        ));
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
}
