//! Benchmarks: measure one generation row on THIS machine, on pages sampled from the
//! library (0.5.2 `engine_runner.py --bench` and the processor bridge's `_run_bench`;
//! spec ocr-generations-bench §6).
//!
//! The library packs the sample and sends a `bench` op; this module answers with
//! `bench_ready`, `bench_progress`…, `bench_trial`… and `bench_done` (or `fatal`), and
//! the hub ends every benchmark with `exit`. It runs the real pipeline — the same
//! [`PagePipeline::open`] / [`VolumeRunner::run_volume`] a session uses — so every
//! number is the engines' own on this hardware:
//!
//! 1. load the row once (its pools' widths and capacities stripped: a benchmark starts
//!    from the derived widths and measures the machine, not the hand-tuning; its device
//!    pins kept), warm up on the first pages (discarded; "first page after X s" is the
//!    only figure the model load appears in);
//! 2. for a balanced/speed row with more than one candidate format on the model's
//!    device, one trial per candidate on the same sample, the fastest winning (a 5% tie
//!    goes to the more accurate);
//! 3. for a text-box row (charspot-small, nar-small) whose engine stage the engines put
//!    on a GPU and the row did not pin, one trial with the engine stage on the CPU (its
//!    pool at its own derived widths): the faster placement wins, the GPU keeping a 5%
//!    tie, and the width search starts from the winner. The text is the same on either
//!    device, so this only picks where it is read;
//! 4. likewise for a row on the AnimeText block detector whose detect stage the engines
//!    put on a GPU and the row did not pin: one trial with the detect stage on the CPU,
//!    after the engine's placement settled, the GPU keeping a 5% tie (the blocks are the
//!    same either way);
//! 5. the width search: widen the stage the pipeline's own verdict names while it pays
//!    (≥ 3%), then give back what is not used while throughput holds (within 1% of the
//!    peak); at most 8 trials (+ the precision and placement phases) and 900 s;
//! 6. every trial re-feeds the sample as one continuous run until its measured window
//!    is ≥ 20 s (or 8 feeds), and the rate is `(M - 1) / (t_last - t_first)` over the
//!    page emissions after the pipeline fill — never a stopwatch around anything.
//!
//! What 0.7 does differently, because the engines are in-process: a width or a format
//! is a new [`VolumeRunner`] (the recognizer of an unchanged format is shared, so only
//! the stage threads are rebuilt), a format is a compiled package rather than a cast of
//! an fp32 master, and the detector placement search finds nothing to try beyond step
//! 4 (the PP-OCR detector runs on the CPU only, as in 0.5.2). The busy percentages are sampled here,
//! where the work happens, and stamped on each trial (the bridge's behaviour in 0.5.2).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_proto::{BENCH_EVIDENCE, BENCH_QUICK, BenchOp, Catalog, Event, HostInfo, RowSpec};
use bunko_sched::bench::phases::{cpu_beats_gpu, detect_candidates, engine_candidates};
use bunko_sched::bench::{
    BENCH_BUDGET_SECONDS, BENCH_GAIN, BENCH_HOLD, BENCH_MAX_PASSES, BENCH_MAX_TRIALS,
    BENCH_PROGRESS_INTERVAL, BENCH_WARM_LIMIT_SECONDS, BENCH_WARMUP_PAGES, BenchWindow,
    WindowRules, bench_fill, bench_window, challenger_bound, evidence, phases, sized_repeat,
};
use bunko_sched::congestion::{summarize, widen_target};
use bunko_sched::precision as policy;
use bunko_sched::py::{float_value, round_int, round_to};
use bunko_sched::quick::{
    ESTIMATE, QUICK_TARGET_SECONDS, QuickVerdict, quick_cutoff, quick_decided_len, quick_verdict,
    reason as quick_reason,
};
use bunko_sched::rate::{Clock, SystemClock};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::pipeline::{
    CancelToken, PagePipeline, PageProgress, PipelineReport, ReadyInfo, RunError, VolumeMeta,
    VolumeRunner,
};
use crate::utilization::{Sampler, device_index, peak_rss_mb};

/// The numbers a benchmark runs by (0.5.2's constants). Tests shrink them.
#[derive(Debug, Clone)]
pub struct BenchConfig {
    /// Width-search trials (the precision phase adds its own).
    pub max_trials: usize,
    /// The search stops starting trials after this.
    pub budget: Duration,
    /// Pages thrown away before the first trial.
    pub warmup_pages: usize,
    /// `bench_progress` events are at least this far apart.
    pub progress_interval: Duration,
    /// Feeds a trial may take to fill its window.
    pub max_passes: usize,
    pub rules: WindowRules,
    /// The utilisation sampler's tick.
    pub sample_interval: Duration,
    /// OCR jobs that share this host (the processor's sessions): the host's worker
    /// budget, the ceiling of every pooled stage, is split between them.
    pub jobs: usize,
    /// The host's worker budget as given (tests); None: from the cores and `jobs`.
    pub workers_budget: Option<u32>,
    /// What a benchmark reads the time off (page instants, the budget, progress
    /// pacing); None: the real monotonic clock. Tests drive it by hand.
    pub clock: Option<BenchClock>,
    /// How long the pass a candidate new to the benchmark reads untimed may take, from
    /// its first page (or its start, when no page comes) ([`BENCH_WARM_LIMIT_SECONDS`]):
    /// the candidate in place's bound, and the most a challenger's may be
    /// ([`challenger_bound`]).
    pub warm_limit: Duration,
    /// How often a watcher reads the clock while a feed runs (a quick window's limit,
    /// the untimed pass's bound); None: no watcher (a test that must see the refill
    /// guard, or the bound read at each page, work alone).
    #[doc(hidden)]
    pub quick_watch: Option<Duration>,
    /// Tests: in every feed with a quick window, the worker thread of this index
    /// (0-based) fails to start, as on a host out of threads.
    #[doc(hidden)]
    pub fail_worker_spawn: Option<usize>,
}

/// The clock of [`BenchConfig::clock`].
#[derive(Clone)]
pub struct BenchClock(pub Arc<dyn Clock>);

impl std::fmt::Debug for BenchClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BenchClock")
    }
}

impl Default for BenchConfig {
    fn default() -> Self {
        BenchConfig {
            max_trials: BENCH_MAX_TRIALS,
            budget: Duration::from_secs_f64(BENCH_BUDGET_SECONDS),
            warmup_pages: BENCH_WARMUP_PAGES,
            progress_interval: Duration::from_secs_f64(BENCH_PROGRESS_INTERVAL),
            max_passes: BENCH_MAX_PASSES,
            rules: WindowRules::default(),
            sample_interval: Duration::from_secs(1),
            jobs: 1,
            workers_budget: None,
            clock: None,
            warm_limit: Duration::from_secs_f64(BENCH_WARM_LIMIT_SECONDS),
            quick_watch: Some(QUICK_WATCH),
            fail_worker_spawn: None,
        }
    }
}

/// Why a benchmark stopped without a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchAbort {
    Cancelled,
    /// Said as `fatal{error}`.
    Fatal(String),
}

/// Image members of the sample, in reading order.
pub fn sample_pages(archive: &Path) -> Result<Vec<String>, String> {
    let file = std::fs::File::open(archive)
        .map_err(|e| format!("could not open the benchmark sample: {e}"))?;
    let zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| format!("the benchmark sample is not a zip: {e}"))?;
    // A name the zip crate cannot decode is not a page.
    let mut names: Vec<String> = zip
        .file_names()
        .filter_map(Result::ok)
        .filter(|n| !n.ends_with('/'))
        .filter(|n| {
            let lower = n.to_ascii_lowercase();
            [
                ".jpg", ".jpeg", ".png", ".webp", ".bmp", ".gif", ".tif", ".tiff", ".jxl",
            ]
            .iter()
            .any(|s| lower.ends_with(s))
        })
        .map(|n| n.into_owned())
        .collect();
    names.sort_by(|a, b| bunko_sched::job_order::natural_cmp(a, b));
    Ok(names)
}

/// The first `count` pages of the sample as an archive of their own (the warm-up).
fn write_prefix(sample: &Path, pages: &[String], out: &Path) -> Result<(), String> {
    let file = std::fs::File::open(sample).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file)).map_err(|e| e.to_string())?;
    let target = std::fs::File::create(out).map_err(|e| e.to_string())?;
    let mut writer = zip::ZipWriter::new(std::io::BufWriter::new(target));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for name in pages {
        let mut member = zip.by_name(name).map_err(|e| e.to_string())?;
        writer
            .start_file(name.as_str(), options)
            .map_err(|e| e.to_string())?;
        std::io::copy(&mut member, &mut writer).map_err(|e| e.to_string())?;
    }
    writer
        .finish()
        .map_err(|e| e.to_string())?
        .flush()
        .map_err(|e| e.to_string())
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_string())
}

/// Name the benchmark modes this build runs beside the full search in what it says
/// about its host (`HostInfo.bench_modes`): a library asks for the quick first estimate
/// only from a processor that names it.
pub fn announce(host: &mut HostInfo) {
    if !host.bench_modes.iter().any(|m| m == BENCH_QUICK) {
        host.bench_modes.push(BENCH_QUICK.to_string());
    }
}

fn r3(x: f64) -> Value {
    float_value(round_to(x, 3))
}

fn r4(x: f64) -> Value {
    float_value(round_to(x, 4))
}

/// This session's share of the host in pooled workers, as the engines plan it
/// (`bunko-engines` `plan::host_worker_budget`): the workers whose shared PP-OCR
/// session (4 threads, 2 more per extra worker) fits in the job's share of the logical
/// CPUs after 2 kept for the engine's host thread, the post stage and the feeder.
pub fn host_worker_budget(logical_cpus: usize, jobs: usize) -> u32 {
    let share = logical_cpus / jobs.max(1);
    let spare = share.saturating_sub(2 + 4);
    (spare / 2 + 1).max(1) as u32
}

/// The widest a stage may be widened to when the engine does not say
/// ([`VolumeRunner::width_ceilings`]), mirroring the engines' planner: a pooled CPU
/// stage up to the host budget (at most 8, 4 on the ppocr-manga road as 0.5.2); the
/// device-bound engine stage up to 8 threads over its one session on a GPU (and the
/// budget), 1 on the CPU; the engine stage of a text-box recognizer (charspot-small,
/// nar-small) on the CPU, workers over one shared session, up to the job's physical
/// cores, which on an SMT host is the budget plus 2 (the budget counts two logical CPUs
/// a worker past the first 6); a stage on a GPU that is not device-bound (the AnimeText
/// detect stage, workers over one detector on the card) up to 4 (and the budget). Never
/// below what the engines derived themselves.
pub fn estimated_ceiling(
    stage: Option<&crate::pipeline::StageReport>,
    engine: &str,
    budget: u32,
    derived: u32,
) -> u32 {
    ceiling_on(stage, engine, budget, derived, physical_cpu_count())
}

/// [`estimated_ceiling`] on a host of `physical` cores.
fn ceiling_on(
    stage: Option<&crate::pipeline::StageReport>,
    engine: &str,
    budget: u32,
    derived: u32,
    physical: usize,
) -> u32 {
    let pooled_cap = if engine == "ppocr-manga" { 4 } else { 8 };
    let textbox = matches!(engine, "charspot-small" | "nar-small");
    let ceiling = match stage {
        Some(s) if s.device_bound => {
            if s.device.starts_with("gpu") {
                budget.min(8)
            } else {
                1
            }
        }
        Some(s) if s.device.starts_with("gpu") => budget.min(4),
        Some(s) if textbox && s.key == "engine" => (budget + 2).min(physical.max(1) as u32),
        _ => budget.min(pooled_cap),
    };
    ceiling.max(derived).max(1)
}

/// A narrowing step measured at `rate` against the `peak` so far: `Some(new peak)`
/// when it holds (within [`BENCH_HOLD`] of the peak; a faster one raises it), `None`
/// when it costs more than that.
fn narrowing_holds(rate: f64, peak: f64) -> Option<f64> {
    (rate >= peak * (1.0 - BENCH_HOLD)).then_some(rate.max(peak))
}

/// Logical CPUs (SMT threads included).
pub fn logical_cpu_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Physical cores (0.5.2 sized pools on those, not on SMT threads).
pub fn physical_cpu_count() -> usize {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    #[cfg(target_os = "linux")]
    {
        let mut cores = BTreeSet::new();
        if let Ok(dir) = std::fs::read_dir("/sys/devices/system/cpu") {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(n) = name.strip_prefix("cpu") else {
                    continue;
                };
                if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                let topo = entry.path().join("topology");
                let read = |f: &str| {
                    std::fs::read_to_string(topo.join(f))
                        .ok()
                        .map(|s| s.trim().to_string())
                };
                if let (Some(pkg), Some(core)) = (read("physical_package_id"), read("core_id")) {
                    cores.insert((pkg, core));
                }
            }
        }
        if !cores.is_empty() && cores.len() <= logical {
            return cores.len();
        }
    }
    logical
}

/// One trial: one set of widths (and one format) measured over the sample.
#[derive(Debug, Clone)]
struct Trial {
    n: usize,
    note: String,
    stage_workers: Map<String, Value>,
    queue_capacity: Map<String, Value>,
    stage_device: Map<String, Value>,
    seconds: f64,
    window: BenchWindow,
    accepted: bool,
    verdict: Option<String>,
    bottleneck: Option<String>,
    stages: Vec<Value>,
    queues: Vec<Value>,
    /// The full reading (`summarize`), for the search; never sent.
    reading: Option<Map<String, Value>>,
    precision: Option<String>,
    gpu_busy_pct: Option<f64>,
    cpu_busy_pct: Option<f64>,
    /// Pages that left the pipeline failed (or a pass that failed whole), counted where
    /// they happened: a cancel at a full window cannot hide them.
    failed_pages: usize,
    /// The search's time ran out between this trial's feeds: a refill it needed never
    /// ran.
    cut_by_deadline: bool,
    /// The format the runner read at by the end of the window, when that was no longer
    /// the one it opened with ([`VolumeRunner::precision_now`]).
    changed_to: Option<String>,
    /// Its runner was opened with a plain format naming another runtime than the one
    /// the benchmark took with the catalog: its name is not its reader's.
    renamed: bool,
    /// The pass over the sample it read untimed first, its GPU side being new to the
    /// benchmark ([`BenchRun::measure`]); None: it read none.
    untimed: Option<UntimedPass>,
}

/// The pass over the sample a candidate whose GPU side is new to the benchmark reads
/// before it is measured: never timed, here only to say what it took.
#[derive(Debug, Clone, Copy, PartialEq)]
struct UntimedPass {
    /// Pages that came out of it.
    pages: usize,
    /// Pages the runner announced for it.
    announced: usize,
    /// From its start to its last page (or to where it was stopped).
    seconds: f64,
    /// Its bound went by before its announced last page came, and nothing else went
    /// wrong in the pass: the trial decides nothing (the candidate in place), or is not
    /// adopted (a challenger), unless a check before it in [`Trial::undecidable`] (a
    /// changed runtime, say) decides otherwise.
    not_warm: bool,
    /// It ended short of its announced pages without its bound going by (a volume
    /// that failed, a runner that stopped): a failed measurement.
    failed: bool,
    /// Its bound, from its first page: [`BenchConfig::warm_limit`] for the candidate in
    /// place, [`challenger_bound`] for a challenger.
    bound: f64,
    /// It is a challenger's ([`BenchRun::challenge`]): past its bound it is not adopted,
    /// and the candidate in place stays.
    challenger: bool,
}

impl Trial {
    fn pages_per_second(&self) -> f64 {
        self.window.pages_per_second
    }

    fn short_window(&self) -> bool {
        self.window.short_window
    }

