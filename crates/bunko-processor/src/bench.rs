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
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bunko_proto::{BenchMode, BenchOp, Catalog, Event, RowSpec};
use bunko_sched::bench::{
    BENCH_BUDGET_SECONDS, BENCH_GAIN, BENCH_HOLD, BENCH_LOAD_WARMUP_TIMEOUT_SECONDS,
    BENCH_MAX_PASSES, BENCH_MAX_TRIALS, BENCH_NO_EMISSION_TIMEOUT_SECONDS, BENCH_PROGRESS_INTERVAL,
    BENCH_QUICK_BUDGET_SECONDS, BENCH_QUICK_MAX_WINDOW_SECONDS, BENCH_QUICK_MIN_PAGES,
    BENCH_QUICK_STABILITY, BENCH_QUICK_WINDOW_SECONDS, BENCH_WARMUP_PAGES, BenchWindow,
    QuickVerdict, WindowRules, bench_fill, bench_window, evaluate_quick_window, sized_repeat,
};
use bunko_sched::congestion::{summarize, widen_target};
use bunko_sched::precision as policy;
use bunko_sched::py::{float_value, round_int, round_to};
use bunko_sched::rate::{Clock, SystemClock};
use parking_lot::{Condvar, Mutex};
use serde_json::{Map, Value, json};

use crate::pipeline::{
    CancelToken, OpenPurpose, PagePipeline, PageProgress, PipelineReport, ReadyInfo, RunError,
    VolumeMeta, VolumeRunner,
};
use crate::utilization::{Sampler, device_index, peak_rss_mb};

/// The numbers a benchmark runs by (0.5.2's constants). Tests shrink them.
#[derive(Clone)]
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
    /// Target post-fill window for a quick preview estimate.
    pub quick_window_seconds: f64,
    /// Upper post-fill window bound when extending a noisy or sparse quick preview.
    pub quick_max_window_seconds: f64,
    /// Minimum post-fill emissions required for a confident quick preview.
    pub quick_min_pages: usize,
    /// Maximum split-half relative rate drift for a quick preview.
    pub quick_stability: f64,
    /// Separate time budget for a quick preview measurement.
    pub quick_budget: Duration,
    /// Separate timeout for model load and warm-up before measurement starts.
    pub load_warmup_timeout: Duration,
    /// Cancel a feed if no page emissions arrive for this long.
    pub no_emission_timeout: Duration,
    /// Whether the library server negotiated `bench-modes-v1` (explicit outcomes and
    /// quick mode). When false (legacy server), partial/incomplete runs never emit
    /// ordinary `bench_done` and quick mode is refused.
    pub server_supports_bench_modes: bool,
    /// Optional injectable clock for deterministic tests; None uses [`SystemClock`].
    pub clock: Option<Arc<dyn Clock>>,
}

impl std::fmt::Debug for BenchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BenchConfig")
            .field("max_trials", &self.max_trials)
            .field("budget", &self.budget)
            .field("warmup_pages", &self.warmup_pages)
            .field("progress_interval", &self.progress_interval)
            .field("max_passes", &self.max_passes)
            .field("rules", &self.rules)
            .field("sample_interval", &self.sample_interval)
            .field("jobs", &self.jobs)
            .field("workers_budget", &self.workers_budget)
            .field("quick_window_seconds", &self.quick_window_seconds)
            .field("quick_max_window_seconds", &self.quick_max_window_seconds)
            .field("quick_min_pages", &self.quick_min_pages)
            .field("quick_stability", &self.quick_stability)
            .field("quick_budget", &self.quick_budget)
            .field("load_warmup_timeout", &self.load_warmup_timeout)
            .field("no_emission_timeout", &self.no_emission_timeout)
            .field(
                "server_supports_bench_modes",
                &self.server_supports_bench_modes,
            )
            .field("custom_clock", &self.clock.is_some())
            .finish()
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
            quick_window_seconds: BENCH_QUICK_WINDOW_SECONDS,
            quick_max_window_seconds: BENCH_QUICK_MAX_WINDOW_SECONDS,
            quick_min_pages: BENCH_QUICK_MIN_PAGES,
            quick_stability: BENCH_QUICK_STABILITY,
            quick_budget: Duration::from_secs_f64(BENCH_QUICK_BUDGET_SECONDS),
            load_warmup_timeout: Duration::from_secs_f64(BENCH_LOAD_WARMUP_TIMEOUT_SECONDS),
            no_emission_timeout: Duration::from_secs_f64(BENCH_NO_EMISSION_TIMEOUT_SECONDS),
            server_supports_bench_modes: false,
            clock: None,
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

/// The engine-stage placements a benchmark tries for this row: `[placed, "cpu"]` for a
/// text-box recognizer (charspot-small, nar-small) that the engines `placed` on a GPU
/// while the row left its engine stage unpinned (`asked` None or `auto`: a benchmark
/// keeps the row's device pins), else none. On the CPU a text-box recognizer is a pool
/// over every core, so a weak card can be slower than the host it sits in.
fn engine_candidates(engine: &str, asked: Option<&str>, placed: &str) -> Vec<String> {
    let textbox = matches!(engine, "charspot-small" | "nar-small");
    let unpinned = asked.is_none_or(|a| a.is_empty() || a == "auto");
    if textbox && unpinned && placed.starts_with("gpu") {
        vec![placed.to_string(), "cpu".to_string()]
    } else {
        Vec::new()
    }
}

/// The detect-stage placements a benchmark tries for this row: `[placed, "cpu"]` for the
/// AnimeText block detector (`animetext-blocks`) that the engines `placed` (the first
/// load's `stage_device.detect`) on a GPU while the row left its detect stage unpinned
/// (`asked` None or `auto`: a benchmark keeps the row's device pins), else none. A weak
/// card beside a busy engine can detect slower than the host's cores.
fn detect_candidates(detector: &str, asked: Option<&str>, placed: &str) -> Vec<String> {
    let unpinned = asked.is_none_or(|a| a.is_empty() || a == "auto");
    if detector == "animetext-blocks" && unpinned && placed.starts_with("gpu") {
        vec![placed.to_string(), "cpu".to_string()]
    } else {
        Vec::new()
    }
}

/// Whether the CPU trial of [`engine_candidates`] (or [`detect_candidates`]) wins: the GPU keeps a tie within
/// [`policy::PRECISION_TIE`] (5%), as the more accurate format does in
/// `pick_precision`.
/// A narrowing step measured at `rate` against the `peak` so far: `Some(new peak)`
/// when it holds (within [`BENCH_HOLD`] of the peak; a faster one raises it), `None`
/// when it costs more than that.
fn narrowing_holds(rate: f64, peak: f64) -> Option<f64> {
    (rate >= peak * (1.0 - BENCH_HOLD)).then_some(rate.max(peak))
}

fn cpu_beats_gpu(gpu_pps: f64, cpu_pps: f64) -> bool {
    gpu_pps < cpu_pps * (1.0 - policy::PRECISION_TIE)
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

/// Per-phase coverage for precision, engine placement, and detect placement.
#[derive(Debug, Clone, Default)]
struct PhaseCoverage {
    required: bool,
    expected: Vec<String>,
    tried: Vec<String>,
    load_failed: Vec<String>,
    skipped: Vec<String>,
    completed: Vec<String>,
    done: bool,
    stop_reason: String,
}

impl PhaseCoverage {
    fn not_applicable() -> Self {
        PhaseCoverage {
            required: false,
            done: true,
            stop_reason: "not_applicable".to_string(),
            ..Default::default()
        }
    }

    fn quick_preview() -> Self {
        PhaseCoverage {
            required: false,
            done: false,
            stop_reason: "quick_preview".to_string(),
            ..Default::default()
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "required": self.required,
            "expected": self.expected,
            "tried": self.tried,
            "load_failed": self.load_failed,
            "skipped": self.skipped,
            "completed": self.completed,
            "done": self.done,
            "stop_reason": self.stop_reason,
        })
    }
}

/// Coverage for the width-search phase.
#[derive(Debug, Clone, Default)]
struct WidthSearchCoverage {
    required: bool,
    performed: bool,
    completed: bool,
    stop_reason: String,
    /// Stage keys actually varied and compared during widening or narrowing.
    searched_keys: Vec<String>,
}

impl WidthSearchCoverage {
    fn record_searched_key(&mut self, key: &str) {
        if !self.searched_keys.iter().any(|k| k == key) {
            self.searched_keys.push(key.to_string());
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "required": self.required,
            "performed": self.performed,
            "completed": self.completed,
            "stop_reason": self.stop_reason,
            "searched_keys": self.searched_keys,
        })
    }
}

/// Result of attempting to run one measured trial.
enum TrialResult {
    /// Trial ran and was pushed at this index in `self.trials`.
    Measured(usize),
    /// The search deadline expired before the first feed started; nothing was fed.
    Deadline,
}

/// Stop condition evaluated on each successful page emission in a feed.
#[derive(Debug, Clone, Copy)]
enum FeedStop {
    None,
    FullWindow(f64),
    Quick {
        min_window: f64,
        max_window: f64,
        min_pages: usize,
        stability: f64,
    },
}

struct FeedOutcome {
    seconds: f64,
    emissions: Vec<f64>,
    failed_emissions: usize,
    timed_out: Option<&'static str>,
}

struct MeasuredTrial {
    seconds: f64,
    window: BenchWindow,
    report: PipelineReport,
    failed_emissions: usize,
    cut_by_deadline: bool,
    timed_out: Option<&'static str>,
}

type SearchOutcome = (Option<usize>, Option<usize>, Vec<u32>);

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
    /// Failed page emissions counted at the sink before child cancellation.
    failed_emissions: usize,
    /// True when the measurement's refeed loop was cut by the search deadline.
    cut_by_deadline: bool,
    /// Set when the feed watchdog cancelled this trial.
    timed_out: Option<&'static str>,
}