    /// Why this trial cannot decide anything (None: it can): only a full `target`
    /// window, with a finite positive rate, no failed page and no cut, is evidence.
    fn undecidable(&self, target: f64) -> Option<&'static str> {
        let rate = self.pages_per_second();
        if self.cut_by_deadline {
            Some(evidence::DEADLINE)
        } else if self.changed_to.is_some() || self.renamed {
            Some(evidence::UNVERIFIED)
        } else if self.failed_pages > 0 {
            Some(evidence::FAILED_PAGES)
        } else if self.untimed.as_ref().is_some_and(|u| u.failed) {
            Some(evidence::MEASUREMENT_FAILED)
        } else if let Some(u) = self.untimed.as_ref().filter(|u| u.not_warm) {
            Some(if u.challenger {
                evidence::NOT_ADOPTED
            } else {
                evidence::NOT_WARM
            })
        } else if !rate.is_finite() || rate <= 0.0 || self.window.pages_measured < 2 {
            Some(evidence::NO_RATE)
        } else if self.short_window() || self.window.window_seconds < target {
            Some(evidence::SHORT_WINDOW)
        } else {
            None
        }
    }

    /// A challenger not shown warm within its bound, by the one ordered verdict: never a
    /// candidate in place, nor a pass that went wrong otherwise (failed, or read at
    /// another runtime). The window's target plays no part before that check.
    fn not_adopted(&self) -> bool {
        self.undecidable(f64::INFINITY) == Some(evidence::NOT_ADOPTED)
    }

    /// `BenchTrial.as_dict()` plus the busy percentages, in 0.5.2's key order.
    fn to_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("n".into(), json!(self.n));
        m.insert("note".into(), json!(self.note));
        m.insert(
            "stage_workers".into(),
            Value::Object(self.stage_workers.clone()),
        );
        m.insert(
            "queue_capacity".into(),
            Value::Object(self.queue_capacity.clone()),
        );
        m.insert(
            "stage_device".into(),
            Value::Object(self.stage_device.clone()),
        );
        m.insert("seconds".into(), r3(self.seconds));
        m.insert("pages_per_second".into(), r4(self.pages_per_second()));
        m.extend(self.window.to_map());
        m.insert("accepted".into(), json!(self.accepted));
        m.insert("verdict".into(), json!(self.verdict));
        m.insert("bottleneck".into(), json!(self.bottleneck));
        m.insert("stages".into(), Value::Array(self.stages.clone()));
        m.insert("queues".into(), Value::Array(self.queues.clone()));
        if let Some(p) = &self.precision {
            m.insert("precision".into(), json!(p));
        }
        m.insert(
            "gpu_busy_pct".into(),
            self.gpu_busy_pct.map_or(Value::Null, float_value),
        );
        m.insert(
            "cpu_busy_pct".into(),
            self.cpu_busy_pct.map_or(Value::Null, float_value),
        );
        m.insert("failed_pages".into(), json!(self.failed_pages));
        m.insert("cut_by_deadline".into(), json!(self.cut_by_deadline));
        if let Some(now) = &self.changed_to {
            m.insert("precision_after".into(), json!(now));
        }
        if let Some(u) = &self.untimed {
            m.insert(
                "untimed_pass".into(),
                json!({
                    "pages": u.pages,
                    "seconds": r3(u.seconds),
                    "complete": !u.not_warm && !u.failed,
                    "bound_seconds": r3(u.bound),
                    "role": if u.challenger { "challenger" } else { "in_place" },
                }),
            );
            if self.not_adopted() {
                // Not measured: kept apart from a measured rate of nought.
                m.insert("not_adopted".into(), json!(evidence::NOT_ADOPTED));
            }
        }
        m
    }
}

/// `bench_rows(report)`: a trial's stage and queue rows, read the way the queue page
/// reads a run (`summarize`).
fn bench_rows(report: &PipelineReport) -> (Vec<Value>, Vec<Value>, Option<Map<String, Value>>) {
    let summary = summarize(&report.to_value());
    let pct = |row: &Map<String, Value>, key: &str| {
        round_int(row.get(key).and_then(Value::as_f64).unwrap_or(0.0))
    };
    let stages = summary
        .as_ref()
        .and_then(|s| s.get("stages"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_object)
                .map(|row| {
                    json!({
                        "key": row.get("key").cloned().unwrap_or(Value::Null),
                        "workers": row.get("workers").cloned().unwrap_or(Value::Null),
                        "busy_pct": pct(row, "busy_pct"),
                        "starved_pct": pct(row, "starved_pct"),
                        "blocked_pct": pct(row, "blocked_pct"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let queues = report
        .queues
        .iter()
        .map(|q| {
            json!({
                "name": q.name,
                "capacity": q.capacity,
                "mean_depth": float_value(round_to(q.mean_depth, 2)),
                "max_depth": q.max_depth,
            })
        })
        .collect();
    (stages, queues, summary)
}

/// A loaded session at one set of widths.
struct Loaded {
    runner: Box<dyn VolumeRunner>,
    ready: ReadyInfo,
    /// The widths this runner was asked for (the derivation's for the first one).
    widths: Vec<u32>,
    /// The format it was forced to; None: the row's mode resolved it.
    forced: Option<String>,
    /// Why its plain format names another runtime than the one taken with the catalog
    /// ([`BenchRun::runtimes`]); None: the same one.
    renamed: Option<String>,
}

/// What one candidate phase covered (`coverage.precision`, `.engine_placement` and
/// `.detect_placement` of `bench_done`).
#[derive(Debug, Clone)]
struct PhaseCoverage {
    required: bool,
    /// Its candidates, in order.
    expected: Vec<String>,
    /// Measured on a full window.
    completed: Vec<String>,
    /// Would not run here: would not load, or the engines ran something else for it.
    unavailable: Vec<String>,
    /// Challengers that did not finish their untimed pass within their bound
    /// ([`evidence::NOT_ADOPTED`]): not measured, and the candidate in place stayed.
    not_adopted: Vec<String>,
    /// How it ended ([`evidence`]).
    stop: &'static str,
}

impl PhaseCoverage {
    fn of(expected: &[String]) -> Self {
        PhaseCoverage {
            required: !expected.is_empty(),
            expected: expected.to_vec(),
            completed: Vec::new(),
            unavailable: Vec::new(),
            not_adopted: Vec::new(),
            stop: if expected.is_empty() {
                evidence::NOT_APPLICABLE
            } else {
                evidence::NOT_REACHED
            },
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "required": self.required,
            "expected": self.expected,
            "completed": self.completed,
            "unavailable": self.unavailable,
            "not_adopted": self.not_adopted,
            "stop": self.stop,
        })
    }
}

/// What the width search covered (`coverage.width`).
#[derive(Debug, Clone)]
struct WidthCoverage {
    required: bool,
    /// A width other than the derivation was measured.
    performed: bool,
    stop: &'static str,
    /// The stages a full-window comparison of two widths, everything else equal,
    /// decided. A width the runner would not run is never one.
    searched_keys: Vec<String>,
}

impl WidthCoverage {
    fn searched(&mut self, key: &str) {
        if !self.searched_keys.iter().any(|k| k == key) {
            self.searched_keys.push(key.to_string());
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "required": self.required,
            "performed": self.performed,
            "stop": self.stop,
            "searched_keys": self.searched_keys,
        })
    }
}

/// A trial that was asked for: measured, or never fed.
enum Trialed {
    /// Measured: its index.
    Measured(usize),
    /// The search's time ran out before its first feed (opening it took the rest).
    Deadline,
    /// The runner would not run the widths asked for (it opened at others, or has no
    /// such stage to vary): nothing was fed.
    Clamped,
}

/// One trial's measurement.
struct Measured {
    seconds: f64,
    window: BenchWindow,
    report: PipelineReport,
    failed_pages: usize,
    cut_by_deadline: bool,
    untimed: Option<UntimedPass>,
    /// The GPU stages its untimed pass warmed ([`BenchRun::new_gpu_config`]).
    warmed: Vec<String>,
}

/// Whether a feed has measured enough, judged on every page so far (its own and the
/// earlier feeds' of the same window).
type StopWhen<'a> = dyn Fn(&[f64]) -> bool + Sync + 'a;

/// A feed's worker thread, counted while it runs (the quick window's watcher stops
/// when none is left).
struct Running<'a>(&'a AtomicUsize);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How often the quick window's watcher reads the clock while a feed runs.
const QUICK_WATCH: Duration = Duration::from_millis(10);

/// One feed: `(wall seconds, emissions, failed pages)`, and the volume (sample pass)
/// each emission came from.
struct Fed {
    seconds: f64,
    emissions: Vec<f64>,
    volumes: Vec<usize>,
    failed_pages: usize,
    /// Volumes it started (none: stopped before any work, a refill past the limit).
    started: usize,
    /// Pages its volumes said they hold (`Started`), summed: the runner's own count.
    announced_pages: usize,
    /// It ran under a bound and went past it before its announced last page came
    /// (latched: [`BenchRun::feed`]).
    past_bound: bool,
    /// It ran under a bound and its announced last page came within it (latched when
    /// that page came: clean-up after it cannot undo it).
    settled: bool,
    /// When it went past its bound, from its start.
    expired_after: Option<f64>,
}

/// A quick estimate as measured: the verdict, the feeds it took, and what the window
/// held when it was decided ([`quick_measured`]), for the log and `bench_done`.
struct QuickRun {
    verdict: QuickVerdict,
    feeds: usize,
    measured: Map<String, Value>,
}

impl QuickRun {
    /// Decided before anything was fed.
    fn nothing(why: &'static str) -> QuickRun {
        QuickRun {
            verdict: QuickVerdict::NoEstimate(why),
            feeds: 0,
            measured: quick_measured(&[], &[], 0),
        }
    }
}

/// What a quick window held at its decision, whatever it was: its pages after the
/// fill, its span by the clock, and the feed boundaries inside it (`marks`: indices of
/// each later feed's first page) with their seconds.
fn quick_measured(emissions: &[f64], marks: &[usize], fill: usize) -> Map<String, Value> {
    let measured = emissions.get(fill..).unwrap_or(&[]);
    let span = match (measured.first(), measured.last()) {
        (Some(a), Some(b)) => b - a,
        _ => 0.0,
    };
    let edges: Vec<f64> = marks
        .iter()
        .filter(|m| **m > fill && **m < emissions.len())
        .map(|m| emissions[*m] - emissions[*m - 1])
        .collect();
    let mut m = Map::new();
    m.insert("pages_measured".into(), json!(measured.len()));
    m.insert("window_seconds".into(), r3(span));
    m.insert("boundaries".into(), json!(edges.len()));
    m.insert("boundary_seconds".into(), r3(edges.iter().sum()));
    m
}

/// Everything one benchmark run needs.
pub struct BenchRun<'a> {
    pipeline: &'a dyn PagePipeline,
    op: &'a BenchOp,
    config: &'a BenchConfig,
    cancel: &'a CancelToken,
    say: &'a (dyn Fn(Event) + Sync),
    sample: PathBuf,
    workspace: PathBuf,
    pages: usize,
    clock: Arc<dyn Clock>,
    /// When the benchmark began, on [`Self::clock`]; every instant it reports is
    /// seconds since then.
    origin: f64,
    /// The same moment for the utilisation sampler, which keeps real time.
    origin_instant: Instant,
    /// No trial starts past this, on [`Self::clock`].
    deadline: f64,
    catalog: Catalog,
    /// The runtime a plain format names on each GPU, taken once with the catalog
    /// ([`PagePipeline::bench_catalog`]): every runner is held to it, so one name
    /// means one reader for the whole benchmark.
    runtimes: BTreeMap<String, String>,
    sampler: Option<Sampler>,
    current: Option<Loaded>,
    keys: Vec<String>,
    ceilings: Vec<u32>,
    trials: Vec<Trial>,
    max_trials: usize,
    mode: &'static str,
    /// The format every later runner is forced to once the precision phase settled.
    settled: Option<String>,
    /// What the recognizer runs at (None: the engine fixes its own).
    precision: Option<String>,
    precision_trials: Vec<usize>,
    /// Candidates of the precision phase that would not run here (no compiled package
    /// for this card, or the engines ran another format or device for it): reported at
    /// 0 pages/s, so the library sees every candidate it expects accounted for.
    unrunnable: Vec<String>,
    /// The phase's candidates, in order.
    candidates: Vec<String>,
    precision_why: String,
    /// The engine stage's device every runner opens with (the placement phase's CPU
    /// trial, and every runner after it once the CPU won); None: the row's own.
    engine_device: Option<String>,
    /// The detect stage's device likewise (the detect placement phase).
    detect_device: Option<String>,
    volumes: AtomicUsize,
    /// How many times the last trial fed the sample in its last feed: where the next
    /// trial starts (the rate changes little from one setting to the next, and a feed
    /// stops by itself once its window is full).
    carried: AtomicUsize,
    /// The GPU stages (each with its device and format and those of the stages feeding
    /// it, widths aside) a candidate of this benchmark has read a complete untimed pass
    /// over the sample with ([`Self::new_gpu_config`]): the GPU library has met every
    /// sample shape there.
    warm: BTreeSet<String>,
    /// The bound of the trial about to run when it is a challenger's
    /// ([`Self::challenge`]); None: the candidate in place's, [`BenchConfig::warm_limit`].
    challenge: Option<f64>,
    /// The sample's length as the runner announced it in its last feed (`Started`;
    /// 0: none yet): what a challenger's bound is reckoned on.
    runner_pages: AtomicUsize,
    /// `bench_ready` was said: a later model load is reported as `loading`.
    ready_said: bool,
    /// The phase last reported (`loading` / `measuring`), so each is said once.
    phase_said: Mutex<&'static str>,
    /// Why the search stopped before it finished ([`evidence`]); None while it runs or
    /// once it finished whole. Nothing after it is tried: the result is incomplete.
    cut: Option<&'static str>,
    precision_cov: PhaseCoverage,
    engine_cov: PhaseCoverage,
    detect_cov: PhaseCoverage,
    width_cov: WidthCoverage,
}

impl<'a> BenchRun<'a> {
    pub fn new(
        pipeline: &'a dyn PagePipeline,
        op: &'a BenchOp,
        sample: PathBuf,
        workspace: PathBuf,
        config: &'a BenchConfig,
        cancel: &'a CancelToken,
        say: &'a (dyn Fn(Event) + Sync),
    ) -> BenchRun<'a> {
        let clock: Arc<dyn Clock> = match &config.clock {
            Some(c) => c.0.clone(),
            None => Arc::new(SystemClock::default()),
        };
        let origin = clock.monotonic();
        BenchRun {
            pipeline,
            op,
            config,
            cancel,
            say,
            sample,
            workspace,
            pages: 0,
            clock,
            origin,
            origin_instant: Instant::now(),
            deadline: origin + config.budget.as_secs_f64(),
            catalog: Catalog::default(),
            runtimes: BTreeMap::new(),
            sampler: None,
            current: None,
            keys: Vec::new(),
            ceilings: Vec::new(),
            trials: Vec::new(),
            max_trials: config.max_trials.max(1),
            mode: policy::normalize_mode(Some(&op.spec.precision)).unwrap_or(policy::DEFAULT_MODE),
            settled: None,
            precision: None,
            precision_trials: Vec::new(),
            unrunnable: Vec::new(),
            candidates: Vec::new(),
            precision_why: String::new(),
            engine_device: None,
            detect_device: None,
            volumes: AtomicUsize::new(0),
            carried: AtomicUsize::new(1),
            warm: BTreeSet::new(),
            challenge: None,
            runner_pages: AtomicUsize::new(0),
            ready_said: false,
            phase_said: Mutex::new("loading"),
            cut: None,
            precision_cov: PhaseCoverage::of(&[]),
            engine_cov: PhaseCoverage::of(&[]),
            detect_cov: PhaseCoverage::of(&[]),
            width_cov: WidthCoverage {
                required: false,
                performed: false,
                stop: evidence::NOT_APPLICABLE,
                searched_keys: Vec::new(),
            },
        }
    }

    /// The search's budget: the processor's own, or less when the library bounds it.
    fn budget(&self) -> Duration {
        match self.op.budget_seconds {
            Some(s) if s.is_finite() && s > 0.0 => {
                self.config.budget.min(Duration::from_secs_f64(s))
            }
            _ => self.config.budget,
        }
    }

    fn emit(&self, event: Event) {
        (self.say)(event);
    }

    fn bid(&self) -> String {
        self.op.bid.clone()
    }

    /// The quick first estimate ([`bunko_sched::quick`]), not the full search.
    fn quick(&self) -> bool {
        self.op.mode.as_deref() == Some(BENCH_QUICK)
    }

    fn since_origin(&self) -> f64 {
        self.clock.monotonic() - self.origin
    }

    fn deadline_passed(&self) -> bool {
        self.clock.monotonic() >= self.deadline
    }

    /// The trial cap or the deadline, before a width trial starts: the cap first, so a
    /// last permitted trial that ends past the deadline still ends the search whole.
    fn trial_stop(&self) -> Option<&'static str> {
        if self.trials.len() >= self.max_trials {
            Some(evidence::TRIAL_CAP)
        } else if self.deadline_passed() {
            Some(evidence::DEADLINE)
        } else {
            None
        }
    }

    /// The search stops here, short of finishing: the first reason stands.
    fn stop_short(&mut self, why: &'static str) {
        if self.cut.is_none() {
            tracing::info!(
                "benchmark {}: the search stops short ({why}); its result is incomplete",
                self.op.bid
            );
            self.cut = Some(why);
        }
    }

    fn check(&self) -> Result<(), BenchAbort> {
        if self.cancel.is_cancelled() {
            Err(BenchAbort::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Say where the run is (`loading` a model or `measuring` a trial) when that
    /// changes, after `bench_ready`: the library's watchdog judges silence by it.
    fn emit_phase(&self, phase: &'static str) {
        if !self.ready_said {
            return;
        }
        {
            let mut said = self.phase_said.lock();
            if *said == phase {
                return;
            }
            *said = phase;
        }
        let mut detail = Map::new();
        detail.insert("phase".into(), json!(phase));
        self.emit(Event::BenchProgress {
            bid: self.bid(),
            detail,
        });
    }

    fn map(&self, widths: &[u32]) -> Map<String, Value> {
        self.keys
            .iter()
            .zip(widths)
            .map(|(k, w)| (k.clone(), json!(w)))
            .collect()
    }

    /// The row as one trial runs it.
    fn spec_for(&self, widths: Option<&[u32]>, precision: Option<&str>) -> RowSpec {
        if self.quick() {
            // The row as the machine runs it now: its pools, its devices and its pick.
            return self.op.spec.clone();
        }
        let mut spec = self.op.spec.clone();
        spec.precision_pick = None;
        spec.precision_why.clear();
        if !self.op.precision_only {
            // `open_bench`: never the row's widths or capacities, always its devices.
            spec.pools.stage_workers.clear();
            spec.pools.queue_capacity.clear();
        }
        if let Some(widths) = widths {
            spec.pools.stage_workers = self
                .keys
                .iter()
                .cloned()
                .zip(widths.iter().copied())
                .collect();
        }
        if let Some(p) = precision {
            apply_format(&mut spec, p);
        }
        if let Some(device) = &self.engine_device {
            spec.pools
                .stage_device
                .insert("engine".to_string(), device.clone());
        }
        if let Some(device) = &self.detect_device {
            spec.pools
                .stage_device
                .insert("detect".to_string(), device.clone());
        }
        spec
    }

    fn open(&self, widths: Option<&[u32]>, precision: Option<&str>) -> Result<Loaded, String> {
        self.emit_phase("loading");
        let spec = self.spec_for(widths, precision);
        let opened = std::panic::catch_unwind(AssertUnwindSafe(|| self.pipeline.open(&spec)))
            .unwrap_or_else(|p| Err(format!("loading the models panicked: {}", panic_text(&*p))))?;
        let ready = opened.ready();
        let widths = match widths {
            Some(w) => w.to_vec(),
            None => self.widths_of(&ready),
        };
        let renamed = self.renamed(&ready, opened.default_runtime());
        if let Some(why) = &renamed {
            tracing::warn!(
                "benchmark {}: {why}; what it measures is no evidence",
                self.op.bid
            );
        }
        Ok(Loaded {
            runner: opened,
            ready,
            widths,
            forced: precision.map(str::to_string),
            renamed,
        })
    }

    /// Why a runner's plain format names another runtime than the benchmark took with
    /// the catalog on its recognizer's device (None: the same one, or none on both).
    fn renamed(&self, ready: &ReadyInfo, used: Option<String>) -> Option<String> {
        let on = ready.stage_device.get("engine");
        let pinned = on.and_then(|d| self.runtimes.get(d));
        (used.as_ref() != pinned).then(|| {
            format!(
                "on {} a plain format names {} now, {} when the benchmark began",
                on.map_or("?", String::as_str),
                used.as_deref().unwrap_or("no runtime"),
                pinned.map_or("no runtime", String::as_str)
            )
        })
    }

    fn widths_of(&self, ready: &ReadyInfo) -> Vec<u32> {
        self.keys
            .iter()
            .map(|k| ready.stage_workers.get(k).copied().unwrap_or(1))
            .collect()
    }

    /// Whether the current runner runs `widths` as asked: every stage it reports at
    /// the width asked for, and the stage `varied` (one a width trial changes) among
    /// the ones it reports. A runner that capped a width, or has no such stage, would
    /// measure the same widths twice and call it a comparison.
    fn runs_widths(&self, widths: &[u32], varied: Option<usize>) -> bool {
        let Some(loaded) = self.current.as_ref() else {
            return false;
        };
        let told = &loaded.ready.stage_workers;
        let as_asked = self
            .keys
            .iter()
            .zip(widths)
            .all(|(k, w)| told.get(k).is_none_or(|t| t == w));
        let varied_known = varied.is_none_or(|i| told.contains_key(&self.keys[i]));
        as_asked && varied_known
    }

    /// Make the current runner the one for `widths` at the settled format (or the one
    /// `forced` names), opening a new one only when they differ. For a new width the old
    /// runner stays alive until the new one is ready, so the recognizer (and the PP-OCR
    /// pair) is shared rather than loaded again; for a new format it goes first, so two
    /// recognizers never share the card (a format is its own compiled package; 0.5.2
    /// cast one fp32 master instead).
    fn ensure(&mut self, widths: &[u32], forced: Option<&str>) -> Result<(), String> {
        let want = forced.map(str::to_string).or_else(|| self.settled.clone());
        let same_format =
            |l: &Loaded| want.is_none() || l.forced == want || l.ready.precision == want;
        if let Some(cur) = &self.current
            && cur.widths == widths
            && same_format(cur)
        {
            return Ok(());
        }
        if self.current.as_ref().is_some_and(|cur| !same_format(cur)) {
            self.current = None;
        }
        let loaded = self.open(Some(widths), want.as_deref())?;
        self.current = Some(loaded);
        Ok(())
    }

    // --- one feed ---------------------------------------------------------------------

    /// One continuous feed of the sample, `repeat` times, through the current runner.
    /// Emissions are the instants each page left the pipeline, in seconds since the
    /// benchmark began; failed pages are counted as they leave.
    ///
    /// A measured feed (`trial` > 0) admits itself with one clock reading, taken once
    /// everything that prepares it is done: that reading is both the deadline check and
    /// the feed's start. None: the deadline had passed by then, and nothing was fed.
    /// The warm-up (`trial` 0) is discarded, so the deadline never stops it.
    ///
    /// `quick_limit`: a quick window's limit. The feed is cancelled once that long has
    /// passed since the first page after the fill (this feed's or an earlier one's),
    /// whether or not another page comes.
    #[allow(clippy::too_many_arguments)]
    fn feed(
        &self,
        archive: &Path,
        pages: usize,
        repeat: usize,
        trial: usize,
        so_far: &[f64],
        fill: usize,
        pass_index: usize,
        widths: &[u32],
        stop_at: Option<f64>,
        stop_when: Option<&StopWhen<'_>>,
        quick_limit: Option<f64>,
        bound: Option<f64>,
    ) -> Result<Option<Fed>, BenchAbort> {
        let Some(loaded) = self.current.as_ref() else {
            return Err(BenchAbort::Fatal("no pipeline is loaded".into()));
        };
        let runner = loaded.runner.as_ref();
        let jobs = pages * repeat;
        let mine: Mutex<Vec<f64>> = Mutex::new(Vec::with_capacity(jobs));
        let volumes: Mutex<Vec<usize>> = Mutex::new(Vec::with_capacity(jobs));
        let announced: Mutex<Option<f64>> = Mutex::new(None);
        let failure: Mutex<Option<BenchAbort>> = Mutex::new(None);
        // Failed pages as they left the pipeline, and as the volumes reported them (a
        // runner that says no `PageFailed`); the larger counts.
        let failed_at_sink = AtomicUsize::new(0);
        let failed_reported = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let started_volumes = AtomicUsize::new(0);
        let announced_pages = AtomicUsize::new(0);
        // Under a bound, the pass is decided once, under the emission lock: settled when
        // its announced last page comes within the bound, past it when a page or the
        // watcher finds the bound gone by first. Neither is undone.
        let past_bound = std::sync::atomic::AtomicBool::new(false);
        let settled = std::sync::atomic::AtomicBool::new(false);
        let expired_after: Mutex<Option<f64>> = Mutex::new(None);
        let run_cancel = self.cancel.child_token();
        let threads = runner.overlap().clamp(1, 2).min(repeat.max(1));
        let running = AtomicUsize::new(threads);
        let now = self.clock.monotonic();
        if trial > 0 && now >= self.deadline {
            return Ok(None);
        }
        let started = now - self.origin;
        let interval = self.config.progress_interval.as_secs_f64();
        let stage_workers = self.map(widths);
        let record = |failed: bool, volume: usize| {
            if failed {
                failed_at_sink.fetch_add(1, Ordering::SeqCst);
            }
            let mut list = mine.lock();
            let now = self.since_origin();
            list.push(now);
            // The bound runs from the first page: the page that comes past it (the one
            // that would complete the pass included) is past it; the announced last page
            // within it settles the pass.
            if let (Some(limit), Some(first)) = (bound, list.first())
                && !settled.load(Ordering::SeqCst)
                && !past_bound.load(Ordering::SeqCst)
            {
                if now > first + limit {
                    past_bound.store(true, Ordering::SeqCst);
                    *expired_after.lock() = Some(now - started);
                    run_cancel.cancel();
                } else {
                    let announced = announced_pages.load(Ordering::SeqCst);
                    if announced > 0 && list.len() >= announced {
                        settled.store(true, Ordering::SeqCst);
                    }
                }
            }
            volumes.lock().push(volume);
            // The window is full: the rest of the feed is not needed.
            if let (Some(want), Some(first), Some(last)) = (stop_at, list.get(fill), list.last())
                && last - first >= want
                && !run_cancel.is_cancelled()
            {
                run_cancel.cancel();
            }
            // Decided on every page so far, this feed's and the earlier ones'.
            if let Some(stop) = stop_when
                && !run_cancel.is_cancelled()
            {
                let mut all = so_far.to_vec();
                all.extend_from_slice(&list);
                if stop(&all) {
                    run_cancel.cancel();
                }
            }
            if trial == 0 {
                return;
            }
            // A quick feed stopped (decided, or the watcher at the limit) says no more:
            // a page let out after it is in no window, so in no progress either.
            if quick_limit.is_some() && run_cancel.is_cancelled() {
                return;
            }
            let mut last = announced.lock();
            if last.is_some_and(|t| now - t < interval) {
                return;
            }
            *last = Some(now);
            let mut all = so_far.to_vec();
            all.extend_from_slice(&list);
            let running = bench_window(
                &all,
                fill,
                pass_index,
                self.config.rules.short_window_seconds,
            );
            let mut detail = Map::new();
            detail.insert("trial".into(), json!(trial));
            detail.insert("pass_index".into(), json!(pass_index));
            detail.insert("pages_done".into(), json!(list.len()));
            detail.insert("pages".into(), json!(jobs));
            detail.insert("stage_workers".into(), Value::Object(stage_workers.clone()));
            // A quick window's rate is its in-feed rate, known at its verdict: none
            // is said before it (this one would count the pauses between feeds).
            // An untimed pass (under a bound) measures nothing: it says it is warming
            // up, and its pages, no rate.
            let warming = bound.is_some();
            if warming {
                detail.insert("warming".into(), json!(true));
            }
            detail.insert(
                "pages_per_second".into(),
                if quick_limit.is_some() || warming {
                    Value::Null
                } else {
                    r4(running.pages_per_second)
                },
            );
            if warming {
                detail.insert("window_seconds".into(), Value::Null);
                detail.insert("pages_measured".into(), Value::Null);
            } else {
                detail.insert("window_seconds".into(), r3(running.window_seconds));
                detail.insert("pages_measured".into(), json!(running.pages_measured));
            }
            drop(list);
            self.emit(Event::BenchProgress {
                bid: self.bid(),
                detail,
            });
        };
        // A quick estimate's limit runs from the first page after the fill, whether
        // or not another page comes: past it, the feed stops (a refill that crossed
        // it starts nothing).
        let past_limit = |limit: f64| {
            let first = match so_far.get(fill) {
                Some(t) => Some(*t),
                None => mine.lock().get(fill - so_far.len()).copied(),
            };
            first.is_some_and(|t| self.since_origin() >= t + limit)
        };
        if quick_limit.is_some_and(past_limit) {
            run_cancel.cancel();
        }
        // A thread that cannot start (the host out of threads): the feed fails, and
        // what did start is told to stop, so nothing waits on a thread that never ran.
        let not_started = |e: std::io::Error, left: usize| {
            running.fetch_sub(left, Ordering::SeqCst);
            failure.lock().get_or_insert(BenchAbort::Fatal(format!(
                "a benchmark thread could not start: {e}"
            )));
            run_cancel.cancel();
        };
        // The bound when no page comes: from the first page, or from the start when
        // there is none yet. Only a pass still pending expires (read under the emission
        // lock): one whose announced last page came in time stays settled through its
        // clean-up.
        let expire_pending = |limit: f64| {
            let list = mine.lock();
            if settled.load(Ordering::SeqCst) || past_bound.load(Ordering::SeqCst) {
                return true;
            }
            let from = list.first().copied().unwrap_or(started);
            let now = self.since_origin();
            if now > from + limit {
                past_bound.store(true, Ordering::SeqCst);
                *expired_after.lock() = Some(now - started);
                run_cancel.cancel();
                return true;
            }
            false
        };
        std::thread::scope(|scope| {
            if let (Some(limit), Some(every)) = (bound, self.config.quick_watch) {
                let (running, run_cancel, expire_pending) =
                    (&running, &run_cancel, &expire_pending);
                let watcher = std::thread::Builder::new().spawn_scoped(scope, move || {
                    while running.load(Ordering::SeqCst) > 0 && !run_cancel.is_cancelled() {
                        if expire_pending(limit) {
                            return;
                        }
                        std::thread::sleep(every);
                    }
                });
                if let Err(e) = watcher {
                    not_started(e, 0);
                }
            }
            if let (Some(limit), Some(every)) = (quick_limit, self.config.quick_watch) {
                let (running, run_cancel, past_limit) = (&running, &run_cancel, &past_limit);
                let watcher = std::thread::Builder::new().spawn_scoped(scope, move || {
                    while running.load(Ordering::SeqCst) > 0 && !run_cancel.is_cancelled() {
                        if past_limit(limit) {
                            run_cancel.cancel();
                            return;
                        }
                        std::thread::sleep(every);
                    }
                });
                if let Err(e) = watcher {
                    not_started(e, 0);
                }
            }
            for index in 0..threads {
                let work = || {
                    let _running = Running(&running);
                    loop {
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        if index >= repeat || run_cancel.is_cancelled() {
                            return;
                        }
                        let seq = self.volumes.fetch_add(1, Ordering::SeqCst);
                        started_volumes.fetch_add(1, Ordering::SeqCst);
                        let name = format!("bench-{seq}.mokuro");
                        let out = self.workspace.join(&name);
                        let meta = VolumeMeta {
                            claim: format!("bench-{seq}"),
                            title: "benchmark".into(),
                            volume: format!("benchmark {seq}"),
                            title_uuid: None,
                            volume_uuid: None,
                            stem: "sample".into(),
                            sidecar_name: name,
                        };
                        let progress = |p: PageProgress| match p {
                            PageProgress::Page { .. } => record(false, seq),
                            PageProgress::PageFailed { .. } => record(true, seq),
                            PageProgress::Started { pages } => {
                                announced_pages.fetch_add(pages as usize, Ordering::SeqCst);
                            }
                        };
                        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                            runner.run_volume(archive, &meta, &out, &progress, &run_cancel)
                        }))
                        .unwrap_or_else(|p| {
                            Err(RunError::Fatal(format!(
                                "the pipeline panicked: {}",
                                panic_text(&*p)
                            )))
                        });
                        let _ = std::fs::remove_file(&out);
                        let _ = std::fs::remove_file(out.with_extension("mokuro.tmp"));
                        match result {
                            Ok(outcome) => {
                                failed_reported
                                    .fetch_add(outcome.failed_pages as usize, Ordering::SeqCst);
                            }
                            Err(RunError::Volume(e)) => {
                                failed_reported.fetch_add(pages.max(1), Ordering::SeqCst);
                                tracing::warn!(
                                    "benchmark {}: a sample pass failed: {e}",
                                    self.op.bid
                                );
                                if trial == 0 {
                                    failure.lock().get_or_insert(BenchAbort::Fatal(e));
                                    run_cancel.cancel();
                                }
                            }
                            Err(RunError::Fatal(e)) => {
                                failure.lock().get_or_insert(BenchAbort::Fatal(e));
                                run_cancel.cancel();
                            }
                            Err(RunError::Cancelled) => {
                                if self.cancel.is_cancelled() {
                                    failure.lock().get_or_insert(BenchAbort::Cancelled);
                                }
                            }
                        }
                    }
                };
                let started =
                    if quick_limit.is_some() && self.config.fail_worker_spawn == Some(index) {
                        Err(std::io::Error::other("refused by the test"))
                    } else {
                        std::thread::Builder::new()
                            .spawn_scoped(scope, work)
                            .map(drop)
                    };
                if let Err(e) = started {
                    // This thread and the ones after it never run.
                    not_started(e, threads - index);
                    break;
                }
            }
        });
        if let Some(abort) = failure.into_inner() {
            return Err(abort);
        }
        self.check()?;
        let mine = mine.into_inner();
        let last = mine.last().copied().unwrap_or(started);
        let seconds = (last - started).max(1e-9);
        let failed = failed_at_sink
            .into_inner()
            .max(failed_reported.into_inner());
        if failed > 0 {
            tracing::warn!(
                "benchmark {}: {failed} of {jobs} sample pages failed at these widths",
                self.op.bid
            );
        }
        let started_volumes = started_volumes.into_inner();
        let announced_pages = announced_pages.into_inner();
        // The sample's length as the runner counts it (its own member selection).
        if started_volumes > 0 && announced_pages > 0 {
            self.runner_pages
                .store(announced_pages / started_volumes, Ordering::SeqCst);
        }
        Ok(Some(Fed {
            seconds,
            emissions: mine,
            volumes: volumes.into_inner(),
            failed_pages: failed,
            started: started_volumes,
            announced_pages,
            past_bound: past_bound.into_inner(),
            settled: settled.into_inner(),
            expired_after: expired_after.into_inner(),
        }))
    }

    /// `_measure`: feed the sample until the measured window is worth deciding on. Each
    /// feed reads the deadline as it starts, after everything that prepares it
    /// ([`Self::feed`]): past it no feed starts. None: it passed before the first, and
    /// nothing was measured. A refill it stopped leaves the trial cut, whatever its
    /// feeds span together (the trunk would have fed again and decided on that feed).
    ///
    /// A candidate whose GPU side is new to the benchmark ([`Self::new_gpu_config`])
    /// first reads one complete pass over the sample that is never the measurement
    /// ([`Self::untimed_pass`]); the measurement is the ordinary feeds after it, and so
    /// are the pipeline's statistics. On the run's first measured trial that pass is
    /// the trunk's first feed (one pass), so it sizes the next feed as that one did; a
    /// later candidate reads it before its ordinary carried feed. The pass is bounded
    /// from its first page: [`BenchConfig::warm_limit`] for the candidate in place, the
    /// challenger's own bound for a challenger ([`Self::challenge`]).
    fn measure(&self, widths: &[u32], trial: usize) -> Result<Option<Measured>, BenchAbort> {
        self.emit_phase("measuring");
        let rules = &self.config.rules;
        let fill = bench_fill(self.pages);
        let mut mark = self.current.as_ref().and_then(|l| l.runner.stats());
        let mut per_feed: Vec<Vec<f64>> = Vec::new();
        let mut repeats: Vec<usize> = Vec::new();
        let mut seconds = 0.0;
        let mut failed_pages = 0;
        let mut cut_by_deadline = false;
        // Where the last trial's feeds ended: the rate moves little between settings.
        let mut repeat = self.carried.load(Ordering::SeqCst).max(1);
        let mut feeds = 0usize;
        // The trunk's first feed read untimed: it counts against the cap.
        let mut sizing_feed = 0usize;
        let warmed = self.new_gpu_config();
        let mut untimed = None;
        let challenger = self.challenge.is_some();
        let bound = self
            .challenge
            .unwrap_or(self.config.warm_limit.as_secs_f64());
        if !warmed.is_empty() {
            let Some(fed) = self.untimed_pass(widths, trial, bound)? else {
                tracing::info!(
                    "benchmark {}: out of time before trial {trial} was fed; it is not measured",
                    self.op.bid
                );
                return Ok(None);
            };
            // One verdict on the pass, in order: settled within its bound; else a
            // failure (failed pages, or short of its pages with the bound not gone by);
            // else its bound went by (latched), and nothing else is wrong.
            let complete = fed.settled && fed.started > 0 && fed.failed_pages == 0;
            let expired = !complete && fed.past_bound && fed.failed_pages == 0;
            let failed = !complete && !expired;
            // A pass stopped at its bound took until then, whatever it emitted.
            let pass_seconds = fed.expired_after.unwrap_or(fed.seconds);
            seconds += pass_seconds;
            failed_pages += fed.failed_pages;
            let pass = UntimedPass {
                pages: fed.emissions.len(),
                announced: fed.announced_pages,
                seconds: pass_seconds,
                not_warm: expired,
                failed,
                bound,
                challenger,
            };
            if failed {
                tracing::warn!(
                    "benchmark {} trial {trial}: its untimed pass over the sample failed ({} of {} page(s), {} failed, in {pass_seconds:.1}s); it is a failed measurement",
                    self.op.bid,
                    fed.emissions.len(),
                    fed.announced_pages,
                    fed.failed_pages,
                );
            }
            // A pass past its bound is said once the trial's verdict is known
            // ([`Self::say_untimed_timeout`]): the runtime check comes first.
            if !complete {
                // Nothing was measured: no stage reading either (the discarded pass's
                // is not this trial's).
                return Ok(Some(Measured {
                    seconds,
                    window: bench_window(&[], 0, 0, rules.short_window_seconds),
                    report: PipelineReport::default(),
                    failed_pages,
                    cut_by_deadline: false,
                    untimed: Some(pass),
                    warmed: Vec::new(),
                }));
            }
            tracing::info!(
                "benchmark {} trial {trial}: its GPU side is new to the benchmark: a pass over the sample read untimed first ({} page(s) in {:.1}s)",
                self.op.bid,
                fed.emissions.len(),
                fed.seconds
            );
            untimed = Some(pass);
            // The statistics are the measured feeds' alone.
            mark = self.current.as_ref().and_then(|l| l.runner.stats());
            if repeat == 1 {
                // The trunk's first feed: its rate sizes the next one as it did there,
                // and it counts against the feed cap as it did there (its pages stay out
                // of the window and the joined fallback).
                let grown = sized_repeat(self.pages, &fed.emissions, fed.seconds, repeat, rules);
                self.carried.store(grown.max(repeat), Ordering::SeqCst);
                // One measured feed always follows (the pass is never the measurement).
                sizing_feed = 1;
                repeat = grown;
            }
        }
        loop {
            let so_far: Vec<f64> = per_feed.iter().flatten().copied().collect();
            // Only the first feed's head is fill (bench_window below).
            let Some(fed) = self.feed(
                &self.sample,
                self.pages,
                repeat,
                trial,
                &so_far,
                fill,
                feeds + 1,
                widths,
                Some(rules.min_window_seconds),
                None,
                None,
                None,
            )?
            else {
                if per_feed.is_empty() {
                    tracing::info!(
                        "benchmark {}: out of time before trial {trial} was fed; it is not measured",
                        self.op.bid
                    );
                    return Ok(None);
                }
                tracing::info!(
                    "benchmark {}: out of time after {feeds} feed(s); the refill it needed never ran",
                    self.op.bid
                );
                cut_by_deadline = true;
                break;
            };
            feeds += 1;
            seconds += fed.seconds;
            failed_pages += fed.failed_pages;
            let mine = fed.emissions;
            let window = bench_window(&mine, fill, repeat, rules.short_window_seconds);
            let grown = sized_repeat(self.pages, &mine, fed.seconds, repeat, rules);
            per_feed.push(mine);
            repeats.push(repeat);
            if window.window_seconds >= rules.min_window_seconds {
                // Sized with its margin: a next trial a little faster still fills its
                // window in one feed (the feed stops once it is full).
                self.carried.store(grown.max(repeat), Ordering::SeqCst);
                break;
            }
            // Short: the next trial starts at least where this one would go next.
            self.carried.store(grown.max(repeat), Ordering::SeqCst);
            if grown <= repeat || feeds + sizing_feed >= self.config.max_passes.max(1) {
                break;
            }
            tracing::info!(
                "benchmark {}: a {:.1}s window over {} page(s) is too short -- feeding the sample x{grown} as one run",
                self.op.bid,
                window.window_seconds,
                per_feed.last().map_or(0, Vec::len)
            );
            repeat = grown;
        }
        let last = per_feed.last().cloned().unwrap_or_default();
        let mut window = bench_window(
            &last,
            fill,
            repeats.last().copied().unwrap_or(1),
            rules.short_window_seconds,
        );
        if window.window_seconds < rules.min_window_seconds && per_feed.len() > 1 {
            let all: Vec<f64> = per_feed.iter().flatten().copied().collect();
            window = bench_window(&all, fill, repeats.iter().sum(), rules.short_window_seconds);
        }
        if window.short_window {
            tracing::warn!(
                "benchmark {}: the measured window is only {:.1}s over {} pages after {feeds} feed(s) -- too short to decide anything on",
                self.op.bid,
                window.window_seconds,
                window.pages_measured
            );
        }
        let report = self
            .current
            .as_ref()
            .and_then(|l| l.runner.stats())
            .map(|now| now.since(mark.as_ref()))
            .unwrap_or_default();
        Ok(Some(Measured {
            seconds,
            window,
            report,
            failed_pages,
            cut_by_deadline,
            untimed,
            warmed,
        }))
    }

    /// The current runner's GPU stages that are new to this benchmark. Each stage on a
    /// GPU is keyed by its own device and format and by the devices and formats of the
    /// stages feeding it, widths aside: a detect stage moved to another device changes
    /// the crops the engine after it meets, and so its shapes, while an engine moved off
    /// the card leaves the detect stage before it what it was. The format is the
    /// recognizer's (the engine stage's); the other stages say none. Empty: no stage on
    /// a GPU, or a candidate already read an untimed pass with each of them.
    fn new_gpu_config(&self) -> Vec<String> {
        let Some(ready) = self.current.as_ref().map(|l| &l.ready) else {
            return Vec::new();
        };
        // In pipeline order: the detect stage feeds every other, the engine stage the
        // ones after it (a runner's stage report may leave a stage out).
        let rank = |stage: &str| match stage {
            "detect" => 0,
            "engine" => 1,
            _ => 2,
        };
        let mut order: Vec<&String> = ready.stage_device.keys().collect();
        order.sort_by_key(|k| rank(k));
        let placed = |stage: &str| {
            let device = &ready.stage_device[stage];
            match ready.precision.as_deref().filter(|_| stage == "engine") {
                Some(format) => format!("{stage}={device}@{format}"),
                None => format!("{stage}={device}"),
            }
        };
        order
            .iter()
            .enumerate()
            .filter(|(_, stage)| ready.stage_device[stage.as_str()].starts_with("gpu"))
            .map(|(i, stage)| {
                let feeding: Vec<String> = order[..i].iter().map(|k| placed(k)).collect();
                format!("{} <- [{}]", placed(stage), feeding.join(","))
            })
            .filter(|key| !self.warm.contains(key))
            .collect()
    }

    /// One complete pass over the sample, untimed, `bound` seconds from its first page
    /// at most (a watcher reads it while no page comes). None: the deadline passed
    /// before it started.
    fn untimed_pass(
        &self,
        widths: &[u32],
        trial: usize,
        bound: f64,
    ) -> Result<Option<Fed>, BenchAbort> {
        self.feed(
            &self.sample,
            self.pages,
            1,
            trial,
            &[],
            0,
            1,
            widths,
            None,
            None,
            None,
            Some(bound),
        )
    }

    /// A challenger's trial ([`Self::trial`]): the other side of a comparison that starts
    /// from trial `in_place`. Its untimed pass, if its GPU side is new, is bounded by
    /// [`challenger_bound`] of the candidate in place's measured rate; past it the trial
    /// is not adopted ([`Self::not_adopted`]).
    fn challenge(
        &mut self,
        widths: &[u32],
        note: &str,
        in_place: usize,
    ) -> Result<Trialed, BenchAbort> {
        let pages = match self.runner_pages.load(Ordering::SeqCst) {
            0 => self.pages,
            n => n,
        };
        self.challenge = Some(challenger_bound(
            pages,
            self.trials[in_place].pages_per_second(),
            self.config.warm_limit.as_secs_f64(),
        ));
        let out = self.trial(widths, note, None);
        self.challenge = None;
        out
    }

    /// Whether trial `t` is a challenger's whose untimed pass its bound went by, with
    /// nothing else wrong: not measured, never adopted, and no reason to stop the
    /// search. Read off the trial's one ordered verdict ([`Trial::undecidable`]): a
    /// deadline cut, a runtime change, a failed page or a failed pass come first and
    /// are failed measurements with their own consequences.
    fn not_adopted(&self, t: usize) -> bool {
        self.trials[t].undecidable(self.config.rules.min_window_seconds)
            == Some(evidence::NOT_ADOPTED)
    }

    /// `_trial`: one measured trial at `widths` (the current format), `varied` naming
    /// the stage a width trial changes. Nothing is opened past the deadline; it opens
    /// what it needs, then is fed only when the runner runs those widths as asked and
    /// the deadline has not passed meanwhile ([`Self::measure`] reads it last).
    fn trial(
        &mut self,
        widths: &[u32],
        note: &str,
        varied: Option<usize>,
    ) -> Result<Trialed, BenchAbort> {
        self.check()?;
        if self.deadline_passed() {
            tracing::info!(
                "benchmark {}: out of time before {note} could load; it is not measured",
                self.op.bid
            );
            return Ok(Trialed::Deadline);
        }
        self.ensure(widths, None).map_err(BenchAbort::Fatal)?;
        // Opening can block for minutes: a cancel or the deadline may have come.
        self.check()?;
        if !self.runs_widths(widths, varied) {
            let told = self
                .current
                .as_ref()
                .map(|l| l.ready.stage_workers.clone())
                .unwrap_or_default();
            tracing::info!(
                "benchmark {}: asked for {:?} ({note}), the runner runs {told:?}: not measured",
                self.op.bid,
                self.map(widths)
            );
            return Ok(Trialed::Clamped);
        }
        if self.deadline_passed() {
            tracing::info!(
                "benchmark {}: out of time once {note} had loaded; it is not measured",
                self.op.bid
            );
            return Ok(Trialed::Deadline);
        }
        let n = self.trials.len() + 1;
        tracing::info!(
            "benchmark {} trial {n} ({note}): {:?}",
            self.op.bid,
            self.map(widths)
        );
        let Some(m) = self.measure(widths, n)? else {
            return Ok(Trialed::Deadline);
        };
        let (stages, queues, reading) = bench_rows(&m.report);
        let (gpu, cpu) = self.sampler.as_ref().map_or((None, None), |s| {
            s.means(m.window.first_emission_at, m.window.last_emission_at)
        });
        let loaded = self.current.as_ref();
        let mut queue_capacity = Map::new();
        // The widths the runner says it runs, never the ones asked for: a stage it does
        // not say is missing here, and no comparison rests on this trial for it.
        let mut stage_workers = Map::new();
        if let Some(l) = loaded {
            for k in &self.keys {
                if let Some(c) = l.ready.queue_capacity.get(k) {
                    queue_capacity.insert(k.clone(), json!(c));
                }
                if let Some(w) = l.ready.stage_workers.get(k) {
                    stage_workers.insert(k.clone(), json!(w));
                }
            }
        }
        let stage_device: Map<String, Value> = loaded
            .map(|l| {
                l.ready
                    .stage_device
                    .iter()
                    .map(|(k, v)| (k.clone(), json!(v)))
                    .collect()
            })
            .unwrap_or_default();
        let verdict = reading
            .as_ref()
            .and_then(|r| r.get("verdict"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let bottleneck = reading
            .as_ref()
            .and_then(|r| r.get("bottleneck"))
            .and_then(Value::as_str)
            .map(str::to_string);
        // What the runner says it runs, never what was asked for (nor what the row's
        // pick is): a runner that says nothing has no format here.
        let precision = loaded.and_then(|l| l.ready.precision.clone());
        // A runner that changed format midway (a GPU runtime that failed over): the
        // rate belongs to no one format.
        let changed_to = loaded
            .and_then(|l| l.runner.precision_now())
            .filter(|now| Some(now) != precision.as_ref());
        if let Some(now) = &changed_to {
            tracing::warn!(
                "benchmark {} trial {n}: the runner opened at {} and reads at {now} by the end of its window; it is no evidence",
                self.op.bid,
                precision.as_deref().unwrap_or("?")
            );
        }
        let trial = Trial {
            n,
            note: note.to_string(),
            stage_workers,
            queue_capacity,
            stage_device,
            seconds: m.seconds,
            window: m.window,
            accepted: true,
            verdict,
            bottleneck,
            stages,
            queues,
            reading,
            precision,
            gpu_busy_pct: gpu,
            cpu_busy_pct: cpu,
            failed_pages: m.failed_pages,
            cut_by_deadline: m.cut_by_deadline,
            changed_to,
            renamed: loaded.is_some_and(|l| l.renamed.is_some()),
            untimed: m.untimed,
        };
        self.warm.extend(m.warmed.iter().cloned());
        self.say_untimed_timeout(&trial);
        tracing::info!(
            "benchmark {} trial {n}: {:.3} pages/s over {:.1}s of emissions ({} pages, {} pass(es), {:.1}s wall){}; verdict: {}",
            self.op.bid,
            trial.pages_per_second(),
            trial.window.window_seconds,
            trial.window.pages_measured,
            trial.window.passes,
            m.seconds,
            match trial.undecidable(self.config.rules.min_window_seconds) {
                Some(why) => format!(" CANNOT DECIDE ({why})"),
                None => String::new(),
            },
            trial.verdict.as_deref().unwrap_or("balanced")
        );
        self.trials.push(trial);
        Ok(Trialed::Measured(n - 1))
    }

    /// The log line of an untimed pass past its bound, by the trial's one ordered
    /// verdict: a challenger not adopted, or a candidate in place that decides nothing.
    /// Another verdict first (a changed runtime) has its own line.
    fn say_untimed_timeout(&self, trial: &Trial) {
        let Some(u) = trial.untimed.as_ref().filter(|u| u.not_warm) else {
            return;
        };
        let (n, bound, seconds) = (trial.n, u.bound, u.seconds);
        match trial.undecidable(self.config.rules.min_window_seconds) {
            Some(evidence::NOT_ADOPTED) => tracing::warn!(
                "benchmark {} trial {n}: a challenger whose GPU side is new to the benchmark; its untimed pass over the sample was not over within {bound:.0}s of its first page ({} of {} page(s) in {seconds:.1}s); it is not adopted and what is in place stays",
                self.op.bid,
                u.pages,
                u.announced,
            ),
            Some(evidence::NOT_WARM) => tracing::warn!(
                "benchmark {} trial {n}: its GPU side is new to the benchmark, and its untimed pass over the sample was not over within {bound:.0}s of its first page ({} of {} page(s) in {seconds:.1}s); it decides nothing (a smaller sample would fit the bound)",
                self.op.bid,
                u.pages,
                u.announced,
            ),
            _ => {}
        }
    }

    /// `_emit`: settle a trial's verdict and say it.
    fn emit_trial(&mut self, index: usize, accepted: bool) -> usize {
        self.trials[index].accepted = accepted;
        let detail = self.trials[index].to_map();
        self.emit(Event::BenchTrial {
            bid: self.bid(),
            detail,
        });
        index
    }

    /// Why trial `index` cannot decide anything (None: it can), logged when it cannot.
    fn undecidable(&self, index: usize) -> Option<&'static str> {
        let t = &self.trials[index];
        let why = t.undecidable(self.config.rules.min_window_seconds)?;
        // Pages help a window that is too short; they make a pass that did not warm in
        // time longer still (its own line says so).
        let advice = if why == evidence::SHORT_WINDOW {
            "; add pages to the sample"
        } else {
            ""
        };
        tracing::info!(
            "benchmark {}: trial {} cannot decide anything ({why}: a {:.1}s window over {} pages){advice}",
            self.op.bid,
            t.n,
            t.window.window_seconds,
            t.window.pages_measured
        );
        Some(why)
    }

    /// Whether trial `t` decides the width of stage `index` against trial `base`: both
    /// runners said every width, ran on the same devices at the same format, and differ
    /// in that width alone. Anything else is no comparison (a fallback on reload, a
    /// width a runner did not say), and the search cannot finish on it.
    fn comparable(&self, base: usize, t: usize, index: usize) -> bool {
        let (a, b) = (&self.trials[base], &self.trials[t]);
        let said = |x: &Trial| {
            self.keys
                .iter()
                .all(|k| x.stage_workers.get(k).is_some_and(Value::is_u64))
        };
        said(a)
            && said(b)
            && a.stage_device == b.stage_device
            && a.precision == b.precision
            && self
                .keys
                .iter()
                .enumerate()
                .all(|(i, k)| (i == index) != (a.stage_workers.get(k) == b.stage_workers.get(k)))
    }

    /// The search ends unverified at trial `t`, which compares with nothing.
    fn incomparable(&self, base: usize, t: usize) {
        let (a, b) = (&self.trials[base], &self.trials[t]);
        tracing::warn!(
            "benchmark {}: trial {} ({:?} on {:?} at {:?}) does not compare with trial {} ({:?} on {:?} at {:?}); the search cannot finish",
            self.op.bid,
            b.n,
            b.stage_workers,
            b.stage_device,
            b.precision,
            a.n,
            a.stage_workers,
            a.stage_device,
            a.precision
        );
    }

    fn tunable(&self, widths: &[u32]) -> bool {
        widths.iter().zip(&self.ceilings).any(|(w, c)| w < c)
    }

    /// `search(derived, start)`: `(baseline, best, widths)` as trial indexes, or None
    /// when not even the baseline was measured. Every comparison is between two
    /// full-window trials; the first that cannot be made, the deadline or a trial the
    /// runner would not run as asked ends the search short ([`Self::cut`]).
    fn search(
        &mut self,
        derived: &[u32],
        start: Option<usize>,
    ) -> Result<Option<(usize, usize, Vec<u32>)>, BenchAbort> {
        let mut widths = derived.to_vec();
        let baseline = match start {
            Some(s) => s,
            None => match self.trial(&widths, "auto", None)? {
                Trialed::Measured(t) => self.emit_trial(t, true),
                Trialed::Deadline => {
                    self.width_cov.stop = evidence::DEADLINE;
                    self.stop_short(evidence::DEADLINE);
                    return Ok(None);
                }
                Trialed::Clamped => {
                    self.width_cov.stop = evidence::UNVERIFIED;
                    self.stop_short(evidence::UNVERIFIED);
                    return Ok(None);
                }
            },
        };
        let mut best = baseline;
        if let Some(why) = self.undecidable(baseline) {
            self.width_cov.stop = why;
            self.stop_short(why);
            return Ok(Some((baseline, best, widths)));
        }
        let mut seen: BTreeSet<Vec<u32>> = BTreeSet::new();
        seen.insert(widths.clone());

        // 1. WIDEN what the pipeline says is in the way, while it pays.
        loop {
            if let Some(stop) = self.trial_stop() {
                return Ok(Some(self.search_stops(stop, baseline, best, widths)));
            }
            let target = self.trials[best].reading.as_ref().and_then(widen_target);
            let Some(index) = target
                .as_ref()
                .and_then(|t| self.keys.iter().position(|k| k == t))
            else {
                tracing::info!(
                    "benchmark {}: nothing left to widen ({})",
                    self.op.bid,
                    target.as_deref().unwrap_or("balanced")
                );
                break;
            };
            let name = self.keys[index].clone();
            if widths[index] >= self.ceilings[index] {
                tracing::info!(
                    "benchmark {}: {name} is already at its ceiling {}",
                    self.op.bid,
                    self.ceilings[index]
                );
                break;
            }
            let mut candidate = widths.clone();
            candidate[index] += 1;
            if !seen.insert(candidate.clone()) {
                break;
            }
            let note = format!("widen {name} to {}", candidate[index]);
            let t = match self.trial(&candidate, &note, Some(index))? {
                Trialed::Measured(t) => t,
                Trialed::Deadline => {
                    return Ok(Some(self.search_stops(
                        evidence::DEADLINE,
                        baseline,
                        best,
                        widths,
                    )));
                }
                // The runner's real ceiling: nothing wider to measure here.
                Trialed::Clamped => break,
            };
            self.width_cov.performed = true;
            if let Some(why) = self.undecidable(t) {
                self.emit_trial(t, false);
                return Ok(Some(self.search_stops(why, baseline, best, widths)));
            }
            if !self.comparable(best, t, index) {
                self.incomparable(best, t);
                self.emit_trial(t, false);
                return Ok(Some(self.search_stops(
                    evidence::UNVERIFIED,
                    baseline,
                    best,
                    widths,
                )));
            }
            self.width_cov.searched(&name);
            if self.trials[t].pages_per_second()
                >= self.trials[best].pages_per_second() * (1.0 + BENCH_GAIN)
            {
                self.emit_trial(t, true);
                widths = candidate;
                best = t;
                continue;
            }
            self.emit_trial(t, false);
            tracing::info!(
                "benchmark {}: widening {name} bought {:+.1}%; keeping {:?}",
                self.op.bid,
                (self.trials[t].pages_per_second() / self.trials[best].pages_per_second() - 1.0)
                    * 100.0,
                self.trials[best].stage_workers
            );
            break;
        }

        // 2. NARROW what is not being used, while throughput HOLDS (against the peak:
        // the fastest trial measured so far, so that a narrowing that measured faster
        // raises the bar, and the steps after it are held to that, not to the slower
        // start; otherwise one stage can be narrowed step by step back below its
        // fastest setting, each step "holding" against the old number).
        let mut peak = self.trials[best].pages_per_second();
        let mut order: Vec<usize> = (0..widths.len()).collect();
        // `sorted(range(n), key=-widths[i])`: stable, widest first.
        order.sort_by_key(|i| std::cmp::Reverse(widths[*i]));
        for index in order {
            while widths[index] > 1 {
                if let Some(stop) = self.trial_stop() {
                    return Ok(Some(self.search_stops(stop, baseline, best, widths)));
                }
                let mut candidate = widths.clone();
                candidate[index] -= 1;
                if !seen.insert(candidate.clone()) {
                    break;
                }
                let name = self.keys[index].clone();
                let note = format!("narrow {name} to {}", candidate[index]);
                let t = match self.trial(&candidate, &note, Some(index))? {
                    Trialed::Measured(t) => t,
                    Trialed::Deadline => {
                        return Ok(Some(self.search_stops(
                            evidence::DEADLINE,
                            baseline,
                            best,
                            widths,
                        )));
                    }
                    Trialed::Clamped => break,
                };
                self.width_cov.performed = true;
                if let Some(why) = self.undecidable(t) {
                    self.emit_trial(t, false);
                    return Ok(Some(self.search_stops(why, baseline, best, widths)));
                }
                if !self.comparable(best, t, index) {
                    self.incomparable(best, t);
                    self.emit_trial(t, false);
                    return Ok(Some(self.search_stops(
                        evidence::UNVERIFIED,
                        baseline,
                        best,
                        widths,
                    )));
                }
                self.width_cov.searched(&name);
                let Some(raised) = narrowing_holds(self.trials[t].pages_per_second(), peak) else {
                    self.emit_trial(t, false);
                    break;
                };
                self.emit_trial(t, true);
                widths = candidate;
                best = t;
                peak = raised;
            }
        }
        self.width_cov.stop = evidence::DONE;
        Ok(Some((baseline, best, widths)))
    }

    /// The width search ends at `stop`: whole at the trial cap, short otherwise.
    fn search_stops(
        &mut self,
        stop: &'static str,
        baseline: usize,
        best: usize,
        widths: Vec<u32>,
    ) -> (usize, usize, Vec<u32>) {
        self.width_cov.stop = stop;
        if !evidence::finished(stop) {
            self.stop_short(stop);
        }
        (baseline, best, widths)
    }

    /// The candidates a balanced/speed row tries here (empty: nothing to try), on the
    /// device its engine stage ran on in the baseline ([`row_precision_candidates`]).
    fn precision_candidates(&self) -> Vec<String> {
        let device = self
            .current
            .as_ref()
            .and_then(|l| l.ready.stage_device.get("engine"))
            .map_or("cpu", String::as_str);
        let device = self.catalog.devices.iter().find(|d| d.id == device);
        row_precision_candidates(&self.op.spec.engine, self.mode, device)
    }

    /// `precision_phase(widths)`: one trial per candidate; the winning trial's index.
    /// A candidate counts once the runner says it runs that very format (its backend
    /// too) on the baseline's engine device: one that would not load, or that the
    /// engines ran as something else (another backend, a fallback device), is
    /// unavailable here. A runner that does not say is not credited.
    fn precision_phase(
        &mut self,
        widths: &[u32],
        usable: &[String],
    ) -> Result<Option<usize>, BenchAbort> {
        tracing::info!(
            "benchmark {}: precision trials -- {} ({}) at {:?}",
            self.op.bid,
            usable.join(", "),
            self.mode,
            self.map(widths)
        );
        self.candidates = usable.to_vec();
        // Where the first load put every stage: a candidate runs here as asked only
        // where its runner keeps all of them (a format that pushed the detect stage off
        // the card is not the same pipeline at another format).
        let devices = self
            .current
            .as_ref()
            .map(|l| l.ready.stage_device.clone())
            .unwrap_or_default();
        let engine_device = devices.get("engine").cloned();
        let mut measured: Vec<(String, f64)> = Vec::new();
        let mut by_format: Vec<(String, usize)> = Vec::new();
        // The candidate in place: the first one measured (the preferred format that runs
        // here); every later one is a challenger to it.
        let mut in_place: Option<usize> = None;
        for candidate in usable {
            if self.deadline_passed() {
                tracing::info!(
                    "benchmark {}: out of time before trying {candidate}",
                    self.op.bid
                );
                self.precision_cov.stop = evidence::DEADLINE;
                self.stop_short(evidence::DEADLINE);
                break;
            }
            self.check()?;
            if let Err(e) = self.ensure(widths, Some(candidate)) {
                tracing::warn!(
                    "benchmark {}: could not switch to {candidate}: {e}",
                    self.op.bid
                );
                self.unrunnable.push(candidate.clone());
                self.precision_cov.unavailable.push(candidate.clone());
                continue;
            }
            self.check()?;
            if self.current.as_ref().is_some_and(|l| l.renamed.is_some()) {
                // What it would call this candidate's name is another reader's.
                self.precision_cov.stop = evidence::UNVERIFIED;
                self.stop_short(evidence::UNVERIFIED);
                break;
            }
            let (ran, on, same_devices) = self.current.as_ref().map_or((None, None, false), |l| {
                (
                    l.ready.precision.clone(),
                    l.ready.stage_device.get("engine").cloned(),
                    l.ready.stage_device == devices,
                )
            });
            match (ran, on) {
                (Some(ran), Some(on))
                    if ran == *candidate && Some(&on) == engine_device.as_ref() && same_devices => {
                }
                (Some(ran), Some(on)) => {
                    tracing::warn!(
                        "benchmark {}: asked for {candidate} on {devices:?}, the engines ran {ran} on {on} ({:?}); it does not run here",
                        self.op.bid,
                        self.current.as_ref().map(|l| &l.ready.stage_device)
                    );
                    self.unrunnable.push(candidate.clone());
                    self.precision_cov.unavailable.push(candidate.clone());
                    continue;
                }
                _ => {
                    tracing::warn!(
                        "benchmark {}: the runner for {candidate} does not say what it runs",
                        self.op.bid
                    );
                    self.precision_cov.stop = evidence::UNVERIFIED;
                    self.stop_short(evidence::UNVERIFIED);
                    break;
                }
            }
            self.precision = Some(candidate.clone());
            let note = format!("precision {candidate}");
            let tried = match in_place {
                None => self.trial(widths, &note, None)?,
                Some(first) => self.challenge(widths, &note, first)?,
            };
            let t = match tried {
                Trialed::Measured(t) => t,
                Trialed::Deadline => {
                    self.precision_cov.stop = evidence::DEADLINE;
                    self.stop_short(evidence::DEADLINE);
                    break;
                }
                Trialed::Clamped => {
                    self.precision_cov.stop = evidence::UNVERIFIED;
                    self.stop_short(evidence::UNVERIFIED);
                    break;
                }
            };
            self.precision_trials.push(t + 1);
            by_format.push((candidate.clone(), t));
            if self.not_adopted(t) {
                // Reported at 0 pages/s, never picked; the contest goes on.
                tracing::info!(
                    "benchmark {}: {candidate} is not adopted (not warm within its bound)",
                    self.op.bid
                );
                self.precision_cov.not_adopted.push(candidate.clone());
                continue;
            }
            tracing::info!(
                "benchmark {}: {candidate}: {:.3} pages/s",
                self.op.bid,
                self.trials[t].pages_per_second()
            );
            if let Some(why) = self.undecidable(t) {
                self.precision_cov.stop = why;
                self.stop_short(why);
                break;
            }
            self.precision_cov.completed.push(candidate.clone());
            in_place.get_or_insert(t);
            // Decided on the measured rate, as the trunk decides; four decimals are for
            // display and the wire only.
            measured.push((candidate.clone(), self.trials[t].pages_per_second()));
        }
        let picked = policy::pick_precision(&measured, usable);
        let winner = picked
            .as_ref()
            .and_then(|(chosen, _)| by_format.iter().find(|(f, _)| f == chosen).map(|(_, t)| *t));
        if self.cut.is_some() {
            // Short of the whole phase: what it measured is said, nothing is picked.
            for (_, t) in &by_format {
                self.emit_trial(*t, Some(*t) == winner);
            }
            return Ok(winner);
        }
        let Some((chosen, why)) = picked else {
            // Not one candidate measured: nothing was compared, and no format is the
            // contest's to settle on.
            tracing::warn!(
                "benchmark {}: no precision candidate ran here ({:?} would not run); the contest has no winner",
                self.op.bid,
                self.precision_cov.unavailable
            );
            self.precision_cov.stop = evidence::UNVERIFIED;
            self.stop_short(evidence::UNVERIFIED);
            return Ok(None);
        };
        self.precision_cov.stop = evidence::DONE;
        for (fmt, t) in &by_format {
            self.emit_trial(*t, *fmt == chosen);
        }
        self.settle(&chosen)?;
        tracing::info!(
            "benchmark {}: {} precision: {chosen} ({}; {why})",
            self.op.bid,
            self.op.spec.engine,
            self.mode
        );
        self.precision_why = why;
        Ok(winner)
    }

    /// How wide each stage may be made, for a runner at its `derived` widths: what the
    /// engines say, else [`estimated_ceiling`] from the stage `report`.
    fn ceilings_of(
        &self,
        runner: &dyn VolumeRunner,
        report: Option<&PipelineReport>,
        derived: &[u32],
    ) -> Vec<u32> {
        let budget = self
            .config
            .workers_budget
            .unwrap_or_else(|| host_worker_budget(logical_cpu_count(), self.config.jobs))
            .max(1);
        let told = runner.width_ceilings();
        self.keys
            .iter()
            .zip(derived)
            .map(|(k, d)| match told.get(k) {
                Some(c) => (*c).max(*d).max(1),
                None => estimated_ceiling(
                    report.and_then(|r| r.stages.iter().find(|s| &s.key == k)),
                    &self.op.spec.engine,
                    budget,
                    *d,
                ),
            })
            .collect()
    }

    /// A placement phase's GPU side: the earlier phase's winner (`measured`), or a
    /// trial of its own at `widths`. None: it was not measured (the search stopped).
    fn placement_gpu_trial(
        &mut self,
        widths: &[u32],
        measured: Option<usize>,
        note: &str,
    ) -> Result<Option<usize>, BenchAbort> {
        if let Some(t) = measured {
            return Ok(Some(t));
        }
        Ok(match self.trial(widths, note, None)? {
            Trialed::Measured(t) => Some(t),
            Trialed::Deadline => {
                self.stop_short(evidence::DEADLINE);
                None
            }
            Trialed::Clamped => {
                self.stop_short(evidence::UNVERIFIED);
                None
            }
        })
    }

    /// `engine_phase(widths, measured, candidates)` for a text-box row on a GPU
    /// ([`engine_candidates`]): the engine stage on the GPU (the current runner at
    /// `widths`; `measured`, the precision phase's winner, when that phase already
    /// measured it) against the same row with its engine stage on the CPU, opened at
    /// its own derived widths (a CPU pool's widths are not a GPU stage's). The CPU wins
    /// only by more than the 5% tie ([`cpu_beats_gpu`]); it then becomes the current
    /// runner and every later one opens there, and the ceilings are its own. A CPU that
    /// will not load (or will not put the engine on the CPU) is unavailable and leaves
    /// the GPU; one that loads and then fails or cannot be decided on ends the search
    /// short. The winning trial and the widths the search starts from; None when the
    /// GPU side was not measured.
    fn engine_phase(
        &mut self,
        widths: &[u32],
        measured: Option<usize>,
        candidates: &[String],
    ) -> Result<Option<(usize, Vec<u32>)>, BenchAbort> {
        let (Some(gpu), Some(cpu)) = (candidates.first().cloned(), candidates.get(1).cloned())
        else {
            return Err(BenchAbort::Fatal(format!(
                "the placement phase needs a GPU and a CPU candidate, not {candidates:?}"
            )));
        };
        tracing::info!(
            "benchmark {}: placement trials -- engine on {}",
            self.op.bid,
            candidates.join(", ")
        );
        let Some(gpu_trial) =
            self.placement_gpu_trial(widths, measured, &format!("engine on {gpu}"))?
        else {
            self.engine_cov.stop = self.cut.unwrap_or(evidence::NOT_REACHED);
            return Ok(None);
        };
        let gpu_ran = self.trials[gpu_trial]
            .stage_device
            .get("engine")
            .and_then(Value::as_str)
            == Some(gpu.as_str());
        // Say the GPU trial (unless the precision phase already said it) with its verdict.
        let keep_gpu = |run: &mut Self, why: Option<&'static str>| {
            if let Some(why) = why {
                run.engine_cov.stop = why;
                if !evidence::finished(why) {
                    run.stop_short(why);
                }
            }
            if measured.is_none() {
                run.emit_trial(gpu_trial, true);
            }
            Ok(Some((gpu_trial, widths.to_vec())))
        };
        if let Some(why) = self.undecidable(gpu_trial) {
            return keep_gpu(self, Some(why));
        }
        if !gpu_ran {
            tracing::warn!(
                "benchmark {}: the engine's GPU side did not run on {gpu}; the placement is undecided",
                self.op.bid
            );
            return keep_gpu(self, Some(evidence::UNVERIFIED));
        }
        self.engine_cov.completed.push(gpu.clone());
        if self.deadline_passed() {
            tracing::info!(
                "benchmark {}: out of time before trying the engine on {cpu}",
                self.op.bid
            );
            return keep_gpu(self, Some(evidence::DEADLINE));
        }
        self.check()?;
        let held = (
            self.settled.take(),
            self.precision.clone(),
            self.engine_device.replace(cpu.clone()),
        );
        let restore = |run: &mut Self, gpu_runner: Option<Loaded>| {
            run.current = None;
            run.current = gpu_runner;
            (run.settled, run.precision, run.engine_device) = held.clone();
        };
        let opened = match self.open(None, None) {
            Ok(l) if l.ready.stage_device.get("engine") == Some(&cpu) => l,
            Ok(l) => {
                tracing::warn!(
                    "benchmark {}: asked to put the engine on {cpu}, the engines put it on {}; it stays on {gpu}",
                    self.op.bid,
                    l.ready
                        .stage_device
                        .get("engine")
                        .map_or("?", String::as_str)
                );
                drop(l);
                (self.settled, self.precision, self.engine_device) = held.clone();
                self.engine_cov.unavailable.push(cpu.clone());
                return keep_gpu(self, Some(evidence::DONE));
            }
            Err(e) => {
                tracing::warn!(
                    "benchmark {}: the engine could not open on {cpu} ({e}); it stays on {gpu}",
                    self.op.bid
                );
                (self.settled, self.precision, self.engine_device) = held.clone();
                self.engine_cov.unavailable.push(cpu.clone());
                return keep_gpu(self, Some(evidence::DONE));
            }
        };
        let derived = opened.widths.clone();
        let report = opened.runner.stats();
        let ceilings = self.ceilings_of(&*opened.runner, report.as_ref(), &derived);
        // `precision` stays the GPU's (the precision phase's winner, or what the row's
        // mode resolved to there): it is the row's pick, stored and read by the library
        // whether or not this placement is applied. On the CPU the same pick resolves to
        // the CPU's own format; the CPU trials carry that format themselves.
        if self.precision.is_none() {
            self.precision = opened.ready.precision.clone();
        }
        let gpu_runner = self.current.replace(opened);
        let cpu_trial = match self.challenge(&derived, &format!("engine on {cpu}"), gpu_trial) {
            Ok(Trialed::Measured(t)) => t,
            Ok(Trialed::Deadline) => {
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::DEADLINE));
            }
            Ok(Trialed::Clamped) => {
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::UNVERIFIED));
            }
            Err(BenchAbort::Fatal(e)) => {
                // It loaded and then failed: not an unavailable candidate, a measurement
                // that is missing.
                tracing::warn!(
                    "benchmark {}: the engine on {cpu} failed its trial ({e}); the placement is undecided",
                    self.op.bid
                );
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::MEASUREMENT_FAILED));
            }
            Err(abort) => return Err(abort),
        };
        if self.not_adopted(cpu_trial) {
            // A challenger not shown warm: never adopted, the GPU stays, the search goes on.
            tracing::info!(
                "benchmark {}: the engine on {cpu} is not adopted (not warm within its bound); it stays on {gpu}",
                self.op.bid
            );
            self.emit_trial(cpu_trial, false);
            self.engine_cov.not_adopted.push(cpu.clone());
            restore(self, gpu_runner);
            return keep_gpu(self, Some(evidence::DONE));
        }
        if let Some(why) = self.undecidable(cpu_trial) {
            self.emit_trial(cpu_trial, false);
            restore(self, gpu_runner);
            return keep_gpu(self, Some(why));
        }
        self.engine_cov.completed.push(cpu.clone());
        self.engine_cov.stop = evidence::DONE;
        let (g, c) = (
            self.trials[gpu_trial].pages_per_second(),
            self.trials[cpu_trial].pages_per_second(),
        );
        let cpu_wins = cpu_beats_gpu(g, c);
        if measured.is_none() {
            self.emit_trial(gpu_trial, !cpu_wins);
        }
        self.emit_trial(cpu_trial, cpu_wins);
        tracing::info!(
            "benchmark {}: engine on {gpu} {g:.3} pages/s, on {cpu} {c:.3}; it reads on {}",
            self.op.bid,
            if cpu_wins { &cpu } else { &gpu }
        );
        if !cpu_wins {
            restore(self, gpu_runner);
            return Ok(Some((gpu_trial, widths.to_vec())));
        }
        // `settled` stays None: the CPU route runs what the row's mode resolves to there.
        drop(gpu_runner);
        self.ceilings = ceilings;
        Ok(Some((cpu_trial, derived)))
    }

    /// `detect_phase(widths, measured, candidates)` for a row whose AnimeText detect
    /// stage the engines put on a GPU ([`detect_candidates`]), after the engine's
    /// placement settled: the detect stage on its GPU (the current runner at `widths`;
    /// `measured`, an earlier phase's winner, when that phase already measured it)
    /// against the same row with its detect stage on the CPU, opened at its own derived
    /// widths and the settled format. The CPU wins only by more than the 5% tie
    /// ([`cpu_beats_gpu`]); it then becomes the current runner, every later one opens
    /// there and the ceilings are its own. A CPU that will not load (or will not put the
    /// detect stage on the CPU) is unavailable and leaves the GPU; one that loads and
    /// then fails or cannot be decided on ends the search short. The GPU is the one the
    /// current runner detects on (the engine phase may have moved the engine, and the
    /// detect stage that follows it); a current runner that no longer detects on a GPU
    /// has nothing to try. The winning trial and the widths the search starts from;
    /// None when the GPU side was not measured.
    fn detect_phase(
        &mut self,
        widths: &[u32],
        measured: Option<usize>,
        candidates: &[String],
    ) -> Result<Option<(usize, Vec<u32>)>, BenchAbort> {
        let Some(cpu) = candidates.get(1).cloned() else {
            return Err(BenchAbort::Fatal(format!(
                "the detect placement phase needs a GPU and a CPU candidate, not {candidates:?}"
            )));
        };
        // Where the winner so far detected: its own trial when an earlier phase measured
        // it (a runner loaded since may have fallen back), else the current runner.
        let gpu = match measured {
            Some(t) => self.trials[t]
                .stage_device
                .get("detect")
                .and_then(Value::as_str)
                .map(str::to_string),
            None => self
                .current
                .as_ref()
                .and_then(|l| l.ready.stage_device.get("detect"))
                .cloned(),
        }
        .filter(|d| d.starts_with("gpu"));
        let Some(gpu) = gpu else {
            tracing::info!(
                "benchmark {}: the detect stage no longer runs on a GPU; no detect placement trials",
                self.op.bid
            );
            self.detect_cov.stop = evidence::NOT_APPLICABLE;
            let Some(t) = self.placement_gpu_trial(widths, measured, "auto")? else {
                return Ok(None);
            };
            if measured.is_none() {
                self.emit_trial(t, true);
            }
            return Ok(Some((t, widths.to_vec())));
        };
        tracing::info!(
            "benchmark {}: placement trials -- detect on {gpu}, {cpu}",
            self.op.bid
        );
        let Some(gpu_trial) =
            self.placement_gpu_trial(widths, measured, &format!("detect on {gpu}"))?
        else {
            self.detect_cov.stop = self.cut.unwrap_or(evidence::NOT_REACHED);
            return Ok(None);
        };
        let gpu_ran = self.trials[gpu_trial]
            .stage_device
            .get("detect")
            .and_then(Value::as_str)
            == Some(gpu.as_str());
        let keep_gpu = |run: &mut Self, why: Option<&'static str>| {
            if let Some(why) = why {
                run.detect_cov.stop = why;
                if !evidence::finished(why) {
                    run.stop_short(why);
                }
            }
            if measured.is_none() {
                run.emit_trial(gpu_trial, true);
            }
            Ok(Some((gpu_trial, widths.to_vec())))
        };
        if let Some(why) = self.undecidable(gpu_trial) {
            return keep_gpu(self, Some(why));
        }
        if !gpu_ran {
            tracing::warn!(
                "benchmark {}: the detect stage's GPU side did not run on {gpu}; the placement is undecided",
                self.op.bid
            );
            return keep_gpu(self, Some(evidence::UNVERIFIED));
        }
        self.detect_cov.completed.push(gpu.clone());
        if self.deadline_passed() {
            tracing::info!(
                "benchmark {}: out of time before trying the detect stage on {cpu}",
                self.op.bid
            );
            return keep_gpu(self, Some(evidence::DEADLINE));
        }
        self.check()?;
        let held = self.detect_device.replace(cpu.clone());
        let restore = |run: &mut Self, gpu_runner: Option<Loaded>| {
            run.current = None;
            run.current = gpu_runner;
            run.detect_device = held.clone();
        };
        let settled = self.settled.clone();
        // The winner's recognizer as its measured trial ran it: the CPU side is the same
        // pipeline with the detector moved, or it is no comparison.
        let recognizer = |devices: &Map<String, Value>| devices.get("engine").cloned();
        let winner_engine = recognizer(&self.trials[gpu_trial].stage_device);
        let winner_format = self.trials[gpu_trial].precision.clone();
        let opened = match self.open(None, settled.as_deref()) {
            Ok(l)
                if l.ready.stage_device.get("detect") == Some(&cpu)
                    && (l.ready.precision != winner_format
                        || l.ready.stage_device.get("engine").map(|d| json!(d))
                            != winner_engine) =>
            {
                tracing::warn!(
                    "benchmark {}: asked to detect on {cpu} with the winner's recognizer ({:?} on {:?}), the engines read at {:?} on {:?}; the placement is undecided",
                    self.op.bid,
                    winner_format,
                    winner_engine,
                    l.ready.precision,
                    l.ready.stage_device.get("engine")
                );
                drop(l);
                self.detect_device = held.clone();
                return keep_gpu(self, Some(evidence::UNVERIFIED));
            }
            Ok(l) if l.ready.stage_device.get("detect") == Some(&cpu) => l,
            Ok(l) => {
                tracing::warn!(
                    "benchmark {}: asked to detect on {cpu}, the engines detect on {}; it stays on {gpu}",
                    self.op.bid,
                    l.ready
                        .stage_device
                        .get("detect")
                        .map_or("?", String::as_str)
                );
                drop(l);
                self.detect_device = held.clone();
                self.detect_cov.unavailable.push(cpu.clone());
                return keep_gpu(self, Some(evidence::DONE));
            }
            Err(e) => {
                tracing::warn!(
                    "benchmark {}: the detect stage could not open on {cpu} ({e}); it stays on {gpu}",
                    self.op.bid
                );
                self.detect_device = held.clone();
                self.detect_cov.unavailable.push(cpu.clone());
                return keep_gpu(self, Some(evidence::DONE));
            }
        };
        let derived = opened.widths.clone();
        let report = opened.runner.stats();
        let ceilings = self.ceilings_of(&*opened.runner, report.as_ref(), &derived);
        let gpu_runner = self.current.replace(opened);
        let cpu_trial = match self.challenge(&derived, &format!("detect on {cpu}"), gpu_trial) {
            Ok(Trialed::Measured(t)) => t,
            Ok(Trialed::Deadline) => {
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::DEADLINE));
            }
            Ok(Trialed::Clamped) => {
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::UNVERIFIED));
            }
            Err(BenchAbort::Fatal(e)) => {
                tracing::warn!(
                    "benchmark {}: the detect stage on {cpu} failed its trial ({e}); the placement is undecided",
                    self.op.bid
                );
                restore(self, gpu_runner);
                return keep_gpu(self, Some(evidence::MEASUREMENT_FAILED));
            }
            Err(abort) => return Err(abort),
        };
        if self.not_adopted(cpu_trial) {
            // A challenger not shown warm: never adopted, the GPU stays, the search goes on.
            tracing::info!(
                "benchmark {}: the detect stage on {cpu} is not adopted (not warm within its bound); it stays on {gpu}",
                self.op.bid
            );
            self.emit_trial(cpu_trial, false);
            self.detect_cov.not_adopted.push(cpu.clone());
            restore(self, gpu_runner);
            return keep_gpu(self, Some(evidence::DONE));
        }
        if let Some(why) = self.undecidable(cpu_trial) {
            self.emit_trial(cpu_trial, false);
            restore(self, gpu_runner);
            return keep_gpu(self, Some(why));
        }
        self.detect_cov.completed.push(cpu.clone());
        self.detect_cov.stop = evidence::DONE;
        let (g, c) = (
            self.trials[gpu_trial].pages_per_second(),
            self.trials[cpu_trial].pages_per_second(),
        );
        let cpu_wins = cpu_beats_gpu(g, c);
        if measured.is_none() {
            self.emit_trial(gpu_trial, !cpu_wins);
        }
        self.emit_trial(cpu_trial, cpu_wins);
        tracing::info!(
            "benchmark {}: detect on {gpu} {g:.3} pages/s, on {cpu} {c:.3}; it detects on {}",
            self.op.bid,
            if cpu_wins { &cpu } else { &gpu }
        );
        if !cpu_wins {
            restore(self, gpu_runner);
            return Ok(Some((gpu_trial, widths.to_vec())));
        }
        drop(gpu_runner);
        self.ceilings = ceilings;
        Ok(Some((cpu_trial, derived)))
    }

    /// `_settle_precision`: every later runner runs `chosen`. Nothing is loaded here:
    /// the next trial that needs a runner opens it at `chosen` ([`Self::ensure`]), so a
    /// search with nothing after the format phase loads nothing more, and no load starts
    /// past the deadline ([`Self::trial`] reads it first). A runner left at another
    /// format (the last candidate, when it lost) goes now: what stays loaded is the
    /// winner's, and no later load shares the card with a loser. The phases after this
    /// one take the winner's own trial, never a runner loaded again, as what it ran.
    fn settle(&mut self, chosen: &str) -> Result<(), BenchAbort> {
        self.check()?;
        let want = Some(chosen.to_string());
        if self
            .current
            .as_ref()
            .is_some_and(|l| l.forced != want && l.ready.precision != want)
        {
            self.current = None;
        }
        self.settled = want;
        self.precision = Some(chosen.to_string());
        Ok(())
    }

    /// `peak_rss_mb` / the card's VRAM rise.
    fn peaks(&self) -> (Value, Value) {
        (
            peak_rss_mb().map_or(Value::Null, |m| json!(m)),
            self.sampler
                .as_ref()
                .and_then(Sampler::vram_rise_mb)
                .map_or(Value::Null, |m| json!(m)),
        )
    }

    /// The whole benchmark. `Ok` once `bench_done` has been said.
    pub fn run(mut self) -> Result<(), BenchAbort> {
        let result = self.run_inner();
        if let Some(mut s) = self.sampler.take() {
            s.stop();
        }
        self.current = None;
        result
    }

    fn run_inner(&mut self) -> Result<(), BenchAbort> {
        self.origin = self.clock.monotonic();
        self.origin_instant = Instant::now();
        self.deadline = self.origin + self.budget().as_secs_f64();
        if self.op.budget_seconds.is_some() {
            tracing::info!(
                "benchmark {}: bounded to {:.0}s: no trial starts after that, and a search cut by it is incomplete",
                self.op.bid,
                self.budget().as_secs_f64()
            );
        }
        let names = sample_pages(&self.sample).map_err(BenchAbort::Fatal)?;
        if names.is_empty() {
            return Err(BenchAbort::Fatal(format!(
                "no page images found under {}",
                self.sample.display()
            )));
        }
        self.pages = names.len();
        let warm_pages = &names[..names.len().min(self.config.warmup_pages.max(1))];
        let warm = self.workspace.join("warm-up.cbz");
        write_prefix(&self.sample, warm_pages, &warm)
            .map_err(|e| BenchAbort::Fatal(format!("could not prepare the warm-up pages: {e}")))?;
        (self.catalog, self.runtimes) = self.pipeline.bench_catalog(&self.op.spec.engine);
        self.sampler = Some(Sampler::start(
            device_index(
                self.op
                    .spec
                    .pools
                    .stage_device
                    .get("engine")
                    .map(String::as_str),
            ),
            self.origin_instant,
            self.config.sample_interval,
        ));
        self.check()?;

        // Load once, as a session would (the row's mode decides the first format).
        let first = self.open(None, None).map_err(BenchAbort::Fatal)?;
        let loaded = self.since_origin();
        let report = first.runner.stats();
        self.keys = match &report {
            Some(r) if !r.stages.is_empty() => r.stages.iter().map(|s| s.key.clone()).collect(),
            _ => first.ready.stage_workers.keys().cloned().collect(),
        };
        let derived = self.widths_of(&first.ready);
        let asked_devices = first.ready.stage_device.clone();
        self.ceilings = self.ceilings_of(&*first.runner, report.as_ref(), &derived);
        self.precision = first.ready.precision.clone();
        let mut first = first;
        first.widths = derived.clone();
        self.current = Some(first);
        self.check()?;

        // A short discarded pass: the first trial does not pay for the first page.
        let warm_emissions = match self.feed(
            &warm,
            warm_pages.len(),
            1,
            0,
            &[],
            0,
            1,
            &derived,
            None,
            None,
            None,
            None,
        ) {
            Ok(done) => done.map(|d| d.emissions).unwrap_or_default(),
            Err(BenchAbort::Fatal(e)) => {
                return Err(BenchAbort::Fatal(format!("the warm-up pass failed: {e}")));
            }
            Err(e) => return Err(e),
        };
        let _ = std::fs::remove_file(&warm);
        let startup = warm_emissions
            .first()
            .copied()
            .unwrap_or_else(|| self.since_origin());
        tracing::info!(
            "benchmark {}: first page after {startup:.1}s (of which {loaded:.1}s was loading the models)",
            self.op.bid
        );
        let quick = self.quick();
        let tunable = self.tunable(&derived) && !self.op.precision_only && !quick;
        let usable = if quick {
            Vec::new()
        } else {
            self.precision_candidates()
        };
        let placements = if self.op.precision_only || quick {
            Vec::new()
        } else {
            engine_candidates(
                &self.op.spec.engine,
                self.op
                    .spec
                    .pools
                    .stage_device
                    .get("engine")
                    .map(String::as_str),
                asked_devices.get("engine").map_or("", String::as_str),
            )
        };
        let detects = if self.op.precision_only || quick {
            Vec::new()
        } else {
            detect_candidates(
                self.op.spec.detector.as_deref().unwrap_or(""),
                self.op
                    .spec
                    .pools
                    .stage_device
                    .get("detect")
                    .map(String::as_str),
                asked_devices.get("detect").map_or("", String::as_str),
            )
        };
        self.precision_cov = PhaseCoverage::of(&usable);
        self.engine_cov = PhaseCoverage::of(&placements);
        self.detect_cov = PhaseCoverage::of(&detects);
        self.width_cov = WidthCoverage {
            required: !self.op.precision_only,
            performed: false,
            stop: if self.op.precision_only {
                evidence::NOT_APPLICABLE
            } else {
                evidence::NOT_REACHED
            },
            searched_keys: Vec::new(),
        };
        // A placement phase's GPU trial is the previous phase's winner when there is one.
        let phase = usable.len()
            + placements
                .len()
                .saturating_sub(usize::from(!usable.is_empty()))
            + detects
                .len()
                .saturating_sub(usize::from(!usable.is_empty() || !placements.is_empty()));
        self.max_trials += phase;
        let mut ready = Map::new();
        ready.insert("startup_seconds".into(), r3(startup));
        ready.insert("model_load_seconds".into(), r3(loaded));
        ready.insert(
            "min_window_seconds".into(),
            float_value(self.config.rules.min_window_seconds),
        );
        ready.insert("pages".into(), json!(self.pages));
        ready.insert("tunable".into(), json!(tunable));
        ready.insert(
            "max_trials".into(),
            json!(if tunable { self.max_trials - phase } else { 1 } + phase),
        );
        ready.insert("stage_keys".into(), json!(self.keys));
        ready.insert("stage_device".into(), json!(asked_devices));
        ready.insert("stage_workers".into(), json!(self.map(&derived)));
        // Later model loads are said as `loading`, each trial as `measuring`.
        ready.insert("reports_phases".into(), json!(true));
        if quick {
            ready.insert("mode".into(), json!(BENCH_QUICK));
        }
        self.emit(Event::BenchReady {
            bid: self.bid(),
            detail: ready,
        });
        self.ready_said = true;
        *self.phase_said.lock() = "measuring";
        if quick {
            let run = self.quick_estimate(&derived)?;
            return self.finish_quick(run, &derived, &asked_devices);
        }

        let mut winner = if usable.is_empty() {
            None
        } else {
            self.precision_phase(&derived, &usable)?
        };
        let mut derived = derived;
        let mut tunable = tunable;
        if self.cut.is_none() && !placements.is_empty() {
            // When the CPU pool wins, the search starts from its own derivation and
            // ceilings.
            match self.engine_phase(&derived, winner, &placements)? {
                Some((t, widths)) => {
                    winner = Some(t);
                    derived = widths;
                    tunable = self.tunable(&derived);
                }
                None => winner = None,
            }
        }
        if self.cut.is_none() && !detects.is_empty() {
            // At the settled engine placement; when the CPU detects faster, the search
            // starts from that runner's derivation and ceilings.
            match self.detect_phase(&derived, winner, &detects)? {
                Some((t, widths)) => {
                    winner = Some(t);
                    derived = widths;
                    tunable = self.tunable(&derived);
                }
                None => winner = None,
            }
        }
        if self.cut.is_none()
            && let Some(p) = self.precision.as_ref().or(self
                .current
                .as_ref()
                .and_then(|l| l.ready.precision.as_ref()))
        {
            tracing::info!(
                "benchmark {}: the recognizer runs at {p} from here on",
                self.op.bid
            );
        }
        let searched = if self.cut.is_some() {
            winner.map(|w| (w, w, derived.clone()))
        } else if !tunable {
            tracing::info!(
                "benchmark {}: {}",
                self.op.bid,
                if self.op.precision_only {
                    "precision only; the pools stay as given"
                } else {
                    "nothing on this road can be widened; one trial only"
                }
            );
            if !self.op.precision_only {
                self.width_cov.stop = evidence::NOT_TUNABLE;
            }
            let baseline = match winner {
                Some(w) => Some(w),
                None => match self.trial(&derived, "auto", None)? {
                    Trialed::Measured(t) => Some(self.emit_trial(t, true)),
                    Trialed::Deadline => {
                        self.stop_short(evidence::DEADLINE);
                        None
                    }
                    Trialed::Clamped => {
                        self.stop_short(evidence::UNVERIFIED);
                        None
                    }
                },
            };
            if let Some(b) = baseline
                && let Some(why) = self.undecidable(b)
            {
                self.stop_short(why);
            }
            baseline.map(|b| (b, b, derived.clone()))
        } else {
            // `place()` finds nothing to move: the placement phases above tried the GPUs.
            self.search(&derived, winner)?
        };
        self.finish(&asked_devices, &derived, searched)
    }

    /// The quick first estimate: the sample fed at the row's own settings until one
    /// window after the fill, carried across feeds, is decided ([`quick_verdict`]). It
    /// is a baseline and nothing more: no other setting is tried.
    ///
    /// The first decision is final, with the pages it was made on: pages a runner
    /// still lets out after it (the rest of a batch, another volume) change nothing,
    /// though a failed page, a cancel or another runtime still means no estimate. The
    /// window ends at its limit after its first page whether or not another page comes
    /// ([`Self::feed`]'s `quick_limit`), and no feed starts past it.
    fn quick_estimate(&mut self, widths: &[u32]) -> Result<QuickRun, BenchAbort> {
        if self.current.as_ref().is_some_and(|l| l.renamed.is_some()) || self.runtime_changed() {
            // Another runtime reads than the format names: no evidence of anything.
            return Ok(QuickRun::nothing(quick_reason::UNVERIFIED));
        }
        let rules = self.config.rules.clone();
        let fill = bench_fill(self.pages);
        let limit = rules.min_window_seconds;
        // Where each feed after the first began (an index into the emissions): the edge
        // before it is a feed boundary, no part of the pipeline's rate.
        let marks: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let frozen: Mutex<Option<(QuickVerdict, usize)>> = Mutex::new(None);
        let stop = |all: &[f64]| {
            let mut first = frozen.lock();
            if first.is_some() {
                return true;
            }
            match quick_verdict(all, &marks.lock(), fill, limit, false) {
                QuickVerdict::Measuring => false,
                decided => {
                    *first = Some((decided, quick_decided_len(all, fill, limit)));
                    true
                }
            }
        };
        let mut emissions: Vec<f64> = Vec::new();
        let mut volumes: Vec<usize> = Vec::new();
        let mut repeat = self.carried.load(Ordering::SeqCst).max(1);
        let mut feeds = 0usize;
        let past_cutoff = |emissions: &[f64], now: f64| {
            quick_cutoff(emissions, fill, limit).is_some_and(|cut| now >= cut)
        };
        let (verdict, prefix) = loop {
            if past_cutoff(&emissions, self.since_origin()) {
                break (
                    quick_verdict(&emissions, &marks.lock(), fill, limit, true),
                    quick_decided_len(&emissions, fill, limit),
                );
            }
            {
                let mut marks = marks.lock();
                if !emissions.is_empty() && marks.last() != Some(&emissions.len()) {
                    marks.push(emissions.len());
                }
            }
            let Some(fed) = self.feed(
                &self.sample,
                self.pages,
                repeat,
                1,
                &emissions,
                fill,
                feeds + 1,
                widths,
                None,
                Some(&stop),
                Some(limit),
                None,
            )?
            else {
                break (
                    QuickVerdict::NoEstimate(evidence::DEADLINE),
                    quick_decided_len(&emissions, fill, limit),
                );
            };
            // Only a feed that started work is one (a refill stopped at its start is not).
            if fed.started > 0 {
                feeds += 1;
            }
            let grown = sized_repeat(self.pages, &fed.emissions, fed.seconds, repeat, &rules);
            emissions.extend(fed.emissions);
            volumes.extend(fed.volumes);
            if fed.failed_pages > 0 {
                tracing::warn!(
                    "benchmark {}: {} sample page(s) failed; no estimate",
                    self.op.bid,
                    fed.failed_pages
                );
                // Said with the pages it was decided on, when it was (a page that
                // failed as the feed drained after it still vetoes it).
                let at = frozen
                    .lock()
                    .take()
                    .map_or_else(|| quick_decided_len(&emissions, fill, limit), |(_, at)| at);
                break (QuickVerdict::NoEstimate(quick_reason::FAILED_PAGES), at);
            }
            if let Some((decided, at)) = frozen.lock().take() {
                break (decided, at);
            }
            let ended = fed.started == 0
                || feeds >= self.config.max_passes.max(1)
                || grown <= repeat
                || past_cutoff(&emissions, self.since_origin());
            match quick_verdict(&emissions, &marks.lock(), fill, limit, ended) {
                QuickVerdict::Measuring => repeat = grown,
                decided => break (decided, quick_decided_len(&emissions, fill, limit)),
            }
        };
        let marks = marks.into_inner();
        // The sample passes the decision rests on (a feed can run several).
        let mut passes: Vec<usize> = volumes[..prefix.min(volumes.len())].to_vec();
        passes.sort_unstable();
        passes.dedup();
        let verdict = match verdict {
            QuickVerdict::Estimate(mut q) => {
                q.window.passes = passes.len();
                q.window.short_window = q.window.window_seconds < rules.short_window_seconds;
                QuickVerdict::Estimate(q)
            }
            other => other,
        };
        Ok(QuickRun {
            verdict,
            feeds,
            measured: quick_measured(&emissions[..prefix], &marks, fill),
        })
    }

    /// The loaded runner reads at another format than it opened with (a GPU runtime
    /// that failed over): nothing it measured is evidence for the format it names.
    fn runtime_changed(&self) -> bool {
        self.current.as_ref().is_some_and(|l| {
            l.runner
                .precision_now()
                .is_some_and(|now| Some(&now) != l.ready.precision.as_ref())
        })
    }

    /// Say the quick estimate's `bench_done`: `outcome` [`ESTIMATE`], with the rate
    /// when the window was stable and the reason when it was not. It names no best, no
    /// pick and no widths to keep: the library shows it and keeps none of it.
    fn finish_quick(
        &mut self,
        run: QuickRun,
        widths: &[u32],
        asked_devices: &BTreeMap<String, String>,
    ) -> Result<(), BenchAbort> {
        // Whatever ended it (a decision, a failed page, the budget): a runner that reads
        // at another format by now measured nothing that format can be named for.
        let verdict = if self.runtime_changed() {
            QuickVerdict::NoEstimate(quick_reason::UNVERIFIED)
        } else {
            run.verdict
        };
        let (estimate, reason) = match verdict {
            QuickVerdict::Estimate(q) => {
                let rate = q.window.pages_per_second;
                let mut m = Map::new();
                m.insert("pages_per_second".into(), r4(rate));
                m.insert(
                    "seconds_per_page".into(),
                    if rate > 0.0 {
                        r4(1.0 / rate)
                    } else {
                        Value::Null
                    },
                );
                m.extend(q.to_map());
                (Value::Object(m), None)
            }
            QuickVerdict::NoEstimate(why) => (Value::Null, Some(why)),
            QuickVerdict::Measuring => (Value::Null, Some(evidence::NOT_REACHED)),
        };
        match reason {
            None => tracing::info!(
                "benchmark {}: a first estimate of {} pages/s; the full search follows",
                self.op.bid,
                estimate["pages_per_second"]
            ),
            Some(why) => tracing::info!(
                "benchmark {}: no first estimate ({why}); the full search follows",
                self.op.bid
            ),
        }
        let m = &run.measured;
        tracing::info!(
            "benchmark {}: the first-estimate window held {} page(s) over {} s after the fill, in {} feed(s), with {} feed boundary(ies) left out ({} s)",
            self.op.bid,
            m["pages_measured"],
            m["window_seconds"],
            run.feeds,
            m["boundaries"],
            m["boundary_seconds"]
        );
        let mut done = Map::new();
        done.insert("mode".into(), json!(BENCH_QUICK));
        done.insert("feeds".into(), json!(run.feeds));
        done.insert("measured".into(), Value::Object(run.measured));
        done.insert("outcome".into(), json!(ESTIMATE));
        done.insert("reason".into(), json!(reason));
        done.insert("estimate".into(), estimate);
        done.insert("baseline".into(), Value::Null);
        done.insert("best".into(), Value::Null);
        // A disputed format is not named: what ran is not known.
        if let Some(p) = self
            .current
            .as_ref()
            .and_then(|l| l.ready.precision.clone())
            .filter(|_| reason != Some(quick_reason::UNVERIFIED))
        {
            done.insert("precision".into(), json!(p));
            done.insert("precision_mode".into(), json!(self.mode));
        }
        // The runner goes before the machine hears the benchmark ended: the library
        // releases the machine on `bench_done`, and its next session may need the
        // card this runner holds.
        self.current = None;
        done.insert("stage_workers".into(), Value::Object(self.map(widths)));
        done.insert("stage_device".into(), json!(asked_devices));
        done.insert(
            "target_window_seconds".into(),
            float_value(QUICK_TARGET_SECONDS),
        );
        done.insert(
            "limit_window_seconds".into(),
            float_value(self.config.rules.min_window_seconds),
        );
        let (rss, vram) = self.peaks();
        done.insert("peak_rss_mb".into(), rss);
        done.insert("peak_vram_mb".into(), vram);
        done.insert("evidence".into(), json!(self.said_evidence()));
        done.insert(
            "request".into(),
            json!({
                "bid": self.op.bid,
                "precision_only": self.op.precision_only,
                "spec": self.op.spec,
                "mode": BENCH_QUICK,
            }),
        );
        self.check()?;
        self.emit(Event::BenchDone {
            bid: self.bid(),
            detail: done,
        });
        Ok(())
    }

    /// The evidence version a `bench_done` says: this build's ([`BENCH_EVIDENCE`]), or the
    /// one the library asked for when it is older. Each version's `bench_done` holds all
    /// an earlier one did (version 2 added the untimed pass: a candidate whose GPU side
    /// is new to the benchmark is not timed on its first pass over the sample, and
    /// decides nothing, `not_warm`, when that pass is not over within the bound), so a
    /// library that checks version 1 keeps reading this build's results.
    fn said_evidence(&self) -> u32 {
        match self.op.evidence {
            0 => BENCH_EVIDENCE,
            asked => asked.min(BENCH_EVIDENCE),
        }
    }

    /// Say `bench_done`: the result, what each phase covered and whether the search
    /// finished. To a library that does not check the evidence (`BenchOp.evidence` 0) a
    /// search that did not finish is said as `fatal` instead, so it keeps what it had.
    fn finish(
        &mut self,
        asked_devices: &BTreeMap<String, String>,
        derived: &[u32],
        searched: Option<(usize, usize, Vec<u32>)>,
    ) -> Result<(), BenchAbort> {
        let complete = self.cut.is_none()
            && searched.is_some()
            && [&self.precision_cov, &self.engine_cov, &self.detect_cov]
                .iter()
                .all(|c| evidence::finished(c.stop))
            && (!self.width_cov.required || evidence::finished(self.width_cov.stop));
        let reason = if complete {
            None
        } else {
            Some(self.cut.unwrap_or(evidence::NOT_REACHED))
        };
        let per_page = |pps: f64| {
            if pps > 0.0 {
                r4(1.0 / pps)
            } else {
                Value::Null
            }
        };
        let mut done = Map::new();
        match &searched {
            Some((baseline, best, widths)) => {
                let (b, w) = (&self.trials[*baseline], &self.trials[*best]);
                let mut base = Map::new();
                base.insert("pages_per_second".into(), r4(b.pages_per_second()));
                base.insert("seconds_per_page".into(), per_page(b.pages_per_second()));
                base.extend(b.window.to_map());
                let mut top = Map::new();
                top.insert("trial".into(), json!(w.n));
                top.insert(
                    "stage_workers".into(),
                    Value::Object(
                        self.keys
                            .iter()
                            .zip(widths.iter().zip(derived))
                            .filter(|(_, (w, d))| w != d)
                            .map(|(k, (w, _))| (k.clone(), json!(w)))
                            .collect(),
                    ),
                );
                top.insert("queue_capacity".into(), json!({}));
                // Where the winning trial ran, never where the last runner happens to be.
                top.insert(
                    "stage_device".into(),
                    Value::Object(
                        w.stage_device
                            .iter()
                            .filter(|(k, v)| {
                                asked_devices
                                    .get(*k)
                                    .is_some_and(|a| v.as_str() != Some(a.as_str()))
                            })
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    ),
                );
                top.insert("pages_per_second".into(), r4(w.pages_per_second()));
                top.insert("seconds_per_page".into(), per_page(w.pages_per_second()));
                top.insert(
                    "speedup".into(),
                    if b.pages_per_second() > 0.0 {
                        r4(w.pages_per_second() / b.pages_per_second())
                    } else {
                        float_value(1.0)
                    },
                );
                top.extend(w.window.to_map());
                done.insert("baseline".into(), Value::Object(base));
                done.insert("best".into(), Value::Object(top));
            }
            None => {
                done.insert("baseline".into(), Value::Null);
                done.insert("best".into(), Value::Null);
            }
        }
        if let Some(p) = &self.precision {
            done.insert("precision".into(), json!(p));
            done.insert("precision_mode".into(), json!(self.mode));
        }
        if !self.precision_trials.is_empty() || !self.unrunnable.is_empty() {
            let chosen = if complete {
                self.precision.clone()
            } else {
                None
            };
            let mut trials: Vec<Value> = Vec::new();
            for candidate in &self.candidates {
                if self.unrunnable.contains(candidate) {
                    trials.push(json!({
                        "precision": candidate,
                        "pages_per_second": float_value(0.0),
                        "chosen": false,
                    }));
                    continue;
                }
                for n in &self.precision_trials {
                    let t = &self.trials[n - 1];
                    if t.precision.as_deref() == Some(candidate.as_str()) {
                        let mut entry = json!({
                            "precision": t.precision,
                            "pages_per_second": r4(t.pages_per_second()),
                            "chosen": t.precision.is_some() && t.precision == chosen,
                            "trial": t.n,
                        });
                        // Its zero is no rate: a challenger that did not warm up in
                        // time (the one ordered verdict says so).
                        if t.not_adopted() {
                            entry["not_adopted"] = json!(true);
                        }
                        trials.push(entry);
                    }
                }
            }
            done.insert("precision_trials".into(), Value::Array(trials));
            done.insert("precision_why".into(), json!(self.precision_why));
        }
        let (rss, vram) = self.peaks();
        done.insert("peak_rss_mb".into(), rss);
        done.insert("peak_vram_mb".into(), vram);
        done.insert("evidence".into(), json!(self.said_evidence()));
        // The request this answers, as it came: the library keeps a result only for the
        // very benchmark, mode and row it sent.
        done.insert(
            "request".into(),
            json!({
                "bid": self.op.bid,
                "precision_only": self.op.precision_only,
                "spec": self.op.spec,
            }),
        );
        done.insert(
            "outcome".into(),
            json!(if complete {
                evidence::COMPLETE
            } else {
                evidence::INCOMPLETE
            }),
        );
        done.insert("reason".into(), json!(reason));
        done.insert(
            "target_window_seconds".into(),
            float_value(self.config.rules.min_window_seconds),
        );
        done.insert(
            "measured_window_seconds".into(),
            // An unmeasured trial (its untimed pass did not warm in time, or failed) has
            // no window to be the shortest.
            self.trials
                .iter()
                .filter(|t| t.untimed.as_ref().is_none_or(|u| !u.not_warm && !u.failed))
                .map(|t| t.window.window_seconds)
                .reduce(f64::min)
                .map_or(Value::Null, r3),
        );
        let mut coverage = Map::new();
        coverage.insert(evidence::PRECISION.into(), self.precision_cov.to_value());
        coverage.insert(
            evidence::ENGINE_PLACEMENT.into(),
            self.engine_cov.to_value(),
        );
        coverage.insert(
            evidence::DETECT_PLACEMENT.into(),
            self.detect_cov.to_value(),
        );
        coverage.insert(evidence::WIDTH.into(), self.width_cov.to_value());
        done.insert("coverage".into(), Value::Object(coverage));
        // A cancel that came during the last load or the assembly is a cancel.
        self.check()?;
        if !complete && self.op.evidence == 0 {
            return Err(BenchAbort::Fatal(format!(
                "the benchmark did not finish its search ({}), so nothing it measured is kept",
                reason.unwrap_or(evidence::NOT_REACHED)
            )));
        }
        self.emit(Event::BenchDone {
            bid: self.bid(),
            detail: done,
        });
        Ok(())
    }
}