impl Trial {
    fn pages_per_second(&self) -> f64 {
        self.window.pages_per_second
    }

    fn short_window(&self) -> bool {
        self.window.short_window
    }

    /// True only when this trial reached the full target window with finite positive
    /// throughput, zero failed emissions, and no deadline or timeout cut.
    fn is_decidable(&self, min_window: f64) -> bool {
        !self.short_window()
            && !self.cut_by_deadline
            && self.timed_out.is_none()
            && self.failed_emissions == 0
            && self.window.window_seconds >= min_window
            && self.pages_per_second().is_finite()
            && self.pages_per_second() > 0.0
    }

    fn non_decidable_reason(&self) -> &'static str {
        if self.cut_by_deadline {
            "deadline"
        } else if let Some(why) = self.timed_out {
            why
        } else if self.failed_emissions > 0 {
            "failed_emissions"
        } else if self.window.window_seconds <= 0.0 {
            "zero_span"
        } else {
            "short_window"
        }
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
        if self.failed_emissions > 0 {
            m.insert("failed_emissions".into(), json!(self.failed_emissions));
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
    origin_mono: f64,
    deadline_mono: f64,
    origin_instant: Instant,
    catalog: Catalog,
    sampler: Option<Sampler>,
    current: Option<Loaded>,
    keys: Vec<String>,
    ceilings: Vec<u32>,
    trials: Vec<Trial>,
    max_trials: usize,
    bench_mode: BenchMode,
    mode: &'static str,
    /// The format every later runner is forced to once the precision phase settled.
    settled: Option<String>,
    /// What the recognizer runs at (None: the engine fixes its own).
    precision: Option<String>,
    precision_trials: Vec<usize>,
    /// Candidates of the precision phase that would not load here (no compiled package
    /// for this card): reported at 0 pages/s, so the library sees every candidate it
    /// expects tried and does not ask for the benchmark again and again.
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
    precision_cov: PhaseCoverage,
    engine_cov: PhaseCoverage,
    detect_cov: PhaseCoverage,
    width_cov: WidthSearchCoverage,
    /// True once `Event::BenchReady` has been emitted so subsequent model opens report
    /// `BenchProgress { phase: "loading" }` and trial starts report `phase: "measuring"`.
    ready_sent: bool,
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
        let clock: Arc<dyn Clock> = config
            .clock
            .clone()
            .unwrap_or_else(|| Arc::new(SystemClock::default()));
        let origin_mono = clock.monotonic();
        let origin_instant = Instant::now();
        let bench_mode = op.effective_mode();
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
            origin_mono,
            deadline_mono: origin_mono + config.budget.as_secs_f64(),
            origin_instant,
            catalog: Catalog::default(),
            sampler: None,
            current: None,
            keys: Vec::new(),
            ceilings: Vec::new(),
            trials: Vec::new(),
            max_trials: config.max_trials.max(1),
            bench_mode,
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
            precision_cov: PhaseCoverage::not_applicable(),
            engine_cov: PhaseCoverage::not_applicable(),
            detect_cov: PhaseCoverage::not_applicable(),
            width_cov: WidthSearchCoverage::default(),
            ready_sent: false,
        }
    }

    fn open_purpose(&self) -> OpenPurpose {
        match self.bench_mode {
            BenchMode::Full => OpenPurpose::BenchmarkFull,
            BenchMode::Quick => OpenPurpose::BenchmarkQuick,
        }
    }

    /// The search's budget: the processor's own, or less when the library bounds it.
    fn budget(&self) -> Duration {
        let base = match self.bench_mode {
            BenchMode::Full => self.config.budget,
            BenchMode::Quick => self.config.quick_budget,
        };
        match self.op.budget_seconds {
            Some(s) if s.is_finite() && s > 0.0 => base.min(Duration::from_secs_f64(s)),
            _ => base,
        }
    }

    fn now_mono(&self) -> f64 {
        self.clock.monotonic()
    }

    fn emit(&self, event: Event) {
        (self.say)(event);
    }

    fn bid(&self) -> String {
        self.op.bid.clone()
    }

    fn since_origin(&self) -> f64 {
        (self.now_mono() - self.origin_mono).max(0.0)
    }

    fn deadline_expired(&self) -> bool {
        self.now_mono() >= self.deadline_mono
    }

    fn trial_cap_reached(&self) -> bool {
        self.trials.len() >= self.max_trials
    }

    fn check(&self) -> Result<(), BenchAbort> {
        if self.cancel.is_cancelled() {
            Err(BenchAbort::Cancelled)
        } else {
            Ok(())
        }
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
        let mut spec = self.op.spec.clone();
        if self.bench_mode == BenchMode::Quick {
            // Quick preview measures one fixed-width baseline using the actual machine
            // pools, pins, resolved placement and current supported pick or fallback.
            return spec;
        }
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

    fn emit_phase(&self, phase: &str) {
        if !self.ready_sent {
            return;
        }
        let mut detail = Map::new();
        detail.insert("phase".into(), json!(phase));
        detail.insert("trial".into(), json!(self.trials.len() + 1));
        detail.insert("pass_index".into(), json!(0));
        self.emit(Event::BenchProgress {
            bid: self.bid(),
            detail,
        });
    }

    fn open(&self, widths: Option<&[u32]>, precision: Option<&str>) -> Result<Loaded, String> {
        self.emit_phase("loading");
        let spec = self.spec_for(widths, precision);
        let purpose = self.open_purpose();
        // Freeze live width tuning (B2) on every benchmark open via OpenPurpose.
        let opened = std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.pipeline.open_for(&spec, purpose)
        }))
        .unwrap_or_else(|p| Err(format!("loading the models panicked: {}", panic_text(&*p))))?;
        let ready = opened.ready();
        let widths = match widths {
            Some(w) => w.to_vec(),
            None => self.widths_of(&ready),
        };
        Ok(Loaded {
            runner: opened,
            ready,
            widths,
            forced: precision.map(str::to_string),
        })
    }

    fn widths_of(&self, ready: &ReadyInfo) -> Vec<u32> {
        self.keys
            .iter()
            .map(|k| ready.stage_workers.get(k).copied().unwrap_or(1))
            .collect()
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
    /// Emissions are the instants each successful page left the pipeline, in seconds
    /// since the benchmark began.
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
        stop: FeedStop,
    ) -> Result<FeedOutcome, BenchAbort> {
        let Some(loaded) = self.current.as_ref() else {
            return Err(BenchAbort::Fatal("no pipeline is loaded".into()));
        };
        let runner = loaded.runner.as_ref();
        let jobs = pages * repeat;
        let mine: Mutex<Vec<f64>> = Mutex::new(Vec::with_capacity(jobs));
        let announced: Mutex<Option<f64>> = Mutex::new(None);
        let failure: Mutex<Option<BenchAbort>> = Mutex::new(None);
        let timed_out: Mutex<Option<&'static str>> = Mutex::new(None);
        let failed_emissions = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let run_cancel = self.cancel.child_token();
        let threads = runner.overlap().clamp(1, 2).min(repeat.max(1));
        let started_mono = self.now_mono();
        let last_activity = AtomicU64::new(started_mono.to_bits());
        let stage_workers = self.map(widths);
        let progress_interval = self.config.progress_interval.as_secs_f64();
        let record = |_: ()| {
            let mut list = mine.lock();
            let now_mono = self.now_mono();
            last_activity.store(now_mono.to_bits(), Ordering::SeqCst);
            let rel = (now_mono - self.origin_mono).max(0.0);
            list.push(rel);
            let should_stop = match stop {
                FeedStop::None => false,
                FeedStop::FullWindow(want) => {
                    matches!(
                        (list.get(fill), list.last()),
                        (Some(first), Some(last)) if last - first >= want
                    )
                }
                FeedStop::Quick {
                    min_window,
                    max_window,
                    min_pages,
                    stability,
                } => {
                    let mut all = Vec::with_capacity(so_far.len() + list.len());
                    all.extend_from_slice(so_far);
                    all.extend_from_slice(&list);
                    let span = match (all.get(fill), all.last()) {
                        (Some(first), Some(last)) => Some(last - first),
                        _ => None,
                    };
                    let span_hit = span.is_some_and(|s| s >= max_window);
                    let stable_hit = failed_emissions.load(Ordering::SeqCst) == 0
                        && span.is_some_and(|s| s <= max_window + 1e-6)
                        && evaluate_quick_window(&all, fill, min_window, min_pages, stability)
                            == QuickVerdict::Stable;
                    let budget_hit = now_mono >= self.deadline_mono;
                    span_hit || stable_hit || budget_hit
                }
            };
            if should_stop && !run_cancel.is_cancelled() {
                run_cancel.cancel();
            }
            if trial == 0 {
                return;
            }
            let mut last = announced.lock();
            if last.is_some_and(|t| now_mono - t < progress_interval) {
                return;
            }
            *last = Some(now_mono);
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
            detail.insert("pages_per_second".into(), r4(running.pages_per_second));
            detail.insert("window_seconds".into(), r3(running.window_seconds));
            detail.insert("pages_measured".into(), json!(running.pages_measured));
            drop(list);
            self.emit(Event::BenchProgress {
                bid: self.bid(),
                detail,
            });
        };
        let done_signal = (Mutex::new(false), Condvar::new());
        let no_emission = self.config.no_emission_timeout.as_secs_f64();
        let warmup_timeout = self.config.load_warmup_timeout.as_secs_f64();
        let is_quick = self.bench_mode == BenchMode::Quick;
        let use_watchdog = self.config.clock.is_none()
            && (no_emission > 0.0 || (trial == 0 && warmup_timeout > 0.0) || is_quick);
        std::thread::scope(|scope| {
            let watchdog = use_watchdog.then(|| {
                let done_ref = &done_signal;
                let cancel_ref = &run_cancel;
                let activity_ref = &last_activity;
                let timed_out_ref = &timed_out;
                let clock = self.clock.clone();
                let origin_mono = self.origin_mono;
                let deadline_mono = self.deadline_mono;
                let poll = Duration::from_millis(200)
                    .min(if no_emission > 0.0 {
                        Duration::from_secs_f64((no_emission / 4.0).max(0.01))
                    } else {
                        Duration::from_millis(200)
                    })
                    .min(if trial == 0 && warmup_timeout > 0.0 {
                        Duration::from_secs_f64((warmup_timeout / 4.0).max(0.01))
                    } else {
                        Duration::from_millis(200)
                    });
                scope.spawn(move || {
                    let (lock, cv) = done_ref;
                    let mut finished = lock.lock();
                    while !*finished && !cancel_ref.is_cancelled() {
                        cv.wait_for(&mut finished, poll);
                        if *finished || cancel_ref.is_cancelled() {
                            break;
                        }
                        let now = clock.monotonic();
                        if trial == 0 && warmup_timeout > 0.0 && now - origin_mono >= warmup_timeout
                        {
                            *timed_out_ref.lock() = Some("warmup_timeout");
                            cancel_ref.cancel();
                            break;
                        }
                        let last = f64::from_bits(activity_ref.load(Ordering::SeqCst));
                        if no_emission > 0.0 && now - last >= no_emission {
                            *timed_out_ref.lock() = Some("no_emissions");
                            cancel_ref.cancel();
                            break;
                        }
                        if is_quick && trial > 0 && now >= deadline_mono {
                            *timed_out_ref.lock() = Some("deadline");
                            cancel_ref.cancel();
                            break;
                        }
                    }
                })
            });
            let mut workers = Vec::with_capacity(threads);
            for _ in 0..threads {
                workers.push(scope.spawn(|| {
                    loop {
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        if index >= repeat || run_cancel.is_cancelled() {
                            return;
                        }
                        let seq = self.volumes.fetch_add(1, Ordering::SeqCst);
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
                            PageProgress::Started { .. } => {}
                            PageProgress::Page { .. } => {
                                record(());
                            }
                            PageProgress::PageFailed { .. } => {
                                failed_emissions.fetch_add(1, Ordering::SeqCst);
                                last_activity.store(self.now_mono().to_bits(), Ordering::SeqCst);
                            }
                        };
                        let use_preview = self.bench_mode == BenchMode::Quick;
                        let skip_cleanup = use_preview && runner.supports_preview_discard();
                        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                            if use_preview {
                                runner.run_volume_preview(
                                    archive,
                                    &meta,
                                    &out,
                                    &progress,
                                    &run_cancel,
                                )
                            } else {
                                runner.run_volume(archive, &meta, &out, &progress, &run_cancel)
                            }
                        }))
                        .unwrap_or_else(|p| {
                            Err(RunError::Fatal(format!(
                                "the pipeline panicked: {}",
                                panic_text(&*p)
                            )))
                        });
                        if !skip_cleanup {
                            let _ = std::fs::remove_file(&out);
                            let _ = std::fs::remove_file(out.with_extension("mokuro.tmp"));
                        }
                        match result {
                            Ok(outcome) => {
                                let reported = outcome.failed_pages as usize;
                                if reported > 0 {
                                    // Ensure failures are never undercounted if a runner
                                    // reported them only in VolumeOutcome.
                                    let prev = failed_emissions.load(Ordering::SeqCst);
                                    if prev < reported {
                                        failed_emissions
                                            .fetch_add(reported - prev, Ordering::SeqCst);
                                    }
                                }
                            }
                            Err(RunError::Volume(e)) => {
                                failed_emissions.fetch_add(pages, Ordering::SeqCst);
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
                }));
            }
            for w in workers {
                let _ = w.join();
            }
            {
                let (lock, cv) = &done_signal;
                *lock.lock() = true;
                cv.notify_all();
            }
            if let Some(wd) = watchdog {
                let _ = wd.join();
            }
        });
        if let Some(abort) = failure.into_inner() {
            return Err(abort);
        }
        self.check()?;
        let mine = mine.into_inner();
        let last_mono = mine
            .last()
            .map(|t| self.origin_mono + *t)
            .unwrap_or(started_mono);
        let seconds = (last_mono - started_mono).max(1e-9);
        let failed = failed_emissions.into_inner();
        let timed_out = timed_out.into_inner();
        if failed > 0 {
            tracing::warn!(
                "benchmark {}: {failed} of {jobs} sample pages failed at these widths",
                self.op.bid
            );
        }
        Ok(FeedOutcome {
            seconds,
            emissions: mine,
            failed_emissions: failed,
            timed_out,
        })
    }

    /// `_measure`: feed the sample until the measured window is worth deciding on.
    fn measure(&self, widths: &[u32], trial: usize) -> Result<MeasuredTrial, BenchAbort> {
        let rules = &self.config.rules;
        let fill = bench_fill(self.pages);
        let mark = self.current.as_ref().and_then(|l| l.runner.stats());
        let mut per_feed: Vec<Vec<f64>> = Vec::new();
        let mut repeats: Vec<usize> = Vec::new();
        let mut seconds = 0.0;
        let mut failed_total = 0usize;
        let mut cut_by_deadline = false;
        let mut timed_out = None;
        // Where the last trial's feeds ended: the rate moves little between settings.
        let mut repeat = self.carried.load(Ordering::SeqCst).max(1);
        let mut feeds = 0usize;
        while feeds < self.config.max_passes.max(1) {
            if self.deadline_expired() {
                cut_by_deadline = true;
                tracing::info!(
                    "benchmark {}: out of time before {}",
                    self.op.bid,
                    if feeds == 0 {
                        "first feed".to_string()
                    } else {
                        format!("refeed {}", feeds + 1)
                    }
                );
                break;
            }
            feeds += 1;
            let so_far: Vec<f64> = per_feed.iter().flatten().copied().collect();
            // Only the first feed's head is fill (bench_window below).
            let fed = self.feed(
                &self.sample,
                self.pages,
                repeat,
                trial,
                &so_far,
                fill,
                feeds,
                widths,
                FeedStop::FullWindow(rules.min_window_seconds),
            )?;
            seconds += fed.seconds;
            failed_total += fed.failed_emissions;
            if let Some(why) = fed.timed_out {
                timed_out = Some(why);
            }
            let window = bench_window(&fed.emissions, fill, repeat, rules.short_window_seconds);
            let grown = sized_repeat(self.pages, &fed.emissions, fed.seconds, repeat, rules);
            per_feed.push(fed.emissions);
            repeats.push(repeat);
            if timed_out.is_some() {
                break;
            }
            if window.window_seconds >= rules.min_window_seconds {
                // Sized with its margin: a next trial a little faster still fills its
                // window in one feed (the feed stops once it is full).
                self.carried.store(grown.max(repeat), Ordering::SeqCst);
                break;
            }
            // Short: the next trial starts at least where this one would go next.
            self.carried.store(grown.max(repeat), Ordering::SeqCst);
            if self.deadline_expired() {
                cut_by_deadline = true;
                tracing::info!(
                    "benchmark {}: out of time after {feeds} feed(s); the window is {:.1}s",
                    self.op.bid,
                    window.window_seconds
                );
                break;
            }
            if grown <= repeat {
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
        Ok(MeasuredTrial {
            seconds,
            window,
            report,
            failed_emissions: failed_total,
            cut_by_deadline,
            timed_out,
        })
    }

    /// Quick preview measurement: one fixed-width baseline targeting `quick_window_seconds`
    /// with `>= quick_min_pages` and split-half stability, extending up to
    /// `quick_max_window_seconds` on noisy or sparse samples.
    fn measure_quick(
        &self,
        widths: &[u32],
        trial: usize,
    ) -> Result<(MeasuredTrial, QuickVerdict), BenchAbort> {
        let short_seconds = self.config.rules.short_window_seconds;
        let min_window = self.config.quick_window_seconds;
        let max_window = self.config.quick_max_window_seconds.max(min_window);
        let min_pages = self.config.quick_min_pages;
        let stability = self.config.quick_stability;
        let fill = bench_fill(self.pages);
        let mark = self.current.as_ref().and_then(|l| l.runner.stats());
        let mut all_emissions: Vec<f64> = Vec::new();
        let mut total_repeats = 0usize;
        let mut saw_stall = false;
        let mut seconds = 0.0;
        let mut failed_total = 0usize;
        let mut cut_by_deadline = false;
        let mut timed_out = None;
        let mut repeat = self.carried.load(Ordering::SeqCst).max(1);
        let mut feeds = 0usize;
        let mut target_rules = WindowRules {
            min_window_seconds: min_window,
            short_window_seconds: short_seconds,
            max_repeat: self.config.rules.max_repeat,
            window_is_the_feed: self.config.rules.window_is_the_feed,
        };
        while feeds < self.config.max_passes.max(1) {
            if feeds > 0 && self.deadline_expired() {
                cut_by_deadline = true;
                break;
            }
            feeds += 1;
            let fed = self.feed(
                &self.sample,
                self.pages,
                repeat,
                trial,
                &all_emissions,
                fill,
                feeds,
                widths,
                FeedStop::Quick {
                    min_window,
                    max_window,
                    min_pages,
                    stability,
                },
            )?;
            seconds += fed.seconds;
            failed_total += fed.failed_emissions;
            if let Some(why) = fed.timed_out {
                timed_out = Some(why);
            }
            let feed_fill = if feeds == 1 { fill } else { 0 };
            let feed_verdict =
                evaluate_quick_window(&fed.emissions, feed_fill, min_window, min_pages, stability);
            all_emissions.extend_from_slice(&fed.emissions);
            total_repeats += repeat;
            let window = bench_window(&all_emissions, fill, total_repeats, short_seconds);
            let verdict =
                evaluate_quick_window(&all_emissions, fill, min_window, min_pages, stability);
            if feed_verdict == QuickVerdict::Stall || verdict == QuickVerdict::Stall {
                saw_stall = true;
            }
            if timed_out.is_some() || failed_total > 0 || verdict == QuickVerdict::ZeroSpan {
                break;
            }
            if (!saw_stall
                && verdict == QuickVerdict::Stable
                && window.window_seconds <= max_window + 1e-6)
                || window.window_seconds >= max_window
            {
                break;
            }
            if self.deadline_expired() {
                cut_by_deadline = true;
                break;
            }
            // If the sample was noisy or sparse past `min_window`, size the next feed
            // toward the remaining room up to `max_window`.
            if window.window_seconds >= min_window {
                target_rules.min_window_seconds = (max_window - window.window_seconds).max(1.0);
            }
            let mut grown = sized_repeat(
                self.pages,
                &fed.emissions,
                fed.seconds,
                repeat,
                &target_rules,
            );
            let needed_for_pages = (fill + min_pages)
                .saturating_sub(all_emissions.len())
                .div_ceil(self.pages.max(1));
            grown = grown.max(needed_for_pages).min(target_rules.max_repeat);
            if grown == 0 {
                break;
            }
            repeat = grown;
        }
        let mut window = bench_window(&all_emissions, fill, total_repeats.max(1), short_seconds);
        let mut verdict =
            evaluate_quick_window(&all_emissions, fill, min_window, min_pages, stability);
        if verdict == QuickVerdict::Stable && window.window_seconds > max_window + 1e-6 {
            // Never accept stability whose required samples arrived only past `max_window`.
            if let Some(&first) = all_emissions.get(fill) {
                let bounded: Vec<f64> = all_emissions
                    .iter()
                    .enumerate()
                    .filter(|(i, t)| *i < fill || **t - first <= max_window + 1e-6)
                    .map(|(_, t)| *t)
                    .collect();
                verdict = evaluate_quick_window(&bounded, fill, min_window, min_pages, stability);
                if verdict == QuickVerdict::Stable {
                    window = bench_window(&bounded, fill, total_repeats.max(1), short_seconds);
                }
            } else {
                verdict = QuickVerdict::NeedMore;
            }
        }
        if saw_stall && verdict == QuickVerdict::Stable {
            verdict = QuickVerdict::Stall;
        }
        let report = self
            .current
            .as_ref()
            .and_then(|l| l.runner.stats())
            .map(|now| now.since(mark.as_ref()))
            .unwrap_or_default();
        Ok((
            MeasuredTrial {
                seconds,
                window,
                report,
                failed_emissions: failed_total,
                cut_by_deadline,
                timed_out,
            },
            verdict,
        ))
    }

    fn build_trial(&self, n: usize, widths: &[u32], note: &str, m: MeasuredTrial) -> Trial {
        let (stages, queues, reading) = bench_rows(&m.report);
        let (gpu, cpu) = self.sampler.as_ref().map_or((None, None), |s| {
            s.means(m.window.first_emission_at, m.window.last_emission_at)
        });
        let loaded = self.current.as_ref();
        let mut queue_capacity = Map::new();
        if let Some(l) = loaded {
            for k in &self.keys {
                if let Some(c) = l.ready.queue_capacity.get(k) {
                    queue_capacity.insert(k.clone(), json!(c));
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
        let precision = loaded
            .and_then(|l| l.ready.precision.clone())
            .or_else(|| self.precision.clone());
        Trial {
            n,
            note: note.to_string(),
            stage_workers: self.map(widths),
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
            failed_emissions: m.failed_emissions,
            cut_by_deadline: m.cut_by_deadline,
            timed_out: m.timed_out,
        }
    }

    /// `_trial`: one measured trial at `widths` (the current format). Its index, or
    /// [`TrialResult::Deadline`] if the deadline expired before or during runner open.
    fn trial(&mut self, widths: &[u32], note: &str) -> Result<TrialResult, BenchAbort> {
        self.check()?;
        if self.deadline_expired() {
            return Ok(TrialResult::Deadline);
        }
        self.ensure(widths, None).map_err(BenchAbort::Fatal)?;
        self.check()?;
        if self.deadline_expired() {
            tracing::info!(
                "benchmark {}: out of time after opening runner for ({note}); skipping feed",
                self.op.bid
            );
            return Ok(TrialResult::Deadline);
        }
        let n = self.trials.len() + 1;
        self.emit_phase("measuring");
        tracing::info!(
            "benchmark {} trial {n} ({note}): {:?}",
            self.op.bid,
            self.map(widths)
        );
        let measured = self.measure(widths, n)?;
        let seconds = measured.seconds;
        let trial = self.build_trial(n, widths, note, measured);
        tracing::info!(
            "benchmark {} trial {n}: {:.3} pages/s over {:.1}s of emissions ({} pages, {} pass(es), {:.1}s wall){}; verdict: {}",
            self.op.bid,
            trial.pages_per_second(),
            trial.window.window_seconds,
            trial.window.pages_measured,
            trial.window.passes,
            seconds,
            if trial.short_window() {
                " SHORT WINDOW"
            } else {
                ""
            },
            trial.verdict.as_deref().unwrap_or("balanced")
        );
        self.trials.push(trial);
        Ok(TrialResult::Measured(n - 1))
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

    /// `_decidable`: may these two trials be compared at all?
    /// Both trials must reach the full target window with finite positive rates and
    /// zero failed emissions.
    fn decidable(&self, candidate: usize, against: usize) -> bool {
        let min_window = self.config.rules.min_window_seconds;
        let (c, a) = (&self.trials[candidate], &self.trials[against]);
        if c.is_decidable(min_window) && a.is_decidable(min_window) {
            return true;
        }
        let which = if !c.is_decidable(min_window) {
            "the candidate"
        } else {
            "the trial it is measured against"
        };
        tracing::info!(
            "benchmark {}: trial {} cannot decide anything -- {which} did not reach a decidable {:.1}s window ({:.1}s, failed={})",
            self.op.bid,
            c.n,
            min_window,
            c.window.window_seconds.min(a.window.window_seconds),
            c.failed_emissions + a.failed_emissions,
        );
        false
    }

    fn tunable(&self, widths: &[u32]) -> bool {
        widths.iter().zip(&self.ceilings).any(|(w, c)| w < c)
    }

    /// `search(derived, start)`: `(baseline, best, widths)` as trial indexes.
    fn search(
        &mut self,
        derived: &[u32],
        start: Option<usize>,
    ) -> Result<SearchOutcome, BenchAbort> {
        let min_window = self.config.rules.min_window_seconds;
        self.width_cov = WidthSearchCoverage {
            required: true,
            performed: false,
            completed: false,
            stop_reason: String::new(),
            searched_keys: Vec::new(),
        };
        let mut widths = derived.to_vec();
        let baseline = match start {
            Some(s) => s,
            None => match self.trial(&widths, "auto")? {
                TrialResult::Measured(t) => self.emit_trial(t, true),
                TrialResult::Deadline => {
                    self.width_cov.stop_reason = "deadline".into();
                    return Ok((None, None, widths));
                }
            },
        };
        self.width_cov.performed = true;
        let mut best = baseline;
        if !self.trials[baseline].is_decidable(min_window) {
            self.width_cov.stop_reason = self.trials[baseline].non_decidable_reason().into();
            return Ok((Some(baseline), Some(best), widths));
        }
        let mut seen: BTreeSet<Vec<u32>> = BTreeSet::new();
        seen.insert(widths.clone());

        // 1. WIDEN what the pipeline says is in the way, while it pays.
        let mut widen_cut: Option<&'static str> = None;
        let mut widen_reason = "balanced";
        loop {
            if self.trial_cap_reached() {
                widen_reason = "trial_cap";
                break;
            }
            if self.deadline_expired() {
                widen_cut = Some("deadline");
                break;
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
                widen_reason = "balanced";
                break;
            };
            let name = self.keys[index].clone();
            if widths[index] >= self.ceilings[index] {
                tracing::info!(
                    "benchmark {}: {name} is already at its ceiling {}",
                    self.op.bid,
                    self.ceilings[index]
                );
                widen_reason = "ceiling";
                break;
            }
            let mut candidate = widths.clone();
            candidate[index] += 1;
            if !seen.insert(candidate.clone()) {
                widen_reason = "already_seen";
                break;
            }
            if self.deadline_expired() {
                widen_cut = Some("deadline");
                break;
            }
            let t =
                match self.trial(&candidate, &format!("widen {name} to {}", candidate[index]))? {
                    TrialResult::Measured(t) => t,
                    TrialResult::Deadline => {
                        widen_cut = Some("deadline");
                        break;
                    }
                };
            if !self.decidable(t, best) {
                self.emit_trial(t, false);
                widen_cut = Some(if !self.trials[t].is_decidable(min_window) {
                    self.trials[t].non_decidable_reason()
                } else {
                    self.trials[best].non_decidable_reason()
                });
                break;
            }
            self.width_cov.record_searched_key(&name);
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
            widen_reason = "no_gain";
            break;
        }
        if let Some(cut) = widen_cut {
            self.width_cov.completed = false;
            self.width_cov.stop_reason = cut.into();
            return Ok((Some(baseline), Some(best), widths));
        }
        if widen_reason == "trial_cap" {
            self.width_cov.completed = true;
            self.width_cov.stop_reason = "trial_cap".into();
            return Ok((Some(baseline), Some(best), widths));
        }

        // 2. NARROW what is not being used, while throughput HOLDS (against the peak).
        let mut peak = self.trials[best].pages_per_second();
        let mut peak_trial = best;
        let mut order: Vec<usize> = (0..widths.len()).collect();
        // `sorted(range(n), key=-widths[i])`: stable, widest first.
        order.sort_by_key(|i| std::cmp::Reverse(widths[*i]));
        let mut narrow_cut: Option<&'static str> = None;
        let mut hit_trial_cap = false;
        'narrow: for index in order {
            while widths[index] > 1 {
                if self.trial_cap_reached() {
                    hit_trial_cap = true;
                    break 'narrow;
                }
                if self.deadline_expired() {
                    narrow_cut = Some("deadline");
                    break 'narrow;
                }
                let mut candidate = widths.clone();
                candidate[index] -= 1;
                if !seen.insert(candidate.clone()) {
                    break;
                }
                let name = self.keys[index].clone();
                let t = match self.trial(
                    &candidate,
                    &format!("narrow {name} to {}", candidate[index]),
                )? {
                    TrialResult::Measured(t) => t,
                    TrialResult::Deadline => {
                        narrow_cut = Some("deadline");
                        break 'narrow;
                    }
                };
                if !self.decidable(t, peak_trial) {
                    self.emit_trial(t, false);
                    narrow_cut = Some(if !self.trials[t].is_decidable(min_window) {
                        self.trials[t].non_decidable_reason()
                    } else {
                        self.trials[peak_trial].non_decidable_reason()
                    });
                    break 'narrow;
                }
                self.width_cov.record_searched_key(&name);
                let Some(raised) = narrowing_holds(self.trials[t].pages_per_second(), peak) else {
                    self.emit_trial(t, false);
                    break;
                };
                self.emit_trial(t, true);
                widths = candidate;
                best = t;
                if raised > peak {
                    peak = raised;
                    peak_trial = t;
                }
            }
        }
        if let Some(cut) = narrow_cut {
            self.width_cov.completed = false;
            self.width_cov.stop_reason = cut.into();
        } else {
            self.width_cov.completed = true;
            self.width_cov.stop_reason = if hit_trial_cap {
                "trial_cap".into()
            } else {
                widen_reason.into()
            };
        }
        Ok((Some(baseline), Some(best), widths))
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
    fn precision_phase(
        &mut self,
        widths: &[u32],
        usable: &[String],
    ) -> Result<Option<usize>, BenchAbort> {
        let min_window = self.config.rules.min_window_seconds;
        tracing::info!(
            "benchmark {}: precision trials -- {} ({}) at {:?}",
            self.op.bid,
            usable.join(", "),
            self.mode,
            self.map(widths)
        );
        self.candidates = usable.to_vec();
        self.precision_cov = PhaseCoverage {
            required: true,
            expected: usable.to_vec(),
            ..Default::default()
        };
        let intended_device = self
            .current
            .as_ref()
            .and_then(|l| l.ready.stage_device.get("engine"))
            .cloned();
        let mut measured: Vec<(String, f64)> = Vec::new();
        let mut by_format: Vec<(String, usize)> = Vec::new();
        let mut first_problem: Option<&'static str> = None;
        for (idx, candidate) in usable.iter().enumerate() {
            if self.deadline_expired() {
                tracing::info!(
                    "benchmark {}: out of time before opening {candidate}",
                    self.op.bid
                );
                self.precision_cov
                    .skipped
                    .extend(usable[idx..].iter().cloned());
                first_problem.get_or_insert("deadline");
                break;
            }
            self.check()?;
            let ensure_res = self.ensure(widths, Some(candidate));
            self.check()?;
            if let Err(e) = ensure_res {
                tracing::warn!(
                    "benchmark {}: could not switch to {candidate}: {e}",
                    self.op.bid
                );
                self.unrunnable.push(candidate.clone());
                self.precision_cov.load_failed.push(candidate.clone());
                continue;
            }
            // Verify the loaded runner actually opened on the intended device and format
            // rather than silently falling back (e.g. GPU -> CPU).
            let actual_dev = self
                .current
                .as_ref()
                .and_then(|l| l.ready.stage_device.get("engine"))
                .map(String::as_str);
            let actual_prec = self
                .current
                .as_ref()
                .and_then(|l| l.ready.precision.as_deref());
            let expected_base = policy::base_format(candidate);
            let device_fell_back = intended_device
                .as_deref()
                .is_some_and(|d| d.starts_with("gpu"))
                && actual_dev.is_some_and(|a| a != intended_device.as_deref().unwrap_or(""));
            let prec_mismatch =
                actual_prec.is_some_and(|ap| ap != candidate && ap != expected_base);
            if device_fell_back || prec_mismatch {
                tracing::warn!(
                    "benchmark {}: {candidate} fell back to device={actual_dev:?} precision={actual_prec:?} (intended device={intended_device:?}); marking load_failed",
                    self.op.bid
                );
                self.current = None;
                self.unrunnable.push(candidate.clone());
                self.precision_cov.load_failed.push(candidate.clone());
                continue;
            }
            if self.deadline_expired() {
                tracing::info!(
                    "benchmark {}: out of time before starting {candidate}",
                    self.op.bid
                );
                self.precision_cov
                    .skipped
                    .extend(usable[idx..].iter().cloned());
                first_problem.get_or_insert("deadline");
                break;
            }
            self.precision = Some(candidate.clone());
            let t = match self.trial(widths, &format!("precision {candidate}"))? {
                TrialResult::Measured(t) => t,
                TrialResult::Deadline => {
                    self.precision_cov
                        .skipped
                        .extend(usable[idx..].iter().cloned());
                    first_problem.get_or_insert("deadline");
                    break;
                }
            };
            self.trials[t].precision = Some(candidate.clone());
            self.precision_trials.push(t + 1);
            self.precision_cov.tried.push(candidate.clone());
            by_format.push((candidate.clone(), t));
            if self.trials[t].is_decidable(min_window) {
                self.precision_cov.completed.push(candidate.clone());
                measured.push((candidate.clone(), self.trials[t].pages_per_second()));
            } else {
                first_problem.get_or_insert(self.trials[t].non_decidable_reason());
            }
            tracing::info!(
                "benchmark {}: {candidate}: {:.3} pages/s",
                self.op.bid,
                self.trials[t].pages_per_second()
            );
        }
        let all_accounted = self.precision_cov.skipped.is_empty()
            && !self.precision_cov.completed.is_empty()
            && usable.iter().all(|c| {
                self.precision_cov.completed.contains(c)
                    || self.precision_cov.load_failed.contains(c)
            });
        self.precision_cov.done = all_accounted;
        self.precision_cov.stop_reason = if all_accounted {
            "completed".to_string()
        } else {
            first_problem
                .unwrap_or(if self.precision_cov.load_failed.len() == usable.len() {
                    "all_load_failed"
                } else {
                    "insufficient_data"
                })
                .to_string()
        };

        if !all_accounted {
            // Emit whatever trials ran (none certified as winner when phase is incomplete).
            for (_, t) in &by_format {
                self.emit_trial(*t, false);
            }
            return Ok(by_format
                .iter()
                .max_by(|(_, a), (_, b)| {
                    self.trials[*a]
                        .pages_per_second()
                        .total_cmp(&self.trials[*b].pages_per_second())
                })
                .map(|(_, t)| *t));
        }

        let Some((chosen, why)) = policy::pick_precision(&measured, usable) else {
            self.precision_cov.done = false;
            self.precision_cov.stop_reason = "no_candidates".to_string();
            for (_, t) in &by_format {
                self.emit_trial(*t, false);
            }
            self.settle(&usable[0], widths)?;
            return Ok(None);
        };
        self.check()?;
        for (fmt, t) in &by_format {
            self.emit_trial(*t, *fmt == chosen);
        }
        self.settle(&chosen, widths)?;
        tracing::info!(
            "benchmark {}: {} precision: {chosen} ({}; {why})",
            self.op.bid,
            self.op.spec.engine,
            self.mode
        );
        self.precision_why = why;
        Ok(by_format
            .iter()
            .find(|(f, _)| *f == chosen)
            .map(|(_, t)| *t))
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

    /// `engine_phase(widths, measured, candidates)` for a text-box row on a GPU.
    fn engine_phase(
        &mut self,
        widths: &[u32],
        measured: Option<usize>,
        candidates: &[String],
    ) -> Result<(Option<usize>, Vec<u32>), BenchAbort> {
        let min_window = self.config.rules.min_window_seconds;
        let (Some(gpu), Some(cpu)) = (candidates.first(), candidates.get(1)) else {
            return Err(BenchAbort::Fatal(format!(
                "the placement phase needs a GPU and a CPU candidate, not {candidates:?}"
            )));
        };
        self.engine_cov = PhaseCoverage {
            required: true,
            expected: candidates.to_vec(),
            ..Default::default()
        };
        tracing::info!(
            "benchmark {}: placement trials -- engine on {}",
            self.op.bid,
            candidates.join(", ")
        );
        let gpu_trial = match measured {
            Some(t) => t,
            None => match self.trial(widths, &format!("engine on {gpu}"))? {
                TrialResult::Measured(t) => t,
                TrialResult::Deadline => {
                    self.engine_cov.skipped.extend(candidates.iter().cloned());
                    self.engine_cov.done = false;
                    self.engine_cov.stop_reason = "deadline".into();
                    return Ok((None, widths.to_vec()));
                }
            },
        };
        self.engine_cov.tried.push(gpu.clone());
        let gpu_ok = self.trials[gpu_trial].is_decidable(min_window);
        if gpu_ok {
            self.engine_cov.completed.push(gpu.clone());
        }
        let keep_gpu = |run: &mut Self, accepted: bool| {
            if measured.is_none() {
                run.emit_trial(gpu_trial, accepted);
            }
            Ok((Some(gpu_trial), widths.to_vec()))
        };
        if self.deadline_expired() {
            tracing::info!(
                "benchmark {}: out of time before trying the engine on {cpu}",
                self.op.bid
            );
            self.engine_cov.skipped.push(cpu.clone());
            self.engine_cov.done = false;
            self.engine_cov.stop_reason = "deadline".into();
            return keep_gpu(self, false);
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
        let open_res = self.open(None, None);
        self.check()?;
        let opened = match open_res {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(
                    "benchmark {}: the engine could not open on {cpu} ({e}); it stays on {gpu}",
                    self.op.bid
                );
                (self.settled, self.precision, self.engine_device) = held.clone();
                self.engine_cov.load_failed.push(cpu.clone());
                self.engine_cov.done = gpu_ok;
                self.engine_cov.stop_reason = if gpu_ok {
                    "completed".into()
                } else {
                    self.trials[gpu_trial].non_decidable_reason().into()
                };
                return keep_gpu(self, gpu_ok);
            }
        };
        if self.deadline_expired() {
            tracing::info!(
                "benchmark {}: out of time before starting the engine trial on {cpu}",
                self.op.bid
            );
            drop(opened);
            (self.settled, self.precision, self.engine_device) = held.clone();
            self.engine_cov.skipped.push(cpu.clone());
            self.engine_cov.done = false;
            self.engine_cov.stop_reason = "deadline".into();
            return keep_gpu(self, false);
        }
        let derived = opened.widths.clone();
        let report = opened.runner.stats();
        let ceilings = self.ceilings_of(&*opened.runner, report.as_ref(), &derived);
        if self.precision.is_none() {
            self.precision = opened.ready.precision.clone();
        }
        let gpu_runner = self.current.replace(opened);
        let cpu_trial = match self.trial(&derived, &format!("engine on {cpu}")) {
            Ok(TrialResult::Measured(t)) => t,
            Ok(TrialResult::Deadline) => {
                tracing::info!(
                    "benchmark {}: out of time before starting the engine trial on {cpu}",
                    self.op.bid
                );
                restore(self, gpu_runner);
                self.engine_cov.skipped.push(cpu.clone());
                self.engine_cov.done = false;
                self.engine_cov.stop_reason = "deadline".into();
                return keep_gpu(self, false);
            }
            Err(BenchAbort::Fatal(e)) => {
                tracing::warn!(
                    "benchmark {}: the engine on {cpu} failed during measurement ({e}); placement is incomplete",
                    self.op.bid
                );
                restore(self, gpu_runner);
                self.engine_cov.tried.push(cpu.clone());
                self.engine_cov.done = false;
                self.engine_cov.stop_reason = "measurement_failed".into();
                return keep_gpu(self, false);
            }
            Err(abort) => return Err(abort),
        };
        self.engine_cov.tried.push(cpu.clone());
        let cpu_ok = self.trials[cpu_trial].is_decidable(min_window);
        if cpu_ok {
            self.engine_cov.completed.push(cpu.clone());
        }
        let (g, c) = (
            self.trials[gpu_trial].pages_per_second(),
            self.trials[cpu_trial].pages_per_second(),
        );
        let both_decidable = self.decidable(cpu_trial, gpu_trial);
        self.engine_cov.done = both_decidable;
        self.engine_cov.stop_reason = if both_decidable {
            "completed".into()
        } else if !cpu_ok {
            self.trials[cpu_trial].non_decidable_reason().into()
        } else {
            self.trials[gpu_trial].non_decidable_reason().into()
        };
        let cpu_wins = both_decidable && cpu_beats_gpu(g, c);
        if measured.is_none() {
            self.emit_trial(gpu_trial, both_decidable && !cpu_wins);
        }
        self.emit_trial(cpu_trial, cpu_wins);
        tracing::info!(
            "benchmark {}: engine on {gpu} {g:.3} pages/s, on {cpu} {c:.3}; it reads on {}",
            self.op.bid,
            if cpu_wins { cpu } else { gpu }
        );
        if !cpu_wins {
            restore(self, gpu_runner);
            return Ok((Some(gpu_trial), widths.to_vec()));
        }
        drop(gpu_runner);
        self.ceilings = ceilings;
        Ok((Some(cpu_trial), derived))
    }

    /// `detect_phase(widths, measured, candidates)` for a row whose AnimeText detect
    /// stage the engines put on a GPU.
    fn detect_phase(
        &mut self,
        widths: &[u32],
        measured: Option<usize>,
        candidates: &[String],
    ) -> Result<(Option<usize>, Vec<u32>), BenchAbort> {
        let min_window = self.config.rules.min_window_seconds;
        let Some(cpu) = candidates.get(1) else {
            return Err(BenchAbort::Fatal(format!(
                "the detect placement phase needs a GPU and a CPU candidate, not {candidates:?}"
            )));
        };
        let gpu = self
            .current
            .as_ref()
            .and_then(|l| l.ready.stage_device.get("detect"))
            .filter(|d| d.starts_with("gpu"))
            .cloned();
        let Some(gpu) = gpu else {
            tracing::info!(
                "benchmark {}: the detect stage no longer runs on a GPU; no detect placement trials",
                self.op.bid
            );
            self.detect_cov = PhaseCoverage::not_applicable();
            let t = match measured {
                Some(t) => Some(t),
                None => match self.trial(widths, "auto")? {
                    TrialResult::Measured(t) => {
                        self.emit_trial(t, true);
                        Some(t)
                    }
                    TrialResult::Deadline => None,
                },
            };
            return Ok((t, widths.to_vec()));
        };
        self.detect_cov = PhaseCoverage {
            required: true,
            expected: vec![gpu.clone(), cpu.clone()],
            ..Default::default()
        };
        tracing::info!(
            "benchmark {}: placement trials -- detect on {gpu}, {cpu}",
            self.op.bid
        );
        let gpu_trial = match measured {
            Some(t) => t,
            None => match self.trial(widths, &format!("detect on {gpu}"))? {
                TrialResult::Measured(t) => t,
                TrialResult::Deadline => {
                    self.detect_cov.skipped.push(gpu.clone());
                    self.detect_cov.skipped.push(cpu.clone());
                    self.detect_cov.done = false;
                    self.detect_cov.stop_reason = "deadline".into();
                    return Ok((None, widths.to_vec()));
                }
            },
        };
        self.detect_cov.tried.push(gpu.clone());
        let gpu_ok = self.trials[gpu_trial].is_decidable(min_window);
        if gpu_ok {
            self.detect_cov.completed.push(gpu.clone());
        }
        let keep_gpu = |run: &mut Self, accepted: bool| {
            if measured.is_none() {
                run.emit_trial(gpu_trial, accepted);
            }
            Ok((Some(gpu_trial), widths.to_vec()))
        };
        if self.deadline_expired() {
            tracing::info!(
                "benchmark {}: out of time before trying the detect stage on {cpu}",
                self.op.bid
            );
            self.detect_cov.skipped.push(cpu.clone());
            self.detect_cov.done = false;
            self.detect_cov.stop_reason = "deadline".into();
            return keep_gpu(self, false);
        }
        self.check()?;
        let held = self.detect_device.replace(cpu.clone());
        let restore = |run: &mut Self, gpu_runner: Option<Loaded>| {
            run.current = None;
            run.current = gpu_runner;
            run.detect_device = held.clone();
        };
        let settled = self.settled.clone();
        let open_res = self.open(None, settled.as_deref());
        self.check()?;
        let opened = match open_res {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(
                    "benchmark {}: the detect stage could not open on {cpu} ({e}); it stays on {gpu}",
                    self.op.bid
                );
                self.detect_device = held.clone();
                self.detect_cov.load_failed.push(cpu.clone());
                self.detect_cov.done = gpu_ok;
                self.detect_cov.stop_reason = if gpu_ok {
                    "completed".into()
                } else {
                    self.trials[gpu_trial].non_decidable_reason().into()
                };
                return keep_gpu(self, gpu_ok);
            }
        };
        if self.deadline_expired() {
            tracing::info!(
                "benchmark {}: out of time before starting the detect trial on {cpu}",
                self.op.bid
            );
            drop(opened);
            self.detect_device = held.clone();
            self.detect_cov.skipped.push(cpu.clone());
            self.detect_cov.done = false;
            self.detect_cov.stop_reason = "deadline".into();
            return keep_gpu(self, false);
        }
        let derived = opened.widths.clone();
        let report = opened.runner.stats();
        let ceilings = self.ceilings_of(&*opened.runner, report.as_ref(), &derived);
        let gpu_runner = self.current.replace(opened);
        let cpu_trial = match self.trial(&derived, &format!("detect on {cpu}")) {
            Ok(TrialResult::Measured(t)) => t,
            Ok(TrialResult::Deadline) => {
                tracing::info!(
                    "benchmark {}: out of time before starting the detect trial on {cpu}",
                    self.op.bid
                );
                restore(self, gpu_runner);
                self.detect_cov.skipped.push(cpu.clone());
                self.detect_cov.done = false;
                self.detect_cov.stop_reason = "deadline".into();
                return keep_gpu(self, false);
            }
            Err(BenchAbort::Fatal(e)) => {
                tracing::warn!(
                    "benchmark {}: the detect stage on {cpu} failed during measurement ({e}); placement is incomplete",
                    self.op.bid
                );
                restore(self, gpu_runner);
                self.detect_cov.tried.push(cpu.clone());
                self.detect_cov.done = false;
                self.detect_cov.stop_reason = "measurement_failed".into();
                return keep_gpu(self, false);
            }
            Err(abort) => return Err(abort),
        };
        self.detect_cov.tried.push(cpu.clone());
        let cpu_ok = self.trials[cpu_trial].is_decidable(min_window);
        if cpu_ok {
            self.detect_cov.completed.push(cpu.clone());
        }
        let (g, c) = (
            self.trials[gpu_trial].pages_per_second(),
            self.trials[cpu_trial].pages_per_second(),
        );
        let both_decidable = self.decidable(cpu_trial, gpu_trial);
        self.detect_cov.done = both_decidable;
        self.detect_cov.stop_reason = if both_decidable {
            "completed".into()
        } else if !cpu_ok {
            self.trials[cpu_trial].non_decidable_reason().into()
        } else {
            self.trials[gpu_trial].non_decidable_reason().into()
        };
        let cpu_wins = both_decidable && cpu_beats_gpu(g, c);
        if measured.is_none() {
            self.emit_trial(gpu_trial, both_decidable && !cpu_wins);
        }
        self.emit_trial(cpu_trial, cpu_wins);
        tracing::info!(
            "benchmark {}: detect on {gpu} {g:.3} pages/s, on {cpu} {c:.3}; it detects on {}",
            self.op.bid,
            if cpu_wins { cpu } else { &gpu }
        );
        if !cpu_wins {
            restore(self, gpu_runner);
            return Ok((Some(gpu_trial), widths.to_vec()));
        }
        drop(gpu_runner);
        self.ceilings = ceilings;
        Ok((Some(cpu_trial), derived))
    }

    /// `_settle_precision`: every later runner runs `chosen` (loaded again when the
    /// phase ended on another candidate).
    fn settle(&mut self, chosen: &str, widths: &[u32]) -> Result<(), BenchAbort> {
        self.check()?;
        self.settled = Some(chosen.to_string());
        self.precision = Some(chosen.to_string());
        self.ensure(widths, Some(chosen))
            .map_err(BenchAbort::Fatal)?;
        self.check()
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

    fn spec_echo(&self) -> Value {
        json!({
            "engine": self.op.spec.engine,
            "detector": self.op.spec.detector,
            "patch_budget": self.op.spec.patch_budget,
            "precision": self.mode,
            "precision_only": self.op.precision_only,
            "mode": self.bench_mode.as_str(),
        })
    }

    fn coverage_value(&self, measured_window_seconds: f64, target_window_seconds: f64) -> Value {
        json!({
            "measured_window_seconds": r3(measured_window_seconds),
            "target_window_seconds": float_value(target_window_seconds),
            "precision": self.precision_cov.to_value(),
            "engine_placement": self.engine_cov.to_value(),
            "detect_placement": self.detect_cov.to_value(),
            "width_search": self.width_cov.to_value(),
        })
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
        if self.bench_mode == BenchMode::Quick && !self.config.server_supports_bench_modes {
            return Err(BenchAbort::Fatal(
                "quick benchmark mode is not supported by this library server".into(),
            ));
        }
        self.origin_mono = self.now_mono();
        self.origin_instant = Instant::now();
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
        self.catalog = self.pipeline.describe().catalog;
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

        // Load once, as a session would (or with actual machine settings for Quick).
        let first_res = self.open(None, None);
        self.check()?;
        let first = first_res.map_err(BenchAbort::Fatal)?;
        let loaded = self.since_origin();
        let load_limit = self.config.load_warmup_timeout.as_secs_f64();
        if load_limit > 0.0 && loaded >= load_limit {
            let _ = std::fs::remove_file(&warm);
            return Err(BenchAbort::Fatal(
                "model loading timed out before warm-up".into(),
            ));
        }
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
        let warm_fed = match self.feed(
            &warm,
            warm_pages.len(),
            1,
            0,
            &[],
            0,
            1,
            &derived,
            FeedStop::None,
        ) {
            Ok(done) => done,
            Err(BenchAbort::Fatal(e)) => {
                let _ = std::fs::remove_file(&warm);
                return Err(BenchAbort::Fatal(format!("the warm-up pass failed: {e}")));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&warm);
                return Err(e);
            }
        };
        let _ = std::fs::remove_file(&warm);
        if let Some(why) = warm_fed.timed_out {
            return Err(BenchAbort::Fatal(format!(
                "the warm-up pass timed out ({why})"
            )));
        }
        if load_limit > 0.0 && self.since_origin() >= load_limit {
            return Err(BenchAbort::Fatal("loading and warm-up timed out".into()));
        }
        let startup = warm_fed
            .emissions
            .first()
            .copied()
            .unwrap_or_else(|| self.since_origin());
        tracing::info!(
            "benchmark {}: first page after {startup:.1}s (of which {loaded:.1}s was loading the models)",
            self.op.bid
        );

        // Measurement budget starts after load and warm-up (load/warm-up has its own timeout).
        self.deadline_mono = self.now_mono() + self.budget().as_secs_f64();
        if self.bench_mode == BenchMode::Quick {
            return self.run_quick(startup, loaded, derived, asked_devices);
        }
        self.run_full(startup, loaded, derived, asked_devices)
    }

    fn run_quick(
        &mut self,
        startup: f64,
        loaded: f64,
        widths: Vec<u32>,
        asked_devices: BTreeMap<String, String>,
    ) -> Result<(), BenchAbort> {
        self.precision_cov = PhaseCoverage::quick_preview();
        self.engine_cov = PhaseCoverage::quick_preview();
        self.detect_cov = PhaseCoverage::quick_preview();
        self.width_cov = WidthSearchCoverage {
            required: false,
            performed: false,
            completed: false,
            stop_reason: "quick_preview".into(),
            searched_keys: Vec::new(),
        };
        let mut ready = Map::new();
        ready.insert("mode".into(), json!("quick"));
        ready.insert("startup_seconds".into(), r3(startup));
        ready.insert("model_load_seconds".into(), r3(loaded));
        ready.insert(
            "min_window_seconds".into(),
            float_value(self.config.quick_window_seconds),
        );
        ready.insert("pages".into(), json!(self.pages));
        ready.insert("tunable".into(), json!(false));
        ready.insert("max_trials".into(), json!(1));
        ready.insert("stage_keys".into(), json!(self.keys));
        ready.insert("stage_device".into(), json!(asked_devices));
        self.emit(Event::BenchReady {
            bid: self.bid(),
            detail: ready,
        });
        self.ready_sent = true;

        let (measured, verdict) = self.measure_quick(&widths, 1)?;
        let failed_emissions = measured.failed_emissions;
        let cut_by_deadline = measured.cut_by_deadline;
        let timed_out = measured.timed_out;
        let trial = self.build_trial(1, &widths, "quick estimate", measured);
        self.trials.push(trial);
        let valid = failed_emissions == 0
            && timed_out.is_none()
            && !cut_by_deadline
            && verdict == QuickVerdict::Stable
            && self.trials[0].pages_per_second().is_finite()
            && self.trials[0].pages_per_second() > 0.0;
        self.emit_trial(0, valid);

        let w = &self.trials[0];
        let per_page = |pps: f64| {
            if pps.is_finite() && pps > 0.0 {
                r4(1.0 / pps)
            } else {
                Value::Null
            }
        };
        let mut base = Map::new();
        base.insert("pages_per_second".into(), r4(w.pages_per_second()));
        base.insert("seconds_per_page".into(), per_page(w.pages_per_second()));
        base.extend(w.window.to_map());

        let (outcome, reason) = if valid {
            ("estimate", "quick_estimate")
        } else if failed_emissions > 0 {
            ("incomplete", "failed_emissions")
        } else if let Some(why) = timed_out {
            ("incomplete", why)
        } else if cut_by_deadline {
            ("incomplete", "deadline")
        } else {
            match verdict {
                QuickVerdict::ZeroSpan => ("incomplete", "zero_span"),
                QuickVerdict::Stall => ("incomplete", "stall"),
                QuickVerdict::Unstable => ("incomplete", "unstable"),
                QuickVerdict::NeedMore | QuickVerdict::Stable => {
                    ("incomplete", "insufficient_data")
                }
            }
        };

        let mut done = Map::new();
        done.insert("mode".into(), json!("quick"));
        done.insert("outcome".into(), json!(outcome));
        done.insert("reason".into(), json!(reason));
        done.insert(
            "coverage".into(),
            self.coverage_value(w.window.window_seconds, self.config.quick_window_seconds),
        );
        done.insert("spec_echo".into(), self.spec_echo());
        done.insert("baseline".into(), Value::Object(base));
        // Quick previews NEVER populate actionable `best`.
        done.insert("best".into(), Value::Null);
        if valid {
            let mut est = Map::new();
            est.insert("trial".into(), json!(w.n));
            est.insert("label".into(), json!("estimate"));
            est.insert("pages_per_second".into(), r4(w.pages_per_second()));
            est.insert("seconds_per_page".into(), per_page(w.pages_per_second()));
            est.extend(w.window.to_map());
            est.insert(
                "stage_workers".into(),
                Value::Object(w.stage_workers.clone()),
            );
            est.insert("stage_device".into(), Value::Object(w.stage_device.clone()));
            if let Some(p) = &w.precision {
                est.insert("precision".into(), json!(p));
            }
            est.insert(
                "gpu_busy_pct".into(),
                w.gpu_busy_pct.map_or(Value::Null, float_value),
            );
            est.insert(
                "cpu_busy_pct".into(),
                w.cpu_busy_pct.map_or(Value::Null, float_value),
            );
            done.insert("estimate".into(), Value::Object(est));
        } else {
            done.insert("estimate".into(), Value::Null);
        }
        let (rss, vram) = self.peaks();
        done.insert("peak_rss_mb".into(), rss);
        done.insert("peak_vram_mb".into(), vram);
        self.check()?;
        self.emit(Event::BenchDone {
            bid: self.bid(),
            detail: done,
        });
        Ok(())
    }

    fn run_full(
        &mut self,
        startup: f64,
        loaded: f64,
        derived: Vec<u32>,
        asked_devices: BTreeMap<String, String>,
    ) -> Result<(), BenchAbort> {
        if self.op.budget_seconds.is_some() {
            tracing::info!(
                "benchmark {}: bounded to {:.0}s: no trial or refeed starts after that",
                self.op.bid,
                self.budget().as_secs_f64()
            );
        }
        let min_window = self.config.rules.min_window_seconds;
        let tunable = self.tunable(&derived) && !self.op.precision_only;
        let usable = self.precision_candidates();
        let placements = if self.op.precision_only {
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
        let detects = if self.op.precision_only {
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
        ready.insert("mode".into(), json!("full"));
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
        self.emit(Event::BenchReady {
            bid: self.bid(),
            detail: ready,
        });
        self.ready_sent = true;

        let mut winner = if usable.is_empty() {
            self.precision_cov = PhaseCoverage::not_applicable();
            None
        } else {
            self.precision_phase(&derived, &usable)?
        };
        let mut derived = derived;
        let mut tunable = tunable;
        if !placements.is_empty() {
            if !self.precision_cov.done {
                self.engine_cov = PhaseCoverage {
                    required: true,
                    expected: placements.clone(),
                    skipped: placements.clone(),
                    done: false,
                    stop_reason: self.precision_cov.stop_reason.clone(),
                    ..Default::default()
                };
            } else {
                let (t, widths) = self.engine_phase(&derived, winner, &placements)?;
                if t.is_some() {
                    winner = t;
                }
                derived = widths;
                tunable = self.tunable(&derived);
            }
        } else {
            self.engine_cov = PhaseCoverage::not_applicable();
        }
        if !detects.is_empty() {
            if !self.precision_cov.done || !self.engine_cov.done {
                self.detect_cov = PhaseCoverage {
                    required: true,
                    expected: detects.clone(),
                    skipped: detects.clone(),
                    done: false,
                    stop_reason: if !self.precision_cov.done {
                        self.precision_cov.stop_reason.clone()
                    } else {
                        self.engine_cov.stop_reason.clone()
                    },
                    ..Default::default()
                };
            } else {
                let (t, widths) = self.detect_phase(&derived, winner, &detects)?;
                if t.is_some() {
                    winner = t;
                }
                derived = widths;
                tunable = self.tunable(&derived);
            }
        } else {
            self.detect_cov = PhaseCoverage::not_applicable();
        }
        if let Some(p) = self
            .current
            .as_ref()
            .and_then(|l| l.ready.precision.as_ref())
            .or(self.precision.as_ref())
        {
            tracing::info!(
                "benchmark {}: the recognizer runs at {p} from here on",
                self.op.bid
            );
        }
        let earlier_ok = self.precision_cov.done && self.engine_cov.done && self.detect_cov.done;
        let (baseline, best, widths) = if !earlier_ok {
            self.width_cov = WidthSearchCoverage {
                required: tunable,
                performed: false,
                completed: false,
                stop_reason: if !self.precision_cov.done {
                    self.precision_cov.stop_reason.clone()
                } else if !self.engine_cov.done {
                    self.engine_cov.stop_reason.clone()
                } else {
                    self.detect_cov.stop_reason.clone()
                },
                searched_keys: Vec::new(),
            };
            (winner, winner, derived.clone())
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
            let baseline = match winner {
                Some(w) => Some(w),
                None => match self.trial(&derived, "auto")? {
                    TrialResult::Measured(t) => {
                        let ok = self.trials[t].is_decidable(min_window);
                        self.emit_trial(t, ok);
                        Some(t)
                    }
                    TrialResult::Deadline => None,
                },
            };
            let base_ok = baseline.is_some_and(|i| self.trials[i].is_decidable(min_window));
            self.width_cov = WidthSearchCoverage {
                required: false,
                performed: false,
                completed: base_ok,
                stop_reason: if base_ok {
                    if self.op.precision_only {
                        "precision_only".into()
                    } else {
                        "not_tunable".into()
                    }
                } else {
                    baseline
                        .map(|i| self.trials[i].non_decidable_reason().to_string())
                        .unwrap_or_else(|| "deadline".into())
                },
                searched_keys: Vec::new(),
            };
            (baseline, baseline, derived.clone())
        } else {
            self.search(&derived, winner)?
        };

        // Derive final placement from the winning trial rather than `self.current`,
        // which may belong to a later rejected width trial.
        let placed: BTreeMap<String, String> = best
            .map(|wi| {
                self.trials[wi]
                    .stage_device
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_else(|| {
                self.current
                    .as_ref()
                    .map(|l| l.ready.stage_device.clone())
                    .unwrap_or_default()
            });
        let best_decidable = best.is_some_and(|i| self.trials[i].is_decidable(min_window));
        let complete = self.precision_cov.done
            && self.engine_cov.done
            && self.detect_cov.done
            && self.width_cov.completed
            && best_decidable;
        let reason = if complete {
            if self.width_cov.stop_reason == "trial_cap" {
                "trial_cap".to_string()
            } else if self.op.precision_only {
                "precision_only".to_string()
            } else if !tunable {
                "not_tunable".to_string()
            } else {
                "completed".to_string()
            }
        } else if !self.precision_cov.done {
            self.precision_cov.stop_reason.clone()
        } else if !self.engine_cov.done {
            self.engine_cov.stop_reason.clone()
        } else if !self.detect_cov.done {
            self.detect_cov.stop_reason.clone()
        } else if !self.width_cov.completed {
            self.width_cov.stop_reason.clone()
        } else {
            best.map(|i| self.trials[i].non_decidable_reason().to_string())
                .unwrap_or_else(|| "insufficient_data".into())
        };

        // Never send a partial/incomplete result to a legacy server as ordinary BenchDone.
        if !complete && !self.config.server_supports_bench_modes {
            return Err(BenchAbort::Fatal(format!(
                "benchmark incomplete ({reason}); not sent to legacy server"
            )));
        }

        let per_page = |pps: f64| {
            if pps.is_finite() && pps > 0.0 {
                r4(1.0 / pps)
            } else {
                Value::Null
            }
        };
        let measured_window = best
            .map(|i| self.trials[i].window.window_seconds)
            .unwrap_or(0.0);
        let mut done = Map::new();
        done.insert("mode".into(), json!("full"));
        done.insert(
            "outcome".into(),
            json!(if complete { "complete" } else { "incomplete" }),
        );
        done.insert("reason".into(), json!(reason));
        done.insert(
            "coverage".into(),
            self.coverage_value(measured_window, min_window),
        );
        done.insert("spec_echo".into(), self.spec_echo());

        if let (Some(bi), Some(wi)) = (baseline, best) {
            let (b, w) = (&self.trials[bi], &self.trials[wi]);
            let mut base = Map::new();
            base.insert("pages_per_second".into(), r4(b.pages_per_second()));
            base.insert("seconds_per_page".into(), per_page(b.pages_per_second()));
            base.extend(b.window.to_map());
            done.insert("baseline".into(), Value::Object(base));

            let mut top = Map::new();
            top.insert("trial".into(), json!(w.n));
            top.insert(
                "stage_workers".into(),
                Value::Object(
                    self.keys
                        .iter()
                        .zip(widths.iter().zip(&derived))
                        .filter(|(_, (w, d))| w != d)
                        .map(|(k, (w, _))| (k.clone(), json!(w)))
                        .collect(),
                ),
            );
            top.insert("queue_capacity".into(), json!({}));
            top.insert(
                "stage_device".into(),
                Value::Object(
                    placed
                        .iter()
                        .filter(|(k, v)| asked_devices.get(*k).is_some_and(|a| a != *v))
                        .map(|(k, v)| (k.clone(), json!(v)))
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
            if complete {
                done.insert("best".into(), Value::Object(top));
            } else {
                // Separate incomplete best-so-far from actionable `best`.
                done.insert("best".into(), Value::Null);
                done.insert("partial".into(), Value::Object(top));
            }
        } else {
            done.insert("baseline".into(), Value::Null);
            done.insert("best".into(), Value::Null);
        }

        if complete {
            if let Some(p) = &self.precision {
                done.insert("precision".into(), json!(p));
                done.insert("precision_mode".into(), json!(self.mode));
            }
            if !self.precision_trials.is_empty() {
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
                            trials.push(json!({
                                "precision": t.precision,
                                "pages_per_second": r4(t.pages_per_second()),
                                "chosen": t.precision == self.precision,
                            }));
                        }
                    }
                }
                done.insert("precision_trials".into(), Value::Array(trials));
                done.insert("precision_why".into(), json!(self.precision_why));
            }
        }
        let (rss, vram) = self.peaks();
        done.insert("peak_rss_mb".into(), rss);
        done.insert("peak_vram_mb".into(), vram);
        self.check()?;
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

/// The formats `device` (a catalog entry; None: a device the catalog does not list,
/// fp32 only) runs a row of `engine` in precision `mode` at, as the machine reports it
/// (`policy::device_formats`: bf16 only where native for the auto modes — the rule the
/// engines resolve with and the library judges with; a format only some engines run
/// there counts for those only).
fn row_device_formats(
    engine: &str,
    mode: &str,
    device: Option<&bunko_proto::Device>,
) -> BTreeSet<String> {
    match device {
        Some(d) => policy::device_formats(
            mode,
            &policy::formats_for_engine(&d.formats, &d.format_engines, Some(engine)),
            d.provider.as_deref().or(Some("cpu")),
            d.arch.as_deref(),
        ),
        None => BTreeSet::from([policy::FP32.to_string()]),
    }
}

/// The precision candidates a row of `engine` in precision `mode` tries on `device`
/// (empty: nothing to try): what its mode can resolve to there, when that needs a
/// benchmark (balanced/speed with more than one, or another backend of the format).
fn row_precision_candidates(
    engine: &str,
    mode: &str,
    device: Option<&bunko_proto::Device>,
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