/// A trial's format on the row: its precision forced, and for a backend-qualified
/// candidate (`fp32@ncnn`) the backend as the pick (the engines resolve the pair).
fn apply_format(spec: &mut RowSpec, fmt: &str) {
    spec.precision = policy::base_format(fmt).to_string();
    if policy::format_backend(fmt).is_some() {
        spec.precision_pick = Some(fmt.to_string());
    }
}

/// A catalog device as [`phases::row_precision_candidates`] reads it.
fn device_formats(d: &bunko_proto::Device) -> phases::DeviceFormats<'_> {
    phases::DeviceFormats {
        formats: &d.formats,
        format_engines: &d.format_engines,
        provider: d.provider.as_deref(),
        arch: d.arch.as_deref(),
    }
}

/// The precision candidates a row of `engine` in precision `mode` tries on `device`.
fn row_precision_candidates(
    engine: &str,
    mode: &str,
    device: Option<&bunko_proto::Device>,
) -> Vec<String> {
    phases::row_precision_candidates(engine, mode, device.map(device_formats))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_backend_candidate_is_its_precision_plus_a_pick() {
        let row = || -> bunko_proto::RowSpec {
            serde_json::from_value(serde_json::json!({
                "id": "g-1", "name": "hayai", "engine": "hayai-nova", "precision": "auto-accuracy"
            }))
            .unwrap()
        };
        let mut spec = row();
        super::apply_format(&mut spec, "fp32@ncnn");
        assert_eq!(spec.precision, "fp32");
        assert_eq!(spec.precision_pick.as_deref(), Some("fp32@ncnn"));
        let mut spec = row();
        super::apply_format(&mut spec, "fp16");
        assert_eq!(
            (spec.precision.as_str(), spec.precision_pick),
            ("fp16", None)
        );
    }

    use super::*;

    #[test]
    fn budget_and_ceilings_match_the_engines() {
        assert_eq!(host_worker_budget(32, 1), 14);
        assert_eq!(host_worker_budget(16, 1), 6);
        assert_eq!(host_worker_budget(16, 2), 2);
        assert_eq!(host_worker_budget(4, 1), 1);
        assert!(physical_cpu_count() >= 1 && logical_cpu_count() >= 1);
        let gpu = crate::pipeline::StageReport {
            key: "engine".into(),
            device: "gpu:0".into(),
            device_bound: true,
            ..Default::default()
        };
        let cpu = crate::pipeline::StageReport {
            device: "cpu".into(),
            ..gpu.clone()
        };
        assert_eq!(estimated_ceiling(Some(&gpu), "hayai-nova", 14, 2), 8);
        assert_eq!(estimated_ceiling(Some(&gpu), "hayai-nova", 3, 1), 3);
        assert_eq!(estimated_ceiling(Some(&cpu), "hayai-nova", 14, 1), 1);
        assert_eq!(estimated_ceiling(None, "hayai-nova", 14, 6), 8);
        assert_eq!(estimated_ceiling(None, "ppocr-manga", 14, 2), 4);
        assert_eq!(
            estimated_ceiling(None, "hayai-nova", 2, 6),
            6,
            "never below the derivation"
        );
    }

    /// A text-box recognizer's engine stage on the CPU is a pool (not device-bound): the
    /// fallback ceiling lets it widen to the job's physical cores, like the planner.
    #[test]
    fn a_pooled_cpu_engine_stage_may_widen() {
        let pool = crate::pipeline::StageReport {
            key: "engine".into(),
            device: "cpu".into(),
            device_bound: false,
            ..Default::default()
        };
        // a 24-core SMT host, one job: budget 22, the planner's ceiling 24
        assert_eq!(ceiling_on(Some(&pool), "nar-small", 22, 1, 24), 24);
        assert_eq!(ceiling_on(Some(&pool), "charspot-small", 22, 1, 24), 24);
        assert_eq!(
            ceiling_on(Some(&pool), "nar-small", 22, 30, 24),
            30,
            "never below the derivation"
        );
        // a 2-core host: its cores
        assert_eq!(ceiling_on(Some(&pool), "nar-small", 1, 1, 2), 2);
        // any other engine's CPU stage that is not device-bound keeps the pooled cap,
        // whatever the host's cores
        for physical in [2, 24] {
            assert_eq!(ceiling_on(Some(&pool), "fake", 3, 1, physical), 3);
            assert_eq!(ceiling_on(Some(&pool), "fake", 22, 1, physical), 8);
        }
        // a detect stage beside it keeps the pooled cap
        let detect = crate::pipeline::StageReport {
            key: "detect".into(),
            ..pool.clone()
        };
        assert_eq!(estimated_ceiling(Some(&detect), "nar-small", 22, 4), 8);
    }

    fn stage(key: &str, device: &str, device_bound: bool) -> crate::pipeline::StageReport {
        crate::pipeline::StageReport {
            key: key.into(),
            device: device.into(),
            device_bound,
            ..Default::default()
        }
    }

    #[test]
    fn a_gpu_text_box_engine_stage_is_capped_like_any_gpu_stage() {
        let s = stage("engine", "gpu:0", true);
        assert_eq!(ceiling_on(Some(&s), "nar-small", 6, 1, 24), 6);
        assert_eq!(ceiling_on(Some(&s), "nar-small", 12, 1, 24), 8);
    }

    #[test]
    fn a_gpu_text_box_engine_is_tried_on_the_cpu_too() {
        assert_eq!(
            engine_candidates("nar-small", None, "gpu:0"),
            ["gpu:0", "cpu"]
        );
        assert_eq!(
            engine_candidates("charspot-small", Some("auto"), "gpu:1"),
            ["gpu:1", "cpu"]
        );
        assert!(engine_candidates("nar-small", Some("gpu:0"), "gpu:0").is_empty()); // pinned
        assert!(engine_candidates("nar-small", Some("cpu"), "cpu").is_empty());
        assert!(engine_candidates("nar-small", None, "cpu").is_empty());
        assert!(engine_candidates("hayai-nova", None, "gpu:0").is_empty());
    }

    #[test]
    fn a_gpu_detect_stage_is_tried_on_the_cpu_too() {
        assert_eq!(
            detect_candidates("animetext-blocks", None, "gpu:0"),
            ["gpu:0", "cpu"]
        );
        assert_eq!(
            detect_candidates("animetext-blocks", Some("auto"), "gpu:1"),
            ["gpu:1", "cpu"]
        );
        assert!(detect_candidates("animetext-blocks", Some("gpu:0"), "gpu:0").is_empty()); // pinned
        assert!(detect_candidates("animetext-blocks", None, "cpu").is_empty());
        assert!(detect_candidates("ppocr-manga", None, "gpu:0").is_empty());
        assert_eq!(
            ceiling_on(
                Some(&stage("detect", "gpu:0", false)),
                "nar-small",
                8,
                2,
                24
            ),
            4
        );
        assert_eq!(
            ceiling_on(
                Some(&stage("detect", "gpu:0", false)),
                "nar-small",
                3,
                1,
                24
            ),
            3
        );
    }

    /// Narrowing is held to the fastest trial so far: the GPU run's detect stage went
    /// 16.3 (start), 18.6, 19.8, 18.7, 16.7 pages/s; held to the start each step
    /// "held" and the search ended on the slowest but one. Held to the peak, it stops
    /// at 19.8.
    #[test]
    fn narrowing_is_held_to_the_fastest_so_far() {
        let mut peak = 16.299;
        let mut kept = Vec::new();
        for rate in [18.564, 19.765, 18.691, 16.732] {
            match narrowing_holds(rate, peak) {
                Some(p) => {
                    peak = p;
                    kept.push(rate);
                }
                None => break,
            }
        }
        assert_eq!(kept, [18.564, 19.765]);
        assert_eq!(peak, 19.765);
        // Within 1% of the peak holds (a narrower stage that costs nothing).
        assert_eq!(narrowing_holds(19.6, 19.765), Some(19.765));
    }

    #[test]
    fn the_gpu_keeps_a_five_percent_tie() {
        assert!(!cpu_beats_gpu(10.0, 10.4)); // 10.0 >= 10.4 * 0.95
        assert!(cpu_beats_gpu(10.0, 10.6)); // 10.0 <  10.07
        assert!(cpu_beats_gpu(0.0, 1.0)); // a GPU trial that measured nothing
        assert!(!cpu_beats_gpu(8.5, 6.0)); // the RX 9070 XT against a 24-core pool (spec §5)
        assert!(!cpu_beats_gpu(0.0, 0.0)); // nothing measured either way: the GPU stays
    }

    /// The server can pick a volume of JPEG XL pages as the sample: its pages count.
    #[test]
    fn jxl_sample_pages() {
        let dir = tempfile::tempdir().unwrap();
        let sample = dir.path().join("s.cbz");
        {
            let mut w = zip::ZipWriter::new(std::fs::File::create(&sample).unwrap());
            let o = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for name in ["v/10.jxl", "v/2.JXL", "v/info.txt"] {
                w.start_file(name, o).unwrap();
                w.write_all(name.as_bytes()).unwrap();
            }
            w.finish().unwrap();
        }
        assert_eq!(sample_pages(&sample).unwrap(), ["v/2.JXL", "v/10.jxl"]);
    }

    #[test]
    fn sample_pages_and_warm_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let sample = dir.path().join("s.cbz");
        {
            let f = std::fs::File::create(&sample).unwrap();
            let mut w = zip::ZipWriter::new(f);
            let o = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for name in ["0010_b.jpg", "0002_a.png", "notes.txt", "0001_a.jpg"] {
                w.start_file(name, o).unwrap();
                w.write_all(name.as_bytes()).unwrap();
            }
            w.finish().unwrap();
        }
        let pages = sample_pages(&sample).unwrap();
        assert_eq!(pages, ["0001_a.jpg", "0002_a.png", "0010_b.jpg"]);
        let warm = dir.path().join("w.cbz");
        write_prefix(&sample, &pages[..2], &warm).unwrap();
        assert_eq!(sample_pages(&warm).unwrap(), ["0001_a.jpg", "0002_a.png"]);
    }

    /// `row_precision_candidates` over a one-device catalog entry (`gpu:0` on ROCm, or
    /// the CPU) with `formats`.
    fn candidates_on(engine: &str, mode: &str, device: &str, formats: &[&str]) -> Vec<String> {
        let device = bunko_proto::Device {
            id: device.into(),
            formats: formats.iter().map(|f| f.to_string()).collect(),
            provider: Some(if device == "cpu" { "cpu" } else { "rocm" }.into()),
            arch: Some("gfx1201".into()),
            ..Default::default()
        };
        row_precision_candidates(engine, mode, Some(&device))
    }

    /// O2: a nar-small row's balanced and speed modes try fp16 and fp32 on a GPU; its
    /// accuracy mode is fp16 there without a trial; the CPU and charspot-small try
    /// nothing.
    #[test]
    fn nar_precision_trials_on_a_gpu() {
        assert_eq!(
            candidates_on("nar-small", "auto-balanced", "gpu:0", &["fp32", "fp16"]),
            ["fp16", "fp32"]
        );
        assert_eq!(
            candidates_on("nar-small", "auto-speed", "gpu:0", &["fp32", "fp16"]),
            ["fp16", "fp32"]
        );
        assert!(candidates_on("nar-small", "auto-accuracy", "gpu:0", &["fp32", "fp16"]).is_empty());
        assert!(candidates_on("nar-small", "auto-speed", "cpu", &["fp32"]).is_empty());
        assert!(
            candidates_on("charspot-small", "auto-speed", "gpu:0", &["fp32", "fp16"]).is_empty()
        );
    }
}
