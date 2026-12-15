//! Benchmarks: the queue, hold and pre-empt contract and the stored results (spec
//! ocr-generations-bench §6; 0.5.2 `ocr/bench.py` `BenchService`). The measurement
//! itself runs on a processor — this server's own in-process one or a remote one —
//! answering a `bench` op (`bunko_processor::bench`); the library builds the sample,
//! holds and pre-empts that machine's OCR while its line runs, follows the `bench_*`
//! events, completes the result the way `_read_composed` did and stores it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use bunko_core::generations::{Generation, parse_bench_spec};
use bunko_proto::{BenchMode, BenchOp, CAP_BENCH_MODES, Event, Op, PoolsSpec, RowSpec};
use bunko_sched::bench::{BENCH_QUICK_BUDGET_SECONDS, BENCH_SHORT_WINDOW_SECONDS};
use bunko_sched::precision as policy;
use bunko_sched::py::as_float;
use serde_json::{Map, Value, json};

use super::claim::catalog_can_run;
use super::{ConfirmDue, ConfirmKey, FullBenchKind, Msg, Scheduler};
use crate::ocr::profiles::{POOL_AUTO, profile_key};
use crate::ocr::types::{Job, LOCAL};

pub const BENCH_MAX_TRIALS: i64 = 8;
pub const BENCH_BUDGET_SECONDS: f64 = 900.0;
pub const BENCH_SLACK_SECONDS: f64 = 1800.0;
/// Separate server watchdog for model download, load, and warm-up (`phase == "loading"`).
pub const BENCH_LOAD_WARMUP_WATCHDOG_SECONDS: f64 = 1200.0;
/// Separate server watchdog for quick preview measurement (`phase == "measuring"`).
pub const BENCH_QUICK_WATCHDOG_SECONDS: f64 = 120.0;
/// Watchdog when a measuring benchmark produces no progress or trial updates.
pub const BENCH_NO_EMISSION_WATCHDOG_SECONDS: f64 = 180.0;
/// How long an in-memory quick preview remains valid for display before expiring.
pub const BENCH_PREVIEW_TTL_SECONDS: f64 = 86_400.0;
const BENCH_CONFIRM_BACKOFF_INITIAL_SECONDS: f64 = 60.0;
const BENCH_CONFIRM_BACKOFF_MAX_SECONDS: f64 = 3600.0;
pub const DEFAULT_SAMPLE_PAGES: i64 = 32;
pub const MIN_SAMPLE_PAGES: i64 = 4;
pub const MAX_SAMPLE_PAGES: i64 = 512;
pub const MAX_DRAFT_RESULTS: usize = 32;
/// The volume the estimates are quoted for (`BENCH_VOLUME_PAGES`, mirrored in admin.js).
const BENCH_VOLUME_PAGES: f64 = 200.0;
const EMPTY_LIBRARY: &str = "there are no volumes in the library to benchmark with \u{2014} upload one first, then the numbers are measured on your own pages";

/// `POST /api/ocr/generations/<key>/bench`'s arguments.
#[derive(Clone, Debug, Default)]
pub struct BenchRequest {
    pub key: String,
    pub spec: Option<Value>,
    pub pages: Option<Value>,
    /// `"local"` or a connected processor's name.
    pub processor: String,
    pub autobench: bool,
    pub precision_only: bool,
    /// Negotiated benchmark mode (`Full` by default for manual requests).
    pub mode: BenchMode,
    /// Idle-time confirmation queued after a quick preview; yields to arriving work.
    pub background_confirm: bool,
    /// Originally required full search kind when starting a quick autobench.
    pub full_kind: Option<FullBenchKind>,
}

/// One queued or running benchmark.
#[derive(Clone, Debug)]
pub struct BenchRun {
    pub key: String,
    pub bid: String,
    pub machine: String,
    /// What is measured: the parsed spec, or the saved row.
    pub row: Generation,
    pub draft: bool,
    pub autobench: bool,
    pub precision_only: bool,
    pub mode: BenchMode,
    pub background_confirm: bool,
    pub full_kind: Option<FullBenchKind>,
    pub confirm_key: Option<ConfirmKey>,
    /// Snapshot of the saved row and effective pools at enqueue time, to reject stale
    /// completions if the row changed while the benchmark was running.
    pub row_snapshot: Option<(Generation, PoolsSpec)>,
    /// Set to true by `complete_done` ONLY after every server-side completeness and
    /// provenance check succeeds for a full/precision-only result.
    pub verified_complete: bool,
    pub pages: i64,
    pub data: Map<String, Value>,
    pub started_mono: Option<f64>,
    /// The sample is being packed on a helper thread.
    pub building: bool,
    /// The sample is packed (`pages`, `volumes`): a run sent again reuses it.
    pub built: Option<(i64, i64)>,
    pub sent: bool,
    /// The processor's `fatal`, said before its `exit`.
    pub fatal: Option<String>,
    /// When it was asked for, when it entered its `phase`, and when it last said
    /// anything (the scheduler's monotonic clock): what lets the panel show a slow
    /// benchmark is alive ([`BenchRun::clock`]).
    pub enqueued_mono: f64,
    pub phase_mono: f64,
    pub progress_mono: f64,
}

/// `phase` of a benchmark: where it is, in the order it gets there. `queued` (waiting
/// for the machine), `sampling` (picking pages from the library), `loading` (the
/// machine fetches the model if it has not got it, loads it, and reads a few warm-up
/// pages: on a card's first run this includes choosing its kernels and can take
/// minutes), `measuring` (trials, with `progress`), then its end state (`done`,
/// `failed`, `cancelled`).
impl BenchRun {
    /// Enter `phase` (its clock restarts only when the phase changes); either way the
    /// run was heard from at `mono`.
    pub fn set_phase(&mut self, phase: &str, mono: f64) {
        if self.data.get("phase").and_then(Value::as_str) != Some(phase) {
            self.data.insert("phase".into(), json!(phase));
            self.phase_mono = mono;
        }
        self.progress_mono = mono;
    }

    /// `elapsed_seconds` since it was asked for, `phase_seconds` in its phase, and
    /// `quiet_seconds` since it last reported, at `now`.
    pub fn clock(&self, now: f64) -> Map<String, Value> {
        let secs = |since: f64| json!(((now - since).max(0.0) * 10.0).round() / 10.0);
        let mut out = Map::new();
        out.insert("elapsed_seconds".into(), secs(self.enqueued_mono));
        out.insert("phase_seconds".into(), secs(self.phase_mono));
        out.insert("quiet_seconds".into(), secs(self.progress_mono));
        out
    }
}

/// An in-memory quick preview estimate kept with provenance and expiry; never written to
/// `.ocr-bench.json` or processor profiles.
#[derive(Clone, Debug)]
pub struct PreviewEntry {
    pub key: ConfirmKey,
    pub data: Map<String, Value>,
    pub expires_mono: f64,
}

#[derive(Default, Debug)]
pub struct BenchState {
    /// One FIFO line per machine.
    pub lines: HashMap<String, VecDeque<BenchRun>>,
    /// Global FIFO of keys for `queue.running` / `queue.queued`.
    pub order: Vec<(String, String)>,
    /// The last result of each `(key, machine)`.
    pub recent: indexmap::IndexMap<(String, String), Map<String, Value>>,
    /// Non-authoritative quick previews kept separately in memory with provenance & TTL.
    pub previews: HashMap<(String, String), PreviewEntry>,
    /// Machines whose line holds (and pre-empted) their OCR.
    pub holding: HashMap<String, Vec<Value>>,
    /// The autobench runs of processors that dropped off, by name, kept for their
    /// return ([`Scheduler::bench_machine_back`]).
    pub parked: HashMap<String, Parked>,
}

/// How long a processor that dropped off keeps its autobench runs for its return: past
/// the longest wait between its reconnect attempts (5 minutes), with room for a restart.
pub const BENCH_PARK_SECONDS: f64 = 600.0;

/// A dropped processor's autobench runs. A processor reconnects whenever its link drops
/// or its backend changes. Asking for every benchmark again on each return re-packs
/// each sample from the library (provider reads on a cloud library), so the line waits
/// here instead, for as long as the machine comes back unchanged.
#[derive(Debug)]
pub struct Parked {
    /// What it registered with: `(host, catalog)`.
    pub identity: (Value, Value),
    /// The monotonic time after which the runs are given up.
    pub until: f64,
    pub runs: VecDeque<BenchRun>,
}

fn bench_error(status: u16, message: impl Into<String>) -> (u16, Value) {
    (
        status,
        json!({"error": message.into(), "row": null, "field": null}),
    )
}

/// Ensure a persisted `.ocr-bench.json` entry loaded from disk is marked `can_apply = false`
/// (display-only) unless it carries explicit verified full-search evidence.
pub fn sanitize_historical_bench(b: &mut Map<String, Value>) {
    let min_w = bunko_sched::bench::BENCH_MIN_WINDOW_SECONDS - 1e-3;
    let verified = b.get("can_apply") == Some(&json!(true))
        && b.get("mode").and_then(Value::as_str) == Some("full")
        && b.get("outcome").and_then(Value::as_str) == Some("complete")
        && b.get("precision_only") != Some(&json!(true))
        && b.get("best")
            .and_then(Value::as_object)
            .is_some_and(|best| {
                best.get("short_window") != Some(&json!(true))
                    && as_float(best.get("window_seconds"))
                        .is_some_and(|w| w.is_finite() && w >= min_w)
            });
    if !verified {
        b.insert("can_apply".into(), json!(false));
    }
}

/// `DRAFT_KEY_RE`: `^draft-[a-z0-9-]{1,24}\Z`.
pub fn is_draft(key: &str) -> bool {
    key.strip_prefix("draft-").is_some_and(|rest| {
        (1..=24).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    })
}

/// `bench_sample_filename`: `[A-Za-z0-9_-]` of the id, at most 80, + `.cbz`.
pub fn bench_sample_filename(bid: &str) -> String {
    let safe: String = bid
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(80)
        .collect();
    format!(
        "{}.cbz",
        if safe.is_empty() {
            "sample".to_string()
        } else {
            safe
        }
    )
}

/// `_spec_payload`: the recipe a benchmark measured, never the row's identity.
fn spec_payload(row: &Generation) -> Value {
    let mut m = Map::new();
    m.insert("engine".into(), json!(row.engine));
    if let Some(d) = &row.detector {
        m.insert("detector".into(), json!(d));
    }
    m.insert("patch_budget".into(), json!(row.patch_budget));
    if row.precision_applies() && row.precision != bunko_core::engines::DEFAULT_PRECISION_MODE {
        m.insert("precision".into(), json!(row.precision));
    }
    m.insert("pools".into(), row.pools.to_value());
    Value::Object(m)
}

/// The measured row as the `bench` op carries it: its own pools (the processor strips
/// the widths and capacities unless the run is precision-only), no pick.
fn bench_spec(row: &Generation) -> RowSpec {
    RowSpec {
        id: row.id.clone(),
        name: row.name.clone(),
        engine: row.engine.clone(),
        detector: row.detector.clone(),
        patch_budget: row.patch_budget,
        precision: row.precision.clone(),
        pools: PoolsSpec {
            stage_workers: row.pools.stage_workers.clone(),
            queue_capacity: row.pools.queue_capacity.clone(),
            stage_device: row.pools.stage_device.clone(),
        },
        precision_pick: None,
        precision_why: String::new(),
        primary: row.primary,
    }
}

/// `cpu_label()`: the CPU as a person would name it, with its core count (the admin
/// sizes a machine's worker budget from that `(N cores)` suffix).
pub fn cpu_label(cpu: &str, cores: Option<u32>) -> String {
    match cores {
        Some(n) if n > 0 && !cpu.contains(" core") => {
            format!("{cpu} ({n} core{})", if n == 1 { "" } else { "s" })
        }
        _ => cpu.to_string(),
    }
}

/// `_physical_cores()`: distinct (physical id, core id) pairs of `/proc/cpuinfo`, else
/// the logical count — cores, not threads, what a pool width competes for.
pub fn physical_cores() -> Option<u32> {
    // unmounted: procfs, not the library.
    #[allow(clippy::disallowed_methods)]
    let text = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mut pairs = std::collections::BTreeSet::new();
    let mut physical: Option<String> = None;
    for line in text.lines() {
        let value = || line.split_once(':').map(|(_, v)| v.trim().to_string());
        if line.starts_with("physical id") {
            physical = value();
        } else if line.starts_with("core id")
            && let (Some(p), Some(c)) = (physical.clone(), value())
        {
            pairs.insert((p, c));
        }
    }
    if !pairs.is_empty() {
        return Some(pairs.len() as u32);
    }
    std::thread::available_parallelism()
        .ok()
        .map(|n| n.get() as u32)
}

#[cfg(test)]
static HAS_ARCHIVE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Is there any `.cbz` under the library? (Stops at the first.)
fn has_archive(library: &Path) -> bool {
    #[cfg(test)]
    HAS_ARCHIVE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut stack = vec![library.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = bunko_store::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                stack.push(entry.path());
            } else if bunko_library::sidecar::is_cbz_name(&entry.file_name().to_string_lossy()) {
                return true;
            }
        }
    }
    false
}

/// `build_sample`: up to `pages` story pages spread over the library's volumes,
/// round-robin across series, packed as a stored zip. `(pages, volumes)`.
pub fn build_sample(library: &Path, out: &Path, wanted: i64) -> Result<(i64, i64), String> {
    use std::io::Write;
    let mut by_series: std::collections::BTreeMap<String, Vec<PathBuf>> = Default::default();
    for cbz in crate::ocr::owed::list_archives(library) {
        let series = cbz
            .parent()
            .and_then(|p| crate::ocr::types::rel_of(library, p))
            .unwrap_or_default();
        by_series.entry(series).or_default().push(cbz);
    }
    if by_series.is_empty() {
        return Err(EMPTY_LIBRARY.into());
    }
    for list in by_series.values_mut() {
        list.sort_by(|a, b| {
            let name = |p: &PathBuf| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            bunko_sched::job_order::natural_cmp(&name(a), &name(b))
        });
    }
    let mut ordered = Vec::new();
    let longest = by_series.values().map(Vec::len).max().unwrap_or(0);
    for i in 0..longest {
        for list in by_series.values() {
            if let Some(p) = list.get(i) {
                ordered.push(p.clone());
            }
        }
    }
    // Every machine benchmarks with this one sample, so it keeps to volumes every 0.7
    // release reads (no page format of `bunko_proto::PAGE_FORMATS_SINCE`); a library of
    // nothing else benchmarks with what it has. Volumes are opened one at a time as the
    // sample fills, the others' only when none of those could be read: on a cloud
    // library opening one is a provider read, and the sample needs a few volumes, not
    // the library.
    let newer = |volume: &bunko_library::Volume| {
        volume.pages().iter().any(|page| {
            page.path
                .rfind('.')
                .is_some_and(|i| !bunko_proto::release_reads_page("0.7.0", &page.path[i..]))
        })
    };
    let wanted = wanted.clamp(MIN_SAMPLE_PAGES, MAX_SAMPLE_PAGES);
    let per_archive = 4.max(((wanted as f64) / (ordered.len() as f64)).ceil() as i64);
    // unmounted: the benchmark sample lives in the `.processing` spool.
    #[allow(clippy::disallowed_methods)]
    let file =
        std::fs::File::create(out).map_err(|e| format!("could not write the sample: {e}"))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut extracted = 0i64;
    let mut volumes = 0i64;
    let mut readable = false;
    let mut later: Vec<PathBuf> = Vec::new();
    for (first_pass, list) in [(true, ordered), (false, Vec::new())] {
        let list = if first_pass {
            list
        } else if readable {
            break;
        } else {
            std::mem::take(&mut later)
        };
        for cbz in list {
            if extracted >= wanted {
                break;
            }
            let Ok(volume) = bunko_library::Volume::open(&cbz) else {
                continue;
            };
            if first_pass && newer(&volume) {
                later.push(cbz);
                continue;
            }
            let total = volume.pages().len() as i64;
            if total == 0 {
                continue;
            }
            readable = true;
            let count = per_archive.min(wanted - extracted);
            let picks: Vec<i64> = if count >= total {
                (0..total).collect()
            } else {
                let edge = 2.min((total - count) / 2);
                let span = total - 2 * edge;
                let step = span as f64 / count as f64;
                let mut set: Vec<i64> = (0..count)
                    .map(|i| edge + (span - 1).min(((i as f64 + 0.5) * step) as i64))
                    .collect();
                set.sort();
                set.dedup();
                set
            };
            let stem: String = cbz
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            // `[^A-Za-z0-9._-]+` → `_`, first 40 characters.
            let mut safe = String::new();
            let mut in_run = false;
            for c in stem.chars() {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    safe.push(c);
                    in_run = false;
                } else if !in_run {
                    safe.push('_');
                    in_run = true;
                }
            }
            let safe: String = safe.chars().take(40).collect();
            let mut took = false;
            for index in picks {
                let page = &volume.pages()[index as usize];
                let suffix = page
                    .path
                    .rfind('.')
                    .map(|i| page.path[i..].to_lowercase())
                    .unwrap_or_default();
                let Ok(bytes) = volume.read_page(index as usize) else {
                    continue;
                };
                let name = format!("{extracted:04}_{safe}{suffix}");
                if zip
                    .start_file(name, options)
                    .and_then(|_| zip.write_all(&bytes).map_err(Into::into))
                    .is_err()
                {
                    return Err("could not write the sample".into());
                }
                extracted += 1;
                took = true;
            }
            if took {
                volumes += 1;
            }
        }
    }
    zip.finish()
        .and_then(|mut w| w.flush().map_err(Into::into))
        .map_err(|e| format!("could not write the sample: {e}"))?;
    if !readable {
        return Err("the library's archives have no readable pages to benchmark with".into());
    }
    if extracted == 0 {
        return Err(
            "no pages could be read out of the library's archives to benchmark with".into(),
        );
    }
    Ok((extracted, volumes))
}

fn int_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `_workers_to_apply` / `_capacity_to_apply`: the runner's table, then each width the
/// spec pins and the search left alone — the pin when the winning trial ran at it,
/// `"auto"` otherwise (a benchmark never persists what it did not measure).
#[allow(dead_code)]
fn table_to_apply(
    best: Option<&Value>,
    pins: &std::collections::BTreeMap<String, u32>,
    ran: Option<&Value>,
) -> Map<String, Value> {
    let mut table: Map<String, Value> = best
        .and_then(Value::as_object)
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| int_of(v).map(|n| (k.clone(), json!(n))))
                .collect()
        })
        .unwrap_or_default();
    for (key, pin) in pins {
        if table.contains_key(key) {
            continue;
        }
        let same = ran
            .and_then(|r| r.get(key))
            .and_then(int_of)
            .is_some_and(|n| n == i64::from(*pin));
        table.insert(
            key.clone(),
            if same { json!(pin) } else { json!(POOL_AUTO) },
        );
    }
    table
}

/// Verified whole-table projection for Apply: preserves every pin whose key was not
/// actually searched (or omitted by the runner), only resetting a pin to `"auto"` when
/// that specific key was verified as searched and the winning trial actually ran at a
/// different width.
fn table_to_apply_verified(
    best: Option<&Value>,
    pins: &std::collections::BTreeMap<String, u32>,
    ran: Option<&Value>,
    searched_keys: &HashSet<String>,
) -> Map<String, Value> {
    let mut table: Map<String, Value> = best
        .and_then(Value::as_object)
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| int_of(v).map(|n| (k.clone(), json!(n))))
                .collect()
        })
        .unwrap_or_default();
    for (key, pin) in pins {
        if table.contains_key(key) {
            continue;
        }
        if !searched_keys.contains(key) {
            table.insert(key.clone(), json!(pin));
            continue;
        }
        match ran.and_then(|r| r.get(key)).and_then(int_of) {
            Some(n) if n != i64::from(*pin) => {
                table.insert(key.clone(), json!(POOL_AUTO));
            }
            _ => {
                table.insert(key.clone(), json!(pin));
            }
        }
    }
    table
}

fn pools_to_json_table_u32(pins: &std::collections::BTreeMap<String, u32>) -> Map<String, Value> {
    pins.iter().map(|(k, v)| (k.clone(), json!(v))).collect()
}

fn pools_to_json_table_str(
    pins: &std::collections::BTreeMap<String, String>,
) -> Map<String, Value> {
    pins.iter().map(|(k, v)| (k.clone(), json!(v))).collect()
}

fn whitelist_reason(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(Value::as_str)?.trim();
    if s.is_empty() {
        return None;
    }
    Some(s.chars().take(64).collect())
}

fn whitelist_string_vec(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr.iter().take(64) {
        let s = item.as_str()?;
        out.push(s.chars().take(64).collect());
    }
    Some(out)
}

fn whitelist_phase_coverage(v: Option<&Value>) -> Option<Value> {
    let obj = v?.as_object()?;
    let required = obj.get("required").and_then(Value::as_bool)?;
    let expected = whitelist_string_vec(obj.get("expected"))?;
    let tried = whitelist_string_vec(obj.get("tried"))?;
    let load_failed = whitelist_string_vec(obj.get("load_failed"))?;
    let skipped = whitelist_string_vec(obj.get("skipped"))?;
    let completed = whitelist_string_vec(obj.get("completed"))?;
    let done = obj.get("done").and_then(Value::as_bool)?;
    let stop_reason = whitelist_reason(obj.get("stop_reason")).unwrap_or_default();
    Some(json!({
        "required": required,
        "expected": expected,
        "tried": tried,
        "load_failed": load_failed,
        "skipped": skipped,
        "completed": completed,
        "done": done,
        "stop_reason": stop_reason,
    }))
}

fn whitelist_width_coverage(v: Option<&Value>) -> Option<Value> {
    let obj = v?.as_object()?;
    let required = obj.get("required").and_then(Value::as_bool)?;
    let performed = obj.get("performed").and_then(Value::as_bool)?;
    let completed = obj.get("completed").and_then(Value::as_bool)?;
    let stop_reason = whitelist_reason(obj.get("stop_reason")).unwrap_or_default();
    let searched_keys = whitelist_string_vec(obj.get("searched_keys")).unwrap_or_default();
    Some(json!({
        "required": required,
        "performed": performed,
        "completed": completed,
        "stop_reason": stop_reason,
        "searched_keys": searched_keys,
    }))
}

fn whitelist_coverage(v: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = v?.as_object()?;
    let mut out = Map::new();
    for phase in ["precision", "engine_placement", "detect_placement"] {
        if let Some(p) = whitelist_phase_coverage(obj.get(phase)) {
            out.insert(phase.into(), p);
        }
    }
    if let Some(w) = whitelist_width_coverage(obj.get("width_search")) {
        out.insert("width_search".into(), w);
    }
    for key in ["measured_window_seconds", "target_window_seconds"] {
        if let Some(w) = as_float(obj.get(key)).filter(|x| x.is_finite() && *x >= 0.0) {
            out.insert(key.into(), bunko_sched::py::float_value(w));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn phase_stop_is_failure(reason: &str) -> bool {
    matches!(
        reason,
        "deadline"
            | "measurement_failed"
            | "failed_emissions"
            | "short_window"
            | "zero_span"
            | "timeout"
            | "no_emissions"
            | "insufficient_data"
            | "all_load_failed"
            | "no_candidates"
            | "quick_preview"
    )
}

fn validate_full_coverage(
    cov: &Map<String, Value>,
    precision_only: bool,
    min_window: f64,
    req_precision: &[String],
    req_engine: &[String],
    req_detect: &[String],
) -> bool {
    let min_w = (min_window - 1e-3).max(0.0);
    let measured_ok =
        as_float(cov.get("measured_window_seconds")).is_some_and(|w| w.is_finite() && w >= min_w);
    let target_ok =
        as_float(cov.get("target_window_seconds")).is_some_and(|w| w.is_finite() && w >= min_w);
    if !measured_ok || !target_ok {
        return false;
    }

    for (phase, req) in [
        ("precision", req_precision),
        ("engine_placement", req_engine),
        ("detect_placement", req_detect),
    ] {
        let Some(p) = cov.get(phase).and_then(Value::as_object) else {
            return false;
        };
        let required = p.get("required").and_then(Value::as_bool).unwrap_or(false);
        let done = p.get("done").and_then(Value::as_bool).unwrap_or(false);
        let skipped_empty = p
            .get("skipped")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        let stop_reason = p.get("stop_reason").and_then(Value::as_str).unwrap_or("");
        if !done || !skipped_empty || phase_stop_is_failure(stop_reason) {
            return false;
        }
        let expected: Vec<&str> = p
            .get("expected")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let completed: Vec<&str> = p
            .get("completed")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let load_failed: Vec<&str> = p
            .get("load_failed")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !req.is_empty() {
            if !required || completed.is_empty() {
                return false;
            }
            for cand in req {
                if !expected.contains(&cand.as_str()) {
                    return false;
                }
            }
        }
        if required && (expected.is_empty() || completed.is_empty()) {
            return false;
        }
        for cand in &expected {
            let in_completed = completed.contains(cand);
            let in_load_failed = load_failed.contains(cand);
            if in_completed == in_load_failed {
                // Must be in exactly one of `completed` or `load_failed` — never merely `tried`.
                return false;
            }
        }
    }
    let Some(w) = cov.get("width_search").and_then(Value::as_object) else {
        return false;
    };
    let completed = w.get("completed").and_then(Value::as_bool).unwrap_or(false);
    let performed = w.get("performed").and_then(Value::as_bool).unwrap_or(false);
    let stop_reason = w.get("stop_reason").and_then(Value::as_str).unwrap_or("");
    if !completed || phase_stop_is_failure(stop_reason) {
        return false;
    }
    if precision_only && performed {
        return false;
    }
    true
}

fn rate_matches(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-3 * b.abs().max(1.0)
}

fn trial_matches_full_window(t: &Map<String, Value>, min_window: f64) -> bool {
    trial_is_clean(t)
        && t.get("short_window") != Some(&json!(true))
        && as_float(t.get("window_seconds"))
            .is_some_and(|w| w.is_finite() && w >= (min_window - 1e-3).max(0.0))
}

fn trial_matches_pools(t: &Map<String, Value>, pools: &bunko_core::generations::Pools) -> bool {
    if let Some(sw) = t.get("stage_workers").and_then(Value::as_object) {
        for (k, pin) in &pools.stage_workers {
            if let Some(v) = sw.get(k)
                && int_of(v) != Some(i64::from(*pin))
            {
                return false;
            }
        }
    }
    if let Some(qc) = t.get("queue_capacity").and_then(Value::as_object) {
        for (k, pin) in &pools.queue_capacity {
            if let Some(v) = qc.get(k)
                && int_of(v) != Some(i64::from(*pin))
            {
                return false;
            }
        }
    }
    if let Some(sd) = t.get("stage_device").and_then(Value::as_object) {
        for (k, pin) in &pools.stage_device {
            if pin.is_empty() || pin == "auto" {
                continue;
            }
            if let Some(v) = sd.get(k).and_then(Value::as_str)
                && v != pin
            {
                return false;
            }
        }
    }
    true
}

fn best_tables_match_winner(best_in: &Map<String, Value>, winner: &Map<String, Value>) -> bool {
    for table_key in ["stage_workers", "queue_capacity"] {
        if let Some(best_tbl) = best_in.get(table_key).and_then(Value::as_object)
            && !best_tbl.is_empty()
        {
            let Some(win_tbl) = winner.get(table_key).and_then(Value::as_object) else {
                return false;
            };
            for (k, v) in best_tbl {
                let Some(n) = int_of(v).filter(|n| *n > 0) else {
                    return false;
                };
                if win_tbl.get(k).and_then(int_of) != Some(n) {
                    return false;
                }
            }
        }
    }
    if let Some(best_dev) = best_in.get("stage_device").and_then(Value::as_object)
        && !best_dev.is_empty()
    {
        let Some(win_dev) = winner.get("stage_device").and_then(Value::as_object) else {
            return false;
        };
        for (k, v) in best_dev {
            let Some(dev) = v.as_str().filter(|s| !s.is_empty()) else {
                return false;
            };
            if win_dev.get(k).and_then(Value::as_str) != Some(dev) {
                return false;
            }
        }
    }
    true
}

fn verified_searched_keys(
    cov_map: &Map<String, Value>,
    trials: &[Map<String, Value>],
    best_in: &Map<String, Value>,
    min_window: f64,
) -> HashSet<String> {
    let declared: HashSet<String> = cov_map
        .get("width_search")
        .and_then(|w| w.get("searched_keys"))
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if declared.is_empty() {
        return HashSet::new();
    }
    let mut widths_seen: HashMap<String, HashSet<i64>> = HashMap::new();
    for t in trials {
        if !trial_matches_full_window(t, min_window) {
            continue;
        }
        if let Some(sw) = t.get("stage_workers").and_then(Value::as_object) {
            for (k, v) in sw {
                if let Some(n) = int_of(v).filter(|n| *n > 0) {
                    widths_seen.entry(k.clone()).or_default().insert(n);
                }
            }
        }
    }
    let best_keys: HashSet<&str> = best_in
        .get("stage_workers")
        .and_then(Value::as_object)
        .map(|o| o.keys().map(String::as_str).collect())
        .unwrap_or_default();
    declared
        .into_iter()
        .filter(|k| {
            widths_seen.get(k).is_some_and(|s| s.len() >= 2) || best_keys.contains(k.as_str())
        })
        .collect()
}

fn whitelist_numeric_table(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object)
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| int_of(v).filter(|n| *n > 0).map(|n| (k.clone(), json!(n))))
                .collect()
        })
        .unwrap_or_default()
}

fn whitelist_string_table(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object)
        .map(|t| {
            t.iter()
                .filter_map(|(k, v)| {
                    v.as_str()
                        .filter(|s| !s.is_empty())
                        .map(|s| (k.clone(), json!(s)))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn whitelist_partial(v: Option<&Value>) -> Value {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut out = Map::new();
    if let Some(n) = obj.get("trial").and_then(int_of) {
        out.insert("trial".into(), json!(n));
    }
    if let Some(pps) = as_float(obj.get("pages_per_second")).filter(|x| x.is_finite() && *x > 0.0) {
        out.insert("pages_per_second".into(), bunko_sched::py::float_value(pps));
    }
    if let Some(w) = as_float(obj.get("window_seconds")).filter(|x| x.is_finite() && *x >= 0.0) {
        out.insert("window_seconds".into(), bunko_sched::py::float_value(w));
    }
    if let Some(p) = obj.get("pages").and_then(int_of).filter(|p| *p >= 0) {
        out.insert("pages".into(), json!(p));
    }
    if let Some(s) = obj.get("short_window").and_then(Value::as_bool) {
        out.insert("short_window".into(), json!(s));
    }
    if let Some(sp) = as_float(obj.get("speedup")).filter(|x| x.is_finite() && *x > 0.0) {
        out.insert("speedup".into(), bunko_sched::py::float_value(sp));
    }
    for k in ["gpu_busy_pct", "cpu_busy_pct"] {
        if let Some(b) = as_float(obj.get(k)).filter(|x| x.is_finite() && *x >= 0.0) {
            out.insert(k.into(), bunko_sched::py::float_value(b));
        }
    }
    out.insert(
        "stage_workers".into(),
        Value::Object(whitelist_numeric_table(obj.get("stage_workers"))),
    );
    out.insert(
        "queue_capacity".into(),
        Value::Object(whitelist_numeric_table(obj.get("queue_capacity"))),
    );
    out.insert(
        "stage_device".into(),
        Value::Object(whitelist_string_table(obj.get("stage_device"))),
    );
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

fn trial_is_clean(t: &Map<String, Value>) -> bool {
    let pps = as_float(t.get("pages_per_second")).is_some_and(|p| p.is_finite() && p > 0.0);
    let failed = t.get("failed_emissions").and_then(int_of).unwrap_or(0);
    let cut = t.get("cut_by_deadline") == Some(&json!(true));
    let timed_out = t.get("timed_out") == Some(&json!(true));
    pps && failed == 0 && !cut && !timed_out
}

/// `_placement_to_apply`: the spec's pins (a pin the run did not honour replaced by
/// where it ran), then what the search moved.
fn placement_to_apply(
    pins: &std::collections::BTreeMap<String, String>,
    placed: Option<&Value>,
    moved: Option<&Value>,
) -> Map<String, Value> {
    let mut table = Map::new();
    for (key, pin) in pins {
        let ran = placed.and_then(|p| p.get(key)).and_then(Value::as_str);
        let explicit = !pin.is_empty() && pin != "auto";
        let value = match ran {
            Some(r) if explicit && !r.is_empty() && r != pin => r.to_string(),
            _ => pin.clone(),
        };
        table.insert(key.clone(), json!(value));
    }
    if let Some(Value::Object(m)) = moved {
        for (k, v) in m {
            table.insert(k.clone(), json!(v.as_str().unwrap_or_default()));
        }
    }
    table
}

/// `_same_as_spec`: applying `best` would change nothing.
fn same_as_spec(row: &Generation, best: &Map<String, Value>) -> bool {
    use std::collections::BTreeMap;
    let ints = |t: &BTreeMap<String, u32>| -> BTreeMap<String, Value> {
        t.iter().map(|(k, v)| (k.clone(), json!(v))).collect()
    };
    let norm = |v: Option<&Value>| -> BTreeMap<String, Value> {
        v.and_then(Value::as_object)
            .map(|t| {
                t.iter()
                    .map(|(k, v)| {
                        let v = if v.as_str() == Some(POOL_AUTO) {
                            v.clone()
                        } else {
                            int_of(v).map_or(v.clone(), |n| json!(n))
                        };
                        (k.clone(), v)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let devices: BTreeMap<String, Value> = row
        .pools
        .stage_device
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let placed: BTreeMap<String, Value> = best
        .get("stage_device")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    norm(best.get("stage_workers")) == ints(&row.pools.stage_workers)
        && norm(best.get("queue_capacity")) == ints(&row.pools.queue_capacity)
        && placed == devices
}

impl Scheduler {
    fn now_iso(&self) -> String {
        bunko_sched::py::iso_utc(self.now())
    }

    fn queue_value(&self) -> Value {
        let mut keys = self.bench.order.iter().map(|(k, _)| k.clone());
        let running = keys.next();
        json!({"running": running, "queued": keys.collect::<Vec<_>>()})
    }

    /// A saved row's NAME, or the key itself (a draft has no row).
    fn bench_display_name(&self, key: &str) -> String {
        self.settings
            .rows
            .iter()
            .find(|r| r.id == key)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| key.to_string())
    }

    /// `enqueue(key, spec, pages, processor, autobench, precision_only)`: validate
    /// everything that can be said at once, then queue on that machine's line.
    pub fn bench_enqueue(&mut self, req: BenchRequest) -> Result<Value, (u16, Value)> {
        let machine = if req.processor.is_empty() {
            LOCAL.to_string()
        } else {
            req.processor.clone()
        };
        let pid = if machine == LOCAL {
            LOCAL.to_string()
        } else {
            match self
                .machines
                .values()
                .find(|m| !m.local && m.name == machine && m.connected())
            {
                Some(m) => m.pid.clone(),
                None => {
                    return Err(bench_error(
                        400,
                        format!(
                            "no processor called {} is connected",
                            bunko_sched::py::py_repr(&json!(machine))
                        ),
                    ));
                }
            }
        };
        if self.machine_paused(&pid) {
            return Err(bench_error(
                409,
                format!(
                    "{} is paused by its owner; benchmarks run once it resumes",
                    if machine == LOCAL {
                        "this server's OCR"
                    } else {
                        machine.as_str()
                    }
                ),
            ));
        }
        let saved = self.settings.rows.iter().find(|r| r.id == req.key).cloned();
        let draft = is_draft(&req.key);
        if saved.is_none() && !draft {
            return Err(bench_error(
                400,
                format!(
                    "there is no generation {} to benchmark",
                    bunko_sched::py::py_repr(&json!(req.key))
                ),
            ));
        }
        let mut row = match &req.spec {
            Some(spec) => match parse_bench_spec(spec) {
                Ok(mut r) => {
                    r.id = req.key.clone();
                    r.name = saved
                        .as_ref()
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| req.key.clone());
                    r.primary = saved.as_ref().is_some_and(|s| s.primary);
                    r.enabled = true;
                    r
                }
                Err(e) => {
                    return Err((
                        400,
                        json!({"error": e.message, "row": null, "field": e.field}),
                    ));
                }
            },
            None => match saved.clone() {
                Some(r) => r,
                None => {
                    return Err(bench_error(
                        400,
                        format!(
                            "there is no generation {} to benchmark \u{2014} send a spec to measure one that is not saved yet",
                            bunko_sched::py::py_repr(&json!(req.key))
                        ),
                    ));
                }
            },
        };
        // Manual Quick runs measure the machine's effective pools (including `@local.json`
        // overrides) whenever pools were not explicitly edited away from the saved row.
        if req.mode == BenchMode::Quick
            && !draft
            && (req.spec.is_none() || saved.as_ref().is_some_and(|s| row.pools == s.pools))
        {
            let eff = self.row_spec(&machine, &row).pools;
            row.pools.stage_workers = eff.stage_workers;
            row.pools.queue_capacity = eff.queue_capacity;
            row.pools.stage_device = eff.stage_device;
        }
        // Judged on the MEASURED row's own placement, against that machine's catalog.
        let stage_device: Map<String, Value> = row
            .pools
            .stage_device
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        if machine == LOCAL {
            if !self.settings.local_processing {
                return Err(bench_error(
                    400,
                    "this server runs no OCR of its own (ocr.local_processing is off); choose a connected processor to benchmark on",
                ));
            }
            if !self.machines.contains_key(LOCAL) {
                return Err(bench_error(
                    409,
                    "this server's OCR has not started yet; benchmark once it is running",
                ));
            }
            let refused = self
                .machines
                .get(LOCAL)
                .and_then(|m| catalog_can_run(&m.catalog, &row, &stage_device));
            if let Some(refusal) = refused {
                return Err(bench_error(
                    400,
                    format!("this server cannot run this row: {refusal}"),
                ));
            }
        } else {
            let refused = self.machines.get(&pid).and_then(|m| {
                if m.installing() {
                    Some("it is still installing".to_string())
                } else {
                    catalog_can_run(&m.catalog, &row, &stage_device)
                }
            });
            if let Some(refusal) = refused {
                return Err(bench_error(
                    400,
                    format!("{machine} cannot run this row: {refusal}"),
                ));
            }
        }
        let pages = match &req.pages {
            None | Some(Value::Null) => DEFAULT_SAMPLE_PAGES,
            Some(v)
                if v.is_i64()
                    && (MIN_SAMPLE_PAGES..=MAX_SAMPLE_PAGES).contains(&v.as_i64().unwrap_or(0)) =>
            {
                v.as_i64().unwrap_or(DEFAULT_SAMPLE_PAGES)
            }
            Some(_) => {
                return Err(bench_error(
                    400,
                    "pages must be a whole number between 4 and 512",
                ));
            }
        };
        if !has_archive(&self.library()) {
            return Err(bench_error(400, EMPTY_LIBRARY));
        }
        if req.mode == BenchMode::Quick
            && !self
                .machines
                .get(&pid)
                .is_some_and(|m| m.supports(CAP_BENCH_MODES))
        {
            return Err(bench_error(
                400,
                format!(
                    "{} does not support quick benchmarks; run a full benchmark instead",
                    if machine == LOCAL {
                        "this server".to_string()
                    } else {
                        machine.clone()
                    }
                ),
            ));
        }
        if self
            .bench
            .lines
            .get(&machine)
            .is_some_and(|l| l.iter().any(|r| r.key == req.key))
        {
            let on = if machine == LOCAL {
                String::new()
            } else {
                format!("on {machine} ")
            };
            return Err(bench_error(
                409,
                format!(
                    "a benchmark of {} is already queued or running {on}\u{2014} re-posting the same row is a no-op",
                    self.bench_display_name(&req.key)
                ),
            ));
        }
        let confirm_key = (!draft).then(|| self.confirm_key(&pid, &row)).flatten();
        let row_snapshot = (!draft)
            .then(|| {
                self.row(&req.key).cloned().map(|saved_row| {
                    let effective = self.row_spec(&machine, &saved_row).pools;
                    (saved_row, effective)
                })
            })
            .flatten();
        let bid = format!("bench-{}", crate::ocr::types::token_hex(6));
        let mono = self.mono();
        let mut data = Map::new();
        data.insert("state".into(), json!("queued"));
        data.insert("phase".into(), json!("queued"));
        data.insert("key".into(), json!(req.key));
        data.insert("generation".into(), json!(req.key));
        data.insert("processor".into(), json!(machine));
        data.insert("autobench".into(), json!(req.autobench));
        data.insert("precision_only".into(), json!(req.precision_only));
        data.insert("mode".into(), json!(req.mode.as_str()));
        data.insert("background_confirm".into(), json!(req.background_confirm));
        data.insert("outcome".into(), Value::Null);
        data.insert("reason".into(), Value::Null);
        data.insert("can_apply".into(), json!(false));
        data.insert("estimate".into(), Value::Null);
        data.insert("partial".into(), Value::Null);
        data.insert("coverage".into(), Value::Null);
        data.insert("spec".into(), spec_payload(&row));
        data.insert("started_at".into(), json!(self.now_iso()));
        data.insert("finished_at".into(), Value::Null);
        data.insert("waiting_for_queue".into(), json!(true));
        data.insert("sample".into(), Value::Null);
        data.insert("host".into(), Value::Null);
        // No monolithic engine is left: every row has a pipeline (the runner says
        // otherwise on `bench_ready`).
        data.insert("tunable".into(), json!(true));
        data.insert("progress".into(), Value::Null);
        data.insert("startup_seconds".into(), Value::Null);
        data.insert("trials".into(), json!([]));
        data.insert("baseline".into(), Value::Null);
        data.insert("best".into(), Value::Null);
        for k in [
            "precision",
            "precision_mode",
            "precision_trials",
            "precision_why",
            "peak_rss_mb",
            "peak_vram_mb",
            "estimates",
        ] {
            data.insert(k.into(), Value::Null);
        }
        data.insert("preempted".into(), json!([]));
        data.insert("error".into(), Value::Null);
        let run = BenchRun {
            key: req.key.clone(),
            bid,
            machine: machine.clone(),
            row,
            draft,
            autobench: req.autobench,
            precision_only: req.precision_only,
            mode: req.mode,
            background_confirm: req.background_confirm,
            full_kind: req.full_kind,
            confirm_key,
            row_snapshot,
            verified_complete: false,
            pages,
            data,
            started_mono: None,
            building: false,
            built: None,
            sent: false,
            fatal: None,
            enqueued_mono: mono,
            phase_mono: mono,
            progress_mono: mono,
        };
        self.bench
            .lines
            .entry(machine.clone())
            .or_default()
            .push_back(run);
        self.bench.order.push((req.key.clone(), machine.clone()));
        self.bump_page();
        self.bench_advance(&machine);
        Ok(self.bench_get(&req.key, &machine))
    }

    /// `get(key, processor)`: live → recent → saved (local, saved rows) → idle.
    pub fn bench_get(&self, key: &str, machine: &str) -> Value {
        let machine = if machine.is_empty() { LOCAL } else { machine };
        if let Some(line) = self.bench.lines.get(machine)
            && let Some(pos) = line.iter().position(|r| r.key == key)
        {
            let mut data = line[pos].data.clone();
            if data.get("state") != Some(&json!("running")) {
                data.insert("progress".into(), Value::Null);
            }
            data.extend(line[pos].clock(self.mono()));
            data.insert("position".into(), json!(pos));
            data.insert("queue".into(), self.queue_value());
            return Value::Object(data);
        }
        // Parked for its machine's return: queued, with no place in a line yet.
        if let Some(run) = self
            .bench
            .parked
            .get(machine)
            .and_then(|p| p.runs.iter().find(|r| r.key == key))
        {
            let mut data = run.data.clone();
            data.insert("progress".into(), Value::Null);
            data.insert("position".into(), Value::Null);
            data.insert("waiting_for_machine".into(), json!(true));
            data.extend(run.clock(self.mono()));
            data.insert("queue".into(), self.queue_value());
            return Value::Object(data);
        }
        let mut found = self
            .bench
            .recent
            .get(&(key.to_string(), machine.to_string()))
            .cloned();
        if found.is_none()
            && let Some(preview) = self
                .bench
                .previews
                .get(&(key.to_string(), machine.to_string()))
                .filter(|p| self.mono() <= p.expires_mono)
        {
            let still_matches = self
                .machine_by_name(machine)
                .and_then(|m| self.row(key).and_then(|r| self.confirm_key(&m.pid, r)))
                .is_some_and(|ck| ck == preview.key);
            if still_matches {
                found = Some(preview.data.clone());
            }
        }
        if found.is_none() && machine == LOCAL && !is_draft(key) {
            found = bunko_sched::bench_file::BenchFile::new(&self.storage())
                .load()
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .map(|mut b| {
                    sanitize_historical_bench(&mut b);
                    b
                });
        }
        let Some(mut data) = found else {
            return json!({"state": "idle", "generation": key, "key": key, "queue": self.queue_value()});
        };
        data.insert("position".into(), Value::Null);
        data.insert("queue".into(), self.queue_value());
        Value::Object(data)
    }

    /// `cancel(key, processor)`: a queued run leaves at once; the running one is told
    /// to stop and settles as cancelled (nothing it says afterwards is read).
    pub fn bench_cancel(&mut self, key: &str, machine: &str) -> Result<Value, (u16, Value)> {
        let machine = if machine.is_empty() {
            LOCAL.to_string()
        } else {
            machine.to_string()
        };
        if self.bench_cancel_parked(key, &machine) {
            return Ok(self.bench_get(key, &machine));
        }
        let Some(pos) = self
            .bench
            .lines
            .get(&machine)
            .and_then(|l| l.iter().position(|r| r.key == key))
        else {
            return Err(bench_error(
                400,
                "there is no benchmark of this generation queued or running to cancel",
            ));
        };
        if pos == 0 && self.bench.lines[&machine][0].sent {
            let bid = self.bench.lines[&machine][0].bid.clone();
            if let Some(m) = self.machine_by_name(&machine) {
                m.send(Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
        }
        self.bench_finish(&machine, pos, "cancelled", None);
        Ok(self.bench_get(key, &machine))
    }

    /// Cancel a run parked for its machine's return (true when there was one): it
    /// leaves at once, as a queued run does, and its sample goes with it.
    fn bench_cancel_parked(&mut self, key: &str, machine: &str) -> bool {
        let Some(parked) = self.bench.parked.get_mut(machine) else {
            return false;
        };
        let Some(pos) = parked.runs.iter().position(|r| r.key == key) else {
            return false;
        };
        let Some(mut run) = parked.runs.remove(pos) else {
            return false;
        };
        if parked.runs.is_empty() {
            self.bench.parked.remove(machine);
        }
        // unmounted: the benchmark sample lives in the `.processing` spool.
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::remove_file(self.sample_path(&run.bid));
        run.data.insert("state".into(), json!("cancelled"));
        run.data.insert("phase".into(), json!("cancelled"));
        run.data.insert("finished_at".into(), json!(self.now_iso()));
        run.data.insert("progress".into(), Value::Null);
        run.data.insert("waiting_for_queue".into(), json!(false));
        self.bench
            .recent
            .insert((run.key, machine.to_string()), run.data);
        self.bump_page();
        true
    }

    /// `paused_for_benchmark()`: the head of the global line.
    pub fn paused_for_benchmark(&self) -> Option<Value> {
        let (key, machine) = self.bench.order.first()?;
        Some(json!({
            "key": key,
            "generation": self.bench_display_name(key),
            "queued": self.bench.order.len() - 1,
            "processor": machine,
        }))
    }

    /// `configuring()`: `{machine: {key, generation, auto}}` for each line's head.
    pub fn configuring(&self) -> Map<String, Value> {
        let mut out = Map::new();
        for (machine, line) in &self.bench.lines {
            if let Some(run) = line.front() {
                out.insert(
                    machine.clone(),
                    json!({"key": run.key, "generation": self.bench_display_name(&run.key), "auto": run.autobench}),
                );
            }
        }
        out
    }

    // --- holds ----------------------------------------------------------------------------

    /// `hold_queue(machine)`: counted; nothing is killed, sessions drain.
    pub fn hold_queue(&mut self, machine: &str) {
        *self.holds.entry(machine.to_string()).or_insert(0) += 1;
        self.bump();
        self.bump_page();
    }

    /// `release_queue(machine)`.
    pub fn release_queue(&mut self, machine: &str) {
        if let Some(n) = self.holds.get_mut(machine) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.holds.remove(machine);
            }
        }
        self.bump();
        self.bump_page();
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
        self.maybe_start_scan();
    }

    /// `preempt_for_bench(machine)`: hold, and cancel everything running there now
    /// (visible to other machines at once). `[{generation, volume}]` pre-empted.
    pub fn preempt_for_bench(&mut self, machine: &str) -> Vec<Value> {
        self.hold_queue(machine);
        let mut jobs: Vec<(Job, String)> = self
            .claims
            .iter()
            .filter(|(_, c)| c.machine == machine && !c.settling)
            .map(|(j, c)| (j.clone(), c.row.name.clone()))
            .collect();
        jobs.sort_by(|a, b| (&a.0.rel, &a.0.gid).cmp(&(&b.0.rel, &b.0.gid)));
        for (job, _) in &jobs {
            self.cancelled.insert(job.clone());
            self.attempted.remove(job);
        }
        let sids: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.machine == machine)
            .map(|(k, _)| k.clone())
            .collect();
        for sid in sids {
            self.kill_session(&sid, None);
        }
        jobs.into_iter()
            .map(|(j, name)| json!({"generation": name, "volume": j.volume()}))
            .collect()
    }

    // --- the line -------------------------------------------------------------------------

    fn sample_path(&self, bid: &str) -> PathBuf {
        self.storage()
            .join(".processing")
            .join(bench_sample_filename(bid))
    }

    /// The host a benchmark is about: this server's `{cpu, gpu, backend}`
    /// (`describe_host`), or the processor's registered host.
    fn bench_host(&self, machine: &str) -> Value {
        match self.machine_by_name(machine) {
            Some(m) if m.local => json!({
                // This server's own cores: physical, as 0.5.2 counted them.
                "cpu": cpu_label(&m.host.cpu, physical_cores()),
                "gpu": m.host.gpu.as_deref().filter(|g| !g.is_empty()),
                "backend": if m.host.backend.is_empty() { Value::Null } else { json!(m.host.backend) },
            }),
            Some(m) => m.host_value.clone(),
            None => json!({}),
        }
    }

    fn head_mut(&mut self, machine: &str) -> Option<&mut BenchRun> {
        self.bench
            .lines
            .get_mut(machine)
            .and_then(|l| l.front_mut())
    }

    /// Start the head of a machine's line: hold the machine (once per line), then pack
    /// the sample on a helper thread; [`Scheduler::bench_sample_built`] sends the op. A
    /// head whose sample is packed already (a line back from [`Parked`]) is sent at once.
    fn bench_advance(&mut self, machine: &str) {
        let Some(run) = self
            .bench
            .lines
            .get(machine)
            .and_then(|l| l.front())
            .cloned()
        else {
            if self.bench.holding.remove(machine).is_some() {
                self.release_queue(machine);
            }
            return;
        };
        // An update is waiting for a quiet moment: a benchmark waits with the rest of the
        // new OCR work (it would wake this server's OCR worker under the update's switch)
        // and starts when the hold ends ([`Scheduler::bench_after_update_drain`]).
        if self.update_drain && !run.sent && !run.building {
            return;
        }
        // Held before anything else: a line back from parking may have its head's sample
        // still being packed.
        if !self.bench.holding.contains_key(machine) {
            let preempted = self.preempt_for_bench(machine);
            self.bench
                .holding
                .insert(machine.to_string(), preempted.clone());
            if let Some(head) = self.head_mut(machine) {
                head.data
                    .insert("preempted".into(), Value::Array(preempted));
            }
        }
        if run.sent || run.building {
            return;
        }
        let host = self.bench_host(machine);
        let packed = run
            .built
            .filter(|_| bunko_store::fs::is_file(self.sample_path(&run.bid)));
        let mono = self.mono();
        if let Some(head) = self.head_mut(machine) {
            head.building = packed.is_none();
            head.set_phase(
                if packed.is_none() {
                    "sampling"
                } else {
                    "loading"
                },
                mono,
            );
            head.data.insert("state".into(), json!("running"));
            head.data.insert("waiting_for_queue".into(), json!(false));
            head.data.insert("host".into(), host);
        }
        self.bump_page();
        if let Some((pages, volumes)) = packed {
            self.bench_send(machine, &run.bid, pages, volumes);
            return;
        }
        let library = self.library();
        let out = self.sample_path(&run.bid);
        let (bid, pages, machine) = (run.bid.clone(), run.pages, machine.to_string());
        // unmounted: the benchmark sample lives in the `.processing` spool.
        #[allow(clippy::disallowed_methods)]
        self.run_background(Box::new(move || {
            if let Some(dir) = out.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let result = build_sample(&library, &out, pages);
            if result.is_err() {
                let _ = std::fs::remove_file(&out);
            }
            Msg::BenchSample {
                machine,
                bid,
                result,
            }
        }));
    }

    /// The sample of a line's head is packed: hand the benchmark to its machine.
    pub fn bench_sample_built(
        &mut self,
        machine: &str,
        bid: &str,
        result: Result<(i64, i64), String>,
    ) {
        let is_head = self
            .bench
            .lines
            .get(machine)
            .and_then(|l| l.front())
            .is_some_and(|r| r.bid == bid && r.building);
        if !is_head {
            if self.parked_sample_built(machine, bid, &result) {
                return;
            }
            // Cancelled (or the machine left) while it was being packed.
            // unmounted: the benchmark sample lives in the `.processing` spool.
            #[allow(clippy::disallowed_methods)]
            let _ = std::fs::remove_file(self.sample_path(bid));
            return;
        }
        if let Some(head) = self.head_mut(machine) {
            head.building = false;
        }
        let (pages, volumes) = match result {
            Ok(b) => b,
            Err(e) => {
                self.bench_finish(machine, 0, "failed", Some(e));
                return;
            }
        };
        if let Some(head) = self.head_mut(machine) {
            head.built = Some((pages, volumes));
        }
        self.bench_send(machine, bid, pages, volumes);
    }

    /// The update's hold of new work ended: the benchmarks it kept waiting start.
    pub(super) fn bench_after_update_drain(&mut self) {
        let machines: Vec<String> = self.bench.lines.keys().cloned().collect();
        for machine in machines {
            self.bench_advance(&machine);
        }
    }

    /// Hand the line's head, its sample packed, to its machine.
    fn bench_send(&mut self, machine: &str, bid: &str, pages: i64, volumes: i64) {
        if self.update_drain {
            // Packed while an update began to hold new work: sent when the hold ends.
            if let Some(head) = self.head_mut(machine) {
                head.built = Some((pages, volumes));
            }
            return;
        }
        let Some(target) = self
            .machine_by_name(machine)
            .map(|m| (m.pid.clone(), m.local, m.supports(CAP_BENCH_MODES)))
        else {
            self.bench_finish(
                machine,
                0,
                "failed",
                Some(format!("{machine} is no longer connected")),
            );
            return;
        };
        let Some((row, precision_only, autobench, mode, background_confirm, draft)) =
            self.head_mut(machine).map(|r| {
                (
                    r.row.clone(),
                    r.precision_only,
                    r.autobench,
                    r.mode,
                    r.background_confirm,
                    r.draft,
                )
            })
        else {
            return;
        };
        if mode == BenchMode::Quick && !target.2 {
            self.bench_finish(
                machine,
                0,
                "failed",
                Some(format!("{machine} does not support quick benchmarks")),
            );
            return;
        }
        let sample = if target.1 {
            self.sample_path(bid).to_string_lossy().into_owned()
        } else {
            format!(
                "{}/{}/bench/{}/sample",
                bunko_proto::PROCESSOR_ROOT,
                target.0,
                bid
            )
        };
        let mut spec = bench_spec(&row);
        if mode == BenchMode::Quick && !draft {
            let (pick, why) = self.machine_pick(machine, &row);
            spec.precision_pick = pick;
            spec.precision_why = why;
        }
        let budget_seconds = match mode {
            BenchMode::Quick => Some(BENCH_QUICK_BUDGET_SECONDS),
            // Legacy first-use autobench (no CAP_BENCH_MODES) keeps its bounded budget;
            // full searches (manual and idle-time background confirmation) run with the
            // full processor budget so they finish completely.
            BenchMode::Full if autobench && !background_confirm && !target.2 => {
                Some(bunko_sched::bench::BENCH_FIRST_RUN_BUDGET_SECONDS)
            }
            BenchMode::Full => None,
        };
        let op = Op::Bench(BenchOp {
            bid: bid.to_string(),
            spec,
            sample,
            pages: pages as u32,
            precision_only,
            budget_seconds,
            mode: target.2.then_some(mode),
        });
        let sent = self.machines.get(&target.0).is_some_and(|m| m.send(op));
        let mono = self.mono();
        if let Some(head) = self.head_mut(machine) {
            head.sent = sent;
            head.started_mono = Some(mono);
            head.set_phase("loading", mono);
            head.data
                .insert("sample".into(), json!({"pages": pages, "volumes": volumes}));
        }
        self.bump_page();
        if !sent {
            self.bench_finish(
                machine,
                0,
                "failed",
                Some(format!("{machine} is no longer connected")),
            );
        }
    }

    /// `_finish`: settle the run at `pos` of a machine's line — persist it (if it is
    /// verified complete and one to keep) BEFORE the state is visible, then the next run
    /// of the line.
    fn bench_finish(&mut self, machine: &str, pos: usize, state: &str, error: Option<String>) {
        self.bench_finish_inner(machine, pos, state, error, false);
    }

    fn bench_finish_inner(
        &mut self,
        machine: &str,
        pos: usize,
        state: &str,
        error: Option<String>,
        yielded: bool,
    ) {
        let Some(mut run) = self
            .bench
            .lines
            .get_mut(machine)
            .and_then(|l| l.remove(pos))
        else {
            return;
        };
        if let Some(i) = self
            .bench
            .order
            .iter()
            .position(|(k, m)| *k == run.key && m == machine)
        {
            self.bench.order.remove(i);
        }
        if !run.building {
            // unmounted: the benchmark sample lives in the `.processing` spool.
            #[allow(clippy::disallowed_methods)]
            let _ = std::fs::remove_file(self.sample_path(&run.bid));
        }
        let finished_at = self.now_iso();
        run.data.insert("state".into(), json!(state));
        run.data.insert("phase".into(), json!(state));
        run.data.insert("finished_at".into(), json!(finished_at));
        run.data.insert("progress".into(), Value::Null);
        run.data.insert("waiting_for_queue".into(), json!(false));
        if let Some(e) = error {
            run.data.insert("error".into(), json!(e));
        } else if state == "cancelled" {
            run.data.insert("error".into(), Value::Null);
        }
        if state != "done" {
            run.data.insert("can_apply".into(), json!(false));
        }
        let stored_in_previews = if state == "done" && !run.draft && run.verified_complete {
            self.bench_store(&run);
            // Authoritative full result replaces any pending preview / confirmation.
            let pkey = profile_key(machine);
            self.autobench.clear_confirm_for(pkey, &run.row.id);
            self.bench
                .previews
                .remove(&(run.key.clone(), machine.to_string()));
            false
        } else if state == "done"
            && run.mode == BenchMode::Quick
            && run.data.get("outcome").and_then(Value::as_str) == Some("estimate")
            && let Some(ck) = &run.confirm_key
        {
            // Keep valid Quick estimates ONLY in `previews` (never in unrestricted `recent`)
            // so TTL expiry and hardware/config provenance are always enforced.
            self.bench.previews.insert(
                (run.key.clone(), machine.to_string()),
                PreviewEntry {
                    key: ck.clone(),
                    data: run.data.clone(),
                    expires_mono: self.mono() + BENCH_PREVIEW_TTL_SECONDS,
                },
            );
            self.bench
                .recent
                .shift_remove(&(run.key.clone(), machine.to_string()));
            true
        } else {
            false
        };
        // When a background confirmation yields to arriving OCR work, or when a Quick
        // estimate was placed in `previews`, do not overwrite `recent`.
        if !(yielded && run.background_confirm) && !stored_in_previews {
            self.bench
                .recent
                .insert((run.key.clone(), machine.to_string()), run.data.clone());
        }
        let drafts: Vec<(String, String)> = self
            .bench
            .recent
            .keys()
            .filter(|(k, _)| is_draft(k))
            .cloned()
            .collect();
        for stale in drafts
            .iter()
            .take(drafts.len().saturating_sub(MAX_DRAFT_RESULTS))
        {
            self.bench.recent.shift_remove(stale);
        }
        let error_suffix = run
            .data
            .get("error")
            .and_then(Value::as_str)
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        let on = if machine == LOCAL {
            String::new()
        } else {
            format!(" on {machine}")
        };
        if yielded && run.background_confirm {
            self.log(format!(
                "Yielding background benchmark of {}{on} to arriving OCR work",
                self.bench_display_name(&run.key)
            ));
        } else {
            self.log(format!(
                "Benchmark of {}{on}: {state}{error_suffix}",
                self.bench_display_name(&run.key)
            ));
        }
        if run.autobench || run.background_confirm {
            self.autobench_settled(machine, &run, state, yielded);
        }
        self.bump_page();
        if pos == 0 {
            self.bench_advance(machine);
        }
    }

    /// Persist a finished result: `.ocr-bench.json` (this server, not precision-only)
    /// and the machine's profile, every benchmark of a saved row on any machine. One run
    /// by hand on this server counts too: it measured this machine, so the scheduler's
    /// "benchmark before it runs there" must not measure it all over again. Only an
    /// autobench writes pools ([`Self::persist_profile`]).
    fn bench_store(&mut self, run: &BenchRun) {
        let local = run.machine == LOCAL;
        if local && !run.precision_only {
            let ids: Vec<String> = self.settings.rows.iter().map(|r| r.id.clone()).collect();
            if let Err(e) = bunko_sched::bench_file::BenchFile::new(&self.storage()).save(
                &run.key,
                run.data.clone(),
                &ids,
            ) {
                tracing::warn!("Could not persist the OCR benchmark result: {e}");
            }
        }
        self.persist_profile(run);
    }

    /// `_persist_remote`: the bench summary into that machine's profile, and — for an
    /// autobench that changed something — `best` as its pools (only where it has none).
    fn persist_profile(&mut self, run: &BenchRun) {
        let best = run
            .data
            .get("best")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let get = |m: &Map<String, Value>, k: &str| m.get(k).cloned().unwrap_or(Value::Null);
        let mut bench = Map::new();
        bench.insert("pages_per_second".into(), get(&best, "pages_per_second"));
        bench.insert("window_seconds".into(), get(&best, "window_seconds"));
        bench.insert("gpu_busy_pct".into(), get(&best, "gpu_busy_pct"));
        bench.insert("cpu_busy_pct".into(), get(&best, "cpu_busy_pct"));
        bench.insert("startup_seconds".into(), get(&run.data, "startup_seconds"));
        bench.insert(
            "host".into(),
            run.data
                .get("host")
                .filter(|h| h.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        bench.insert(
            "at".into(),
            run.data
                .get("finished_at")
                .filter(|v| v.is_string())
                .cloned()
                .unwrap_or_else(|| json!(self.now_iso())),
        );
        let truthy = |k: &str| {
            run.data
                .get(k)
                .filter(|v| bunko_sched::py::truthy(Some(v)))
                .cloned()
        };
        if let Some(p) = truthy("precision") {
            bench.insert("precision".into(), p);
        }
        if let Some(m) = truthy("precision_mode") {
            bench.insert("precision_mode".into(), m);
        }
        if let Some(t) = truthy("precision_trials") {
            bench.insert("precision_trials".into(), t);
            bench.insert(
                "precision_why".into(),
                json!(
                    run.data
                        .get("precision_why")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            );
        }
        let recipe = run.row.output_affecting();
        self.profiles
            .set_bench(profile_key(&run.machine), &run.key, &bench, Some(&recipe));
        if run.autobench && !run.precision_only && best.get("same_as_spec") != Some(&json!(true)) {
            let mut pools = Map::new();
            for t in crate::ocr::profiles::POOL_TABLES {
                pools.insert(
                    t.into(),
                    best.get(t)
                        .filter(|v| v.is_object())
                        .cloned()
                        .unwrap_or(json!({})),
                );
            }
            self.profiles.set_pools(
                profile_key(&run.machine),
                &run.key,
                &pools,
                Some(&recipe),
                true,
                true,
            );
        }
    }

    /// `_estimates`: `200 / pages_per_second` and nothing else; the pages still owed.
    fn bench_estimates(&self, row: &Generation, pps: Option<f64>) -> Value {
        let remaining = self.remaining_pages(row);
        let (volume, left) = match pps.filter(|p| *p > 0.0) {
            Some(p) => (
                Some(bunko_sched::py::round_int(BENCH_VOLUME_PAGES / p)),
                remaining.map(|r| bunko_sched::py::round_int(r as f64 / p)),
            ),
            None => (None, None),
        };
        json!({"volume_200_pages_seconds": volume, "remaining_pages": remaining, "remaining_seconds": left})
    }

    /// `_remaining_pages_for`: pages still owing this row a sidecar, from what the
    /// queue already knows (no archive is opened); None when nothing is known.
    fn remaining_pages(&self, row: &Generation) -> Option<i64> {
        let mut total = 0i64;
        let mut known = false;
        for vol in self.owed.volumes.values() {
            if !vol.rows.iter().any(|g| **g == *row.id) {
                continue;
            }
            if let Some(p) = vol.pages {
                known = true;
                total += p;
            }
        }
        known.then_some(total)
    }

    /// The `bench_*` events (and `fatal`/`exit` of a `bench-…` id): `_read_composed`.
    pub fn bench_event(&mut self, pid: &str, event: Event) {
        let Some(machine) = self.machines.get(pid).map(|m| m.name.clone()) else {
            return;
        };
        let bid = match &event {
            Event::BenchReady { bid, .. }
            | Event::BenchProgress { bid, .. }
            | Event::BenchTrial { bid, .. }
            | Event::BenchDone { bid, .. } => bid.clone(),
            other => other.sid().unwrap_or_default().to_string(),
        };
        let Some(pos) = self
            .bench
            .lines
            .get(&machine)
            .and_then(|l| l.iter().position(|r| r.bid == bid && r.sent))
        else {
            return;
        };
        if let Event::BenchDone { detail, .. } = &event {
            let (done, verified_complete) = self.complete_done(&machine, pos, detail);
            if let Some(run) = self
                .bench
                .lines
                .get_mut(&machine)
                .and_then(|l| l.get_mut(pos))
            {
                run.verified_complete = verified_complete;
                run.data.extend(done);
            }
            self.bench_finish(&machine, pos, "done", None);
            return;
        }
        let mut finish: Option<(&str, Option<String>)> = None;
        let now = self.mono();
        {
            let Some(run) = self
                .bench
                .lines
                .get_mut(&machine)
                .and_then(|l| l.get_mut(pos))
            else {
                return;
            };
            match event {
                Event::BenchReady { detail, .. } => {
                    bench_ready(run, &detail);
                    run.set_phase("measuring", now);
                }
                Event::BenchProgress { detail, .. } => {
                    if let Some(phase @ ("loading" | "measuring")) =
                        detail.get("phase").and_then(Value::as_str)
                    {
                        run.set_phase(phase, now);
                    }
                    if detail.contains_key("pages_done") {
                        bench_progress(run, &detail);
                    }
                    run.progress_mono = now;
                }
                Event::BenchTrial { detail, .. } => {
                    run.progress_mono = now;
                    // A trial carries the busy percentages sampled on the machine that
                    // ran it (the processor samples them, local or remote).
                    if let Some(Value::Array(trials)) = run.data.get_mut("trials") {
                        trials.push(Value::Object(detail));
                    }
                }
                Event::Fatal { error, .. } | Event::SpawnFailed { error, .. } => {
                    run.fatal = Some(if error.is_empty() {
                        "the runner reported a fatal error".into()
                    } else {
                        error
                    });
                }
                Event::Exit { returncode, .. } => {
                    let code = returncode
                        .filter(|c| *c != 0)
                        .map(|c| format!(" with status {c}"))
                        .unwrap_or_default();
                    let detail = match &run.fatal {
                        Some(f) => format!(": {f}"),
                        None => " before it produced a result".into(),
                    };
                    finish = Some((
                        "failed",
                        Some(format!(
                            "the {} benchmark ended{code}{detail}",
                            run.row.name
                        )),
                    ));
                }
                _ => {}
            }
        }
        self.bump_page();
        if let Some((state, error)) = finish {
            self.bench_finish(&machine, pos, state, error);
        }
    }

    /// `bench_done`, validated and completed BEFORE any persistence or Apply eligibility:
    /// checks machine, bid, live row & snapshot, `spec_echo`, precision capabilities,
    /// referenced trials, and per-phase coverage. Returns `(fields, verified_complete)`.
    fn complete_done(
        &self,
        machine: &str,
        pos: usize,
        event: &Map<String, Value>,
    ) -> (Map<String, Value>, bool) {
        let Some(run) = self.bench.lines.get(machine).and_then(|l| l.get(pos)) else {
            return (Map::new(), false);
        };
        let mut out = Map::new();
        out.insert("progress".into(), Value::Null);
        out.insert("mode".into(), json!(run.mode.as_str()));
        out.insert("can_apply".into(), json!(false));
        out.insert("best".into(), Value::Null);
        out.insert("estimate".into(), Value::Null);
        out.insert("partial".into(), Value::Null);
        out.insert(
            "peak_rss_mb".into(),
            event.get("peak_rss_mb").cloned().unwrap_or(Value::Null),
        );
        out.insert(
            "peak_vram_mb".into(),
            event.get("peak_vram_mb").cloned().unwrap_or(Value::Null),
        );
        let baseline = event
            .get("baseline")
            .and_then(Value::as_object)
            .filter(|b| !b.is_empty())
            .cloned();
        out.insert(
            "baseline".into(),
            baseline.map_or(Value::Null, Value::Object),
        );
        let cov = whitelist_coverage(event.get("coverage"));
        out.insert(
            "coverage".into(),
            cov.clone().map_or(Value::Null, Value::Object),
        );

        let reject = |mut out: Map<String, Value>, reason: &str, partial: Value| {
            out.insert("outcome".into(), json!("incomplete"));
            out.insert("reason".into(), json!(reason));
            out.insert("best".into(), Value::Null);
            out.insert("estimate".into(), Value::Null);
            out.insert("partial".into(), partial);
            out.insert("can_apply".into(), json!(false));
            out.insert("estimates".into(), Value::Null);
            (out, false)
        };

        // 1. Machine must still be connected and capable of running this row.
        let Some(mach) = self.machine_by_name(machine).filter(|m| m.connected()) else {
            return reject(out, "machine_disconnected", Value::Null);
        };
        let supports_modes = mach.supports(CAP_BENCH_MODES);
        let stage_device: Map<String, Value> = run
            .row
            .pools
            .stage_device
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        if catalog_can_run(&mach.catalog, &run.row, &stage_device).is_some() {
            return reject(out, "capability_mismatch", Value::Null);
        }

        // 2. Check mode and spec_echo: required on CAP_BENCH_MODES machines, checked whenever supplied.
        let reported_mode = event.get("mode").and_then(Value::as_str);
        if supports_modes {
            if reported_mode != Some(run.mode.as_str()) {
                return reject(out, "mode_mismatch", Value::Null);
            }
        } else if let Some(m) = reported_mode
            && m != run.mode.as_str()
        {
            return reject(out, "mode_mismatch", Value::Null);
        }
        let expected_prec_norm =
            policy::normalize_mode(Some(&run.row.precision)).unwrap_or(policy::DEFAULT_MODE);
        let spec_echo_obj = event.get("spec_echo").and_then(Value::as_object);
        if supports_modes && spec_echo_obj.is_none() {
            return reject(out, "missing_spec_echo", Value::Null);
        }
        if let Some(echo) = spec_echo_obj {
            let engine_ok =
                echo.get("engine").and_then(Value::as_str) == Some(run.row.engine.as_str());
            let det_ok = echo.contains_key("detector")
                && echo.get("detector").and_then(Value::as_str) == run.row.detector.as_deref();
            let pb_ok = echo.get("patch_budget").and_then(int_of).map(|n| n as u32)
                == Some(run.row.patch_budget);
            let prec_val = echo.get("precision").and_then(Value::as_str);
            let prec_ok = prec_val == Some(run.row.precision.as_str())
                || prec_val == Some(expected_prec_norm);
            let po_ok =
                echo.get("precision_only").and_then(Value::as_bool) == Some(run.precision_only);
            let mode_ok = echo.get("mode").and_then(Value::as_str) == Some(run.mode.as_str());
            if !(engine_ok && det_ok && pb_ok && prec_ok && po_ok && mode_ok) {
                return reject(out, "spec_mismatch", Value::Null);
            }
        }

        // 3. For non-drafts, verify the live row and hardware did not change while running.
        if !run.draft {
            let Some(saved) = self.row(&run.row.id) else {
                return reject(out, "row_deleted", Value::Null);
            };
            if saved.output_affecting() != run.row.output_affecting()
                || saved.precision != run.row.precision
            {
                return reject(out, "row_changed", Value::Null);
            }
            if let Some((snap_row, snap_pools)) = &run.row_snapshot {
                let current_effective = self.row_spec(machine, saved).pools;
                if saved.output_affecting() != snap_row.output_affecting()
                    || saved.precision != snap_row.precision
                    || saved.pools != snap_row.pools
                    || current_effective != *snap_pools
                {
                    return reject(out, "row_changed", Value::Null);
                }
            }
            if let Some(ck) = &run.confirm_key
                && self.confirm_key(&mach.pid, saved).as_ref() != Some(ck)
            {
                return reject(out, "hardware_changed", Value::Null);
            }
        }

        let trials: Vec<Map<String, Value>> = run
            .data
            .get("trials")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).cloned().collect())
            .unwrap_or_default();

        // 4. Quick mode: never authoritative, never persisted, never actionable `best`.
        if run.mode == BenchMode::Quick {
            let reported = event.get("outcome").and_then(Value::as_str);
            if reported != Some("estimate") {
                let reason =
                    whitelist_reason(event.get("reason")).unwrap_or_else(|| "incomplete".into());
                return reject(out, &reason, whitelist_partial(event.get("partial")));
            }
            let Some(est) = event.get("estimate").and_then(Value::as_object) else {
                return reject(out, "invalid_estimate", Value::Null);
            };
            let pps = as_float(est.get("pages_per_second")).filter(|p| p.is_finite() && *p > 0.0);
            let win = as_float(est.get("window_seconds")).filter(|w| w.is_finite() && *w > 0.0);
            let pages = est
                .get("pages_measured")
                .or_else(|| est.get("pages"))
                .and_then(int_of)
                .filter(|p| *p >= 1);
            let winner = trials
                .iter()
                .find(|t| t.get("n").is_some() && t.get("n") == est.get("trial"));
            let (Some(pps), Some(win), Some(pages), Some(winner)) = (pps, win, pages, winner)
            else {
                return reject(out, "invalid_estimate", Value::Null);
            };
            if !trial_is_clean(winner) {
                return reject(out, "failed_emissions", Value::Null);
            }
            let short = est.get("short_window") == Some(&json!(true))
                || winner.get("short_window") == Some(&json!(true))
                || win < BENCH_SHORT_WINDOW_SECONDS;
            let mut clean = Map::new();
            clean.insert("trial".into(), winner.get("n").cloned().unwrap_or(json!(1)));
            clean.insert("pages_per_second".into(), bunko_sched::py::float_value(pps));
            clean.insert("window_seconds".into(), bunko_sched::py::float_value(win));
            clean.insert("pages_measured".into(), json!(pages));
            clean.insert("pages".into(), json!(pages));
            if let Some(passes) = est.get("passes").and_then(int_of).filter(|p| *p >= 1) {
                clean.insert("passes".into(), json!(passes));
            }
            clean.insert("short_window".into(), json!(short));
            for k in ["gpu_busy_pct", "cpu_busy_pct"] {
                if let Some(b) = as_float(est.get(k).or_else(|| winner.get(k)))
                    .filter(|x| x.is_finite() && *x >= 0.0)
                {
                    clean.insert(k.into(), bunko_sched::py::float_value(b));
                }
            }
            clean.insert(
                "stage_workers".into(),
                Value::Object(whitelist_numeric_table(
                    est.get("stage_workers")
                        .or_else(|| winner.get("stage_workers")),
                )),
            );
            clean.insert(
                "queue_capacity".into(),
                Value::Object(whitelist_numeric_table(est.get("queue_capacity"))),
            );
            clean.insert(
                "stage_device".into(),
                Value::Object(whitelist_string_table(
                    est.get("stage_device")
                        .or_else(|| winner.get("stage_device")),
                )),
            );
            if let Some(p) = est
                .get("precision")
                .or_else(|| event.get("precision"))
                .and_then(Value::as_str)
                .filter(|p| policy::is_format(p))
            {
                clean.insert("precision".into(), json!(p));
            }
            clean.insert("label".into(), json!("estimate"));
            out.insert("outcome".into(), json!("estimate"));
            out.insert(
                "reason".into(),
                json!(whitelist_reason(event.get("reason")).unwrap_or_else(|| "stable".into())),
            );
            out.insert("estimate".into(), Value::Object(clean));
            out.insert(
                "estimates".into(),
                self.bench_estimates(&run.row, Some(pps)),
            );
            return (out, false);
        }

        // 5. Legacy processor (no CAP_BENCH_MODES) without explicit outcome/coverage:
        // treat ambiguous legacy completions as unverified for automatic promotion and
        // never overwrite existing saved settings.
        let has_explicit_complete =
            event.get("outcome").and_then(Value::as_str) == Some("complete") && cov.is_some();
        if !supports_modes && !has_explicit_complete {
            let partial = whitelist_partial(event.get("best").or_else(|| event.get("partial")));
            out.insert("outcome".into(), json!("unverified"));
            out.insert("reason".into(), json!("legacy_unverified"));
            out.insert("best".into(), Value::Null);
            out.insert("partial".into(), partial);
            out.insert("can_apply".into(), json!(false));
            out.insert("estimates".into(), Value::Null);
            return (out, false);
        }

        // 6. Full mode with independent server-side coverage & trial verification.
        let reported_outcome = event.get("outcome").and_then(Value::as_str);
        if reported_outcome != Some("complete") {
            let reason =
                whitelist_reason(event.get("reason")).unwrap_or_else(|| "incomplete".into());
            return reject(
                out,
                &reason,
                whitelist_partial(event.get("partial").or_else(|| event.get("best"))),
            );
        }
        let Some(cov_map) = cov.as_ref() else {
            return reject(
                out,
                "missing_coverage",
                whitelist_partial(event.get("best")),
            );
        };

        // Independently derive required phases and candidates from the request, row, and catalog.
        let min_window = self.bench_min_window_seconds;
        let supported_formats = if run.row.precision_applies() {
            self.machine_formats(machine, &run.row)
        } else {
            None
        };
        let resolved_precision = run.row.precision_applies().then(|| {
            policy::resolve_mode(
                &run.row.engine,
                &run.row.precision,
                supported_formats.as_ref(),
                None,
                "",
            )
        });
        let req_precision: Vec<String> = match (&supported_formats, &resolved_precision) {
            (Some(_), Some(resolved))
                if policy::needs_bench(&run.row.precision, &resolved.usable) =>
            {
                resolved.usable.clone()
            }
            _ => Vec::new(),
        };
        let ready_devices = run
            .data
            .get("host")
            .and_then(|h| h.get("devices"))
            .and_then(Value::as_object);
        let has_cpu_dev = mach.catalog.devices.iter().any(|d| d.id == "cpu");
        let first_gpu_dev = mach
            .catalog
            .devices
            .iter()
            .find(|d| d.id.starts_with("gpu"))
            .map(|d| d.id.as_str());
        let engine_unpinned = run
            .row
            .pools
            .stage_device
            .get("engine")
            .is_none_or(|a| a.is_empty() || a == "auto");
        let placed_engine = ready_devices
            .and_then(|d| d.get("engine"))
            .and_then(Value::as_str)
            .or(first_gpu_dev);
        let req_engine: Vec<String> = if !run.precision_only
            && matches!(run.row.engine.as_str(), "charspot-small" | "nar-small")
            && engine_unpinned
            && has_cpu_dev
            && let Some(gpu) = placed_engine.filter(|d| d.starts_with("gpu"))
        {
            vec![gpu.to_string(), "cpu".to_string()]
        } else {
            Vec::new()
        };
        let detect_unpinned = run
            .row
            .pools
            .stage_device
            .get("detect")
            .is_none_or(|a| a.is_empty() || a == "auto");
        let placed_detect = ready_devices
            .and_then(|d| d.get("detect"))
            .and_then(Value::as_str);
        let req_detect: Vec<String> = if !run.precision_only
            && run.row.detector.as_deref() == Some("animetext-blocks")
            && detect_unpinned
            && has_cpu_dev
            && let Some(gpu) = placed_detect.filter(|d| d.starts_with("gpu"))
        {
            vec![gpu.to_string(), "cpu".to_string()]
        } else {
            Vec::new()
        };

        if !validate_full_coverage(
            cov_map,
            run.precision_only,
            min_window,
            &req_precision,
            &req_engine,
            &req_detect,
        ) {
            return reject(
                out,
                "incomplete_coverage",
                whitelist_partial(event.get("partial").or_else(|| event.get("best"))),
            );
        }

        // Every recorded trial must carry a unique positive trial number `n`.
        let mut seen_trial_ns = HashSet::with_capacity(trials.len());
        for t in &trials {
            let Some(n) = t.get("n").and_then(int_of).filter(|n| *n >= 1) else {
                return reject(
                    out,
                    "invalid_trial_number",
                    whitelist_partial(event.get("best")),
                );
            };
            if !seen_trial_ns.insert(n) {
                return reject(
                    out,
                    "duplicate_trial_number",
                    whitelist_partial(event.get("best")),
                );
            }
        }

        let Some(best_in) = event
            .get("best")
            .and_then(Value::as_object)
            .filter(|b| !b.is_empty())
        else {
            return reject(out, "missing_best", Value::Null);
        };
        let Some(pps) =
            as_float(best_in.get("pages_per_second")).filter(|p| p.is_finite() && *p > 0.0)
        else {
            return reject(out, "invalid_rate", whitelist_partial(event.get("best")));
        };
        let Some(best_trial_n) = best_in.get("trial").and_then(int_of).filter(|n| *n >= 1) else {
            return reject(
                out,
                "missing_winning_trial",
                whitelist_partial(event.get("best")),
            );
        };
        let Some(winner) = trials
            .iter()
            .find(|t| t.get("n").and_then(int_of) == Some(best_trial_n))
        else {
            return reject(
                out,
                "missing_winning_trial",
                whitelist_partial(event.get("best")),
            );
        };
        if !trial_is_clean(winner) {
            return reject(
                out,
                "unclean_winning_trial",
                whitelist_partial(event.get("best")),
            );
        }
        let short_window = best_in.get("short_window") == Some(&json!(true))
            || winner.get("short_window") == Some(&json!(true));
        if short_window || !trial_matches_full_window(winner, min_window) {
            return reject(out, "short_window", whitelist_partial(event.get("best")));
        }
        let Some(winner_pps) = as_float(winner.get("pages_per_second")) else {
            return reject(out, "invalid_rate", whitelist_partial(event.get("best")));
        };
        if !rate_matches(pps, winner_pps) {
            return reject(out, "winner_mismatch", whitelist_partial(event.get("best")));
        }
        if let Some(best_win) = best_in.get("window_seconds") {
            let Some(bw) = as_float(Some(best_win)) else {
                return reject(out, "winner_mismatch", whitelist_partial(event.get("best")));
            };
            let ww = as_float(winner.get("window_seconds")).unwrap_or(0.0);
            if bw < (min_window - 1e-3).max(0.0) || (bw - ww).abs() > 0.01 {
                return reject(out, "winner_mismatch", whitelist_partial(event.get("best")));
            }
        }
        if !best_tables_match_winner(best_in, winner) {
            return reject(out, "winner_mismatch", whitelist_partial(event.get("best")));
        }
        if run.precision_only && !trial_matches_pools(winner, &run.row.pools) {
            return reject(out, "pool_mismatch", whitelist_partial(event.get("best")));
        }
        if run.precision_only && !trial_matches_pools(best_in, &run.row.pools) {
            return reject(out, "pool_mismatch", whitelist_partial(event.get("best")));
        }

        // 7. Validate precision against current device capabilities and recorded trials.
        let ran = event
            .get("precision")
            .or_else(|| best_in.get("precision"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if run.row.precision_applies() {
            let resolved = resolved_precision.as_ref().expect("precision applies");
            if let Some(ref r) = ran {
                if !policy::is_format(r) {
                    return reject(
                        out,
                        "invalid_precision",
                        whitelist_partial(event.get("best")),
                    );
                }
                if supported_formats.is_some() && !resolved.usable.contains(r) {
                    return reject(
                        out,
                        "unsupported_precision",
                        whitelist_partial(event.get("best")),
                    );
                }
                let winner_engine_is_cpu = winner
                    .get("stage_device")
                    .and_then(|d| d.get("engine"))
                    .and_then(Value::as_str)
                    == Some("cpu")
                    || best_in
                        .get("stage_device")
                        .and_then(|d| d.get("engine"))
                        .and_then(Value::as_str)
                        == Some("cpu");
                if !winner_engine_is_cpu
                    && let Some(wp) = winner.get("precision").and_then(Value::as_str)
                    && wp != r.as_str()
                {
                    return reject(out, "winner_mismatch", whitelist_partial(event.get("best")));
                }
            }
            if !req_precision.is_empty() {
                let Some(ref chosen) = ran else {
                    return reject(
                        out,
                        "missing_precision_pick",
                        whitelist_partial(event.get("best")),
                    );
                };
                if let Some(pm) = event.get("precision_mode").and_then(Value::as_str)
                    && pm != run.row.precision
                    && pm != expected_prec_norm
                {
                    return reject(
                        out,
                        "precision_mode_mismatch",
                        whitelist_partial(event.get("best")),
                    );
                }
                let Some(Value::Array(tried)) = event.get("precision_trials") else {
                    return reject(
                        out,
                        "missing_precision_trials",
                        whitelist_partial(event.get("best")),
                    );
                };
                let cov_prec = cov_map
                    .get("precision")
                    .and_then(Value::as_object)
                    .expect("validated precision coverage");
                let cov_completed: HashSet<&str> = cov_prec
                    .get("completed")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let cov_load_failed: HashSet<&str> = cov_prec
                    .get("load_failed")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if !cov_completed.contains(chosen.as_str()) {
                    return reject(
                        out,
                        "invalid_precision_trials",
                        whitelist_partial(event.get("best")),
                    );
                }
                let mut seen_formats: HashSet<&str> = HashSet::new();
                let mut chosen_count = 0usize;
                for entry in tried {
                    let Some(obj) = entry.as_object() else {
                        return reject(
                            out,
                            "invalid_precision_trials",
                            whitelist_partial(event.get("best")),
                        );
                    };
                    let Some(fmt) = obj.get("precision").and_then(Value::as_str) else {
                        return reject(
                            out,
                            "invalid_precision_trials",
                            whitelist_partial(event.get("best")),
                        );
                    };
                    if !resolved.usable.iter().any(|u| u == fmt) || !seen_formats.insert(fmt) {
                        return reject(
                            out,
                            "invalid_precision_trials",
                            whitelist_partial(event.get("best")),
                        );
                    }
                    let is_chosen = obj.get("chosen") == Some(&json!(true));
                    let Some(entry_pps) = as_float(obj.get("pages_per_second")) else {
                        return reject(
                            out,
                            "invalid_precision_trials",
                            whitelist_partial(event.get("best")),
                        );
                    };
                    if cov_load_failed.contains(fmt) {
                        if is_chosen || entry_pps != 0.0 {
                            return reject(
                                out,
                                "invalid_precision_trials",
                                whitelist_partial(event.get("best")),
                            );
                        }
                        continue;
                    }
                    if !cov_completed.contains(fmt) || !entry_pps.is_finite() || entry_pps <= 0.0 {
                        return reject(
                            out,
                            "invalid_precision_trials",
                            whitelist_partial(event.get("best")),
                        );
                    }
                    let matching_trial = trials.iter().find(|t| {
                        trial_matches_full_window(t, min_window)
                            && t.get("precision").and_then(Value::as_str) == Some(fmt)
                            && as_float(t.get("pages_per_second"))
                                .is_some_and(|tp| rate_matches(entry_pps, tp))
                            && (!run.precision_only || trial_matches_pools(t, &run.row.pools))
                    });
                    if matching_trial.is_none() {
                        return reject(
                            out,
                            "unbacked_precision_trial",
                            whitelist_partial(event.get("best")),
                        );
                    }
                    if is_chosen {
                        if fmt != chosen.as_str() {
                            return reject(
                                out,
                                "invalid_precision_trials",
                                whitelist_partial(event.get("best")),
                            );
                        }
                        chosen_count += 1;
                    }
                }
                if chosen_count != 1
                    || !req_precision
                        .iter()
                        .all(|req| seen_formats.contains(req.as_str()))
                {
                    return reject(
                        out,
                        "invalid_precision_trials",
                        whitelist_partial(event.get("best")),
                    );
                }
            }
        }

        // 8. Build verified `best` tables without inferring resets from unsearched keys.
        let mut best = best_in.clone();
        let pools = &run.row.pools;
        let searched_keys = verified_searched_keys(cov_map, &trials, best_in, min_window);
        if run.precision_only {
            best.insert(
                "stage_workers".into(),
                Value::Object(pools_to_json_table_u32(&pools.stage_workers)),
            );
            best.insert(
                "queue_capacity".into(),
                Value::Object(pools_to_json_table_u32(&pools.queue_capacity)),
            );
            best.insert(
                "stage_device".into(),
                Value::Object(pools_to_json_table_str(&pools.stage_device)),
            );
        } else {
            let workers = table_to_apply_verified(
                best.get("stage_workers"),
                &pools.stage_workers,
                winner.get("stage_workers"),
                &searched_keys,
            );
            best.insert("stage_workers".into(), Value::Object(workers));
            let placement = placement_to_apply(
                &pools.stage_device,
                run.data.get("host").and_then(|h| h.get("devices")),
                best.get("stage_device"),
            );
            best.insert("stage_device".into(), Value::Object(placement));
            // `queue_capacity` is not searched by width tuning; preserve pins rather than
            // turning omitted keys into `"auto"`.
            let no_keys = HashSet::new();
            let capacity = table_to_apply_verified(
                best.get("queue_capacity"),
                &pools.queue_capacity,
                winner.get("queue_capacity"),
                &no_keys,
            );
            best.insert("queue_capacity".into(), Value::Object(capacity));
        }
        for stale in [
            "precision",
            "precision_auto",
            "precision_ran",
            "card_family",
        ] {
            best.remove(stale);
        }
        if run.row.precision_applies()
            && let Some(ran) = ran.filter(|r| policy::is_format(r))
        {
            out.insert("precision".into(), json!(ran));
            if let Some(mode) = event
                .get("precision_mode")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
            {
                out.insert("precision_mode".into(), json!(mode));
            }
            if let Some(Value::Array(tried)) = event.get("precision_trials")
                && !tried.is_empty()
            {
                out.insert(
                    "precision_trials".into(),
                    Value::Array(tried.iter().filter(|t| t.is_object()).cloned().collect()),
                );
                out.insert(
                    "precision_why".into(),
                    json!(
                        event
                            .get("precision_why")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    ),
                );
            }
        }
        let same = if run.precision_only {
            true
        } else {
            same_as_spec(&run.row, &best)
        };
        best.insert("same_as_spec".into(), json!(same));
        for k in ["gpu_busy_pct", "cpu_busy_pct"] {
            best.entry(k)
                .or_insert_with(|| winner.get(k).cloned().unwrap_or(Value::Null));
        }
        out.insert("outcome".into(), json!("complete"));
        out.insert(
            "reason".into(),
            json!(whitelist_reason(event.get("reason")).unwrap_or_else(|| "complete".into())),
        );
        out.insert(
            "can_apply".into(),
            json!(!run.precision_only && !short_window),
        );
        out.insert("best".into(), Value::Object(best));
        out.insert(
            "estimates".into(),
            self.bench_estimates(&run.row, Some(pps)),
        );
        (out, true)
    }

    /// The look at running benchmarks: separate watchdogs for load/warm-up, quick
    /// measurement, no-emission stalls, and full runs, plus parked and preview expiry.
    pub fn bench_tick(&mut self) {
        let now = self.mono();
        let overdue: Vec<(String, &'static str)> = self
            .bench
            .lines
            .iter()
            .filter_map(|(m, l)| {
                let r = l.front()?;
                let started = r.started_mono?;
                let phase = r.data.get("phase").and_then(Value::as_str);
                let reason = if phase == Some("loading") {
                    (now - r.phase_mono > BENCH_LOAD_WARMUP_WATCHDOG_SECONDS).then_some(
                        "the benchmark timed out while loading and warming up the models",
                    )
                } else if phase == Some("measuring") {
                    if now - r.progress_mono > BENCH_NO_EMISSION_WATCHDOG_SECONDS {
                        Some("the benchmark stopped reporting progress and was stopped")
                    } else if r.mode == BenchMode::Quick
                        && now - r.phase_mono > BENCH_QUICK_WATCHDOG_SECONDS
                    {
                        Some("the quick benchmark ran past its time budget and was stopped")
                    } else if now - started > BENCH_BUDGET_SECONDS + BENCH_SLACK_SECONDS {
                        Some("the benchmark ran past its time budget and was stopped")
                    } else {
                        None
                    }
                } else if now - started > BENCH_BUDGET_SECONDS + BENCH_SLACK_SECONDS {
                    Some("the benchmark ran past its time budget and was stopped")
                } else {
                    None
                };
                reason.map(|why| (m.clone(), why))
            })
            .collect();
        for (machine, why) in overdue {
            if let Some(bid) = self
                .bench
                .lines
                .get(&machine)
                .and_then(|l| l.front())
                .map(|r| r.bid.clone())
                && let Some(m) = self.machine_by_name(&machine)
            {
                m.send(Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
            self.bench_finish(&machine, 0, "failed", Some(why.into()));
        }
        self.bench.previews.retain(|_, p| now <= p.expires_mono);
        let expired: Vec<String> = self
            .bench
            .parked
            .iter()
            .filter(|(_, p)| now > p.until)
            .map(|(m, _)| m.clone())
            .collect();
        for machine in expired {
            // A machine connected again but still paused (installing, paused by its
            // owner) did not go away: it never became available.
            let why = if self.machine_by_name(&machine).is_some() {
                format!(
                    "{machine} did not become available within {} minutes",
                    (BENCH_PARK_SECONDS / 60.0).round()
                )
            } else {
                format!("{machine} disconnected")
            };
            if let Some(parked) = self.bench.parked.remove(&machine) {
                for run in parked.runs {
                    self.bench_gone(&machine, run, why.clone());
                }
                self.bump_page();
            }
        }
    }

    /// Every parked run ends: the server stops, and no processor returns to this
    /// process. Their samples would otherwise outlive the restart in `.processing`,
    /// which nothing sweeps.
    pub fn bench_unpark_all(&mut self) {
        let machines: Vec<String> = self.bench.parked.keys().cloned().collect();
        for machine in machines {
            if let Some(parked) = self.bench.parked.remove(&machine) {
                for run in parked.runs {
                    self.bench_gone(&machine, run, "the server stopped".into());
                }
            }
        }
    }

    /// A machine left: its line ends. A remote processor's autobench runs are parked
    /// for its return under the same `identity` (`(host, catalog)`); every other run
    /// fails with `why`, and its autobench pair may be asked again.
    pub fn bench_machine_left(
        &mut self,
        machine: &str,
        identity: Option<(Value, Value)>,
        why: &str,
    ) {
        let Some(line) = self.bench.lines.remove(machine) else {
            return;
        };
        self.bench.order.retain(|(_, m)| m != machine);
        let mut parked = VecDeque::new();
        for mut run in line {
            if run.background_confirm {
                // Background idle confirmation is tracked in `confirm_due`; clean up
                // its sample and let it run when the machine returns and is idle.
                if !run.building {
                    #[allow(clippy::disallowed_methods)]
                    let _ = std::fs::remove_file(self.sample_path(&run.bid));
                }
                let key = (profile_key(machine).to_string(), run.row.id.clone());
                self.autobench.inflight.remove(&key);
                self.autobench.asked.remove(&key);
                continue;
            }
            if identity.is_some() && run.autobench {
                // The processor lost what it was running: the run starts over.
                run.sent = false;
                run.started_mono = None;
                run.fatal = None;
                for k in [
                    "progress",
                    "startup_seconds",
                    "baseline",
                    "best",
                    "outcome",
                    "reason",
                    "estimate",
                    "partial",
                    "coverage",
                ] {
                    run.data.insert(k.into(), Value::Null);
                }
                run.data.insert("can_apply".into(), json!(false));
                run.data.insert("trials".into(), json!([]));
                run.data.insert("state".into(), json!("queued"));
                let now = self.mono();
                run.set_phase("queued", now);
                run.data.insert("waiting_for_queue".into(), json!(true));
                let key = (profile_key(machine).to_string(), run.row.id.clone());
                self.autobench.inflight.remove(&key);
                self.autobench.asked.remove(&key);
                parked.push_back(run);
                continue;
            }
            self.bench_gone(machine, run, why.to_string());
        }
        if let Some(identity) = identity.filter(|_| !parked.is_empty()) {
            self.bench.parked.insert(
                machine.to_string(),
                Parked {
                    identity,
                    until: self.mono() + BENCH_PARK_SECONDS,
                    runs: parked,
                },
            );
        }
        if self.bench.holding.remove(machine).is_some() {
            self.release_queue(machine);
        }
        self.bump_page();
    }

    /// A run that ends without running: failed with `error`, its sample removed, its
    /// autobench pair free to be asked again.
    fn bench_gone(&mut self, machine: &str, mut run: BenchRun, error: String) {
        // unmounted: the benchmark sample lives in the `.processing` spool.
        #[allow(clippy::disallowed_methods)]
        let _ = std::fs::remove_file(self.sample_path(&run.bid));
        run.data.insert("state".into(), json!("failed"));
        run.data.insert("phase".into(), json!("failed"));
        run.data.insert("finished_at".into(), json!(self.now_iso()));
        run.data.insert("progress".into(), Value::Null);
        run.data.insert("waiting_for_queue".into(), json!(false));
        run.data.insert("error".into(), json!(error));
        if run.autobench {
            let key = (profile_key(machine).to_string(), run.row.id.clone());
            self.autobench.inflight.remove(&key);
            self.autobench.asked.remove(&key);
        }
        self.bench
            .recent
            .insert((run.key, machine.to_string()), run.data);
    }

    /// A sample packed for a parked run: kept for the machine's return (true), or, when
    /// it could not be packed, the run fails. False: no parked run waited for it.
    fn parked_sample_built(
        &mut self,
        machine: &str,
        bid: &str,
        result: &Result<(i64, i64), String>,
    ) -> bool {
        let Some(parked) = self.bench.parked.get_mut(machine) else {
            return false;
        };
        let Some(pos) = parked.runs.iter().position(|r| r.bid == bid && r.building) else {
            return false;
        };
        match result {
            Ok(built) => {
                let run = &mut parked.runs[pos];
                run.building = false;
                run.built = Some(*built);
            }
            Err(e) => {
                let Some(mut run) = parked.runs.remove(pos) else {
                    return false;
                };
                if parked.runs.is_empty() {
                    self.bench.parked.remove(machine);
                }
                run.building = false;
                self.bench_gone(machine, run, e.clone());
                self.bump_page();
            }
        }
        true
    }

    /// Machine `pid` is connected and takes work: a line it left when it dropped off
    /// carries on, its samples packed already, without asking for any benchmark again.
    /// A run only goes back to the line while it is still what the row needs there; a
    /// machine back with another host or catalog has every run given up, and the claims
    /// ask for what it needs now.
    pub fn bench_machine_back(&mut self, pid: &str) {
        let Some((name, identity, label)) = self
            .machines
            .get(pid)
            .filter(|m| m.connected() && m.pause.is_none())
            .map(|m| {
                (
                    m.name.clone(),
                    (m.host_value.clone(), m.catalog_value.clone()),
                    m.label(),
                )
            })
        else {
            return;
        };
        let Some(parked) = self.bench.parked.remove(&name) else {
            return;
        };
        let changed = parked.identity != identity;
        let mut back = 0;
        for run in parked.runs {
            let row = self.row(&run.row.id).cloned();
            let wanted = row.as_ref().and_then(|r| self.autobench_kind(pid, r));
            if wanted.is_none() && !changed {
                // Nothing to measure there now (measured meanwhile, or the row is gone).
                // unmounted: the benchmark sample lives in the `.processing` spool.
                #[allow(clippy::disallowed_methods)]
                let _ = std::fs::remove_file(self.sample_path(&run.bid));
                continue;
            }
            let kind = if run.mode == BenchMode::Quick {
                "quick"
            } else if run.precision_only {
                "precision"
            } else {
                "full"
            };
            let same = !changed
                && row.as_ref().is_some_and(|r| {
                    r.output_affecting() == run.row.output_affecting()
                        && r.precision == run.row.precision
                })
                && wanted == Some(kind);
            if !same {
                self.bench_gone(&name, run, format!("{name} disconnected"));
                continue;
            }
            let key = (profile_key(&name).to_string(), run.row.id.clone());
            self.autobench.asked.insert(key.clone());
            self.autobench.inflight.insert(key);
            self.bench.order.push((run.key.clone(), name.clone()));
            self.bench
                .lines
                .entry(name.clone())
                .or_default()
                .push_back(run);
            back += 1;
        }
        self.bump_page();
        if back > 0 {
            self.log(format!(
                "{label} is back: its {back} queued benchmark(s) carry on"
            ));
            self.bench_advance(&name);
        }
    }

    /// `_autobench_settled`: update autobench & confirmation state when a quick preview,
    /// legacy autobench, or idle-time background confirmation finishes.
    fn autobench_settled(&mut self, machine: &str, run: &BenchRun, state: &str, yielded: bool) {
        let key = (profile_key(machine).to_string(), run.row.id.clone());
        self.autobench.inflight.remove(&key);
        if run.background_confirm {
            self.autobench.asked.remove(&key);
            let now = self.mono();
            if state == "done" && run.verified_complete {
                // Already cleared by `bench_finish_inner`.
            } else if !yielded
                && let Some(ck) = &run.confirm_key
                && let Some(due) = self.autobench.confirm_due.get_mut(ck)
            {
                due.failures = due.failures.saturating_add(1);
                let exp = due.failures.saturating_sub(1).min(10) as i32;
                let delay = (BENCH_CONFIRM_BACKOFF_INITIAL_SECONDS * 2.0f64.powi(exp))
                    .min(BENCH_CONFIRM_BACKOFF_MAX_SECONDS);
                due.backoff_until = now + delay;
            }
        } else if run.mode == BenchMode::Quick {
            self.autobench.asked.remove(&key);
            let left = machine != LOCAL && self.machine_by_name(machine).is_none();
            if !left && let Some(ck) = &run.confirm_key {
                let now = self.mono();
                // Whether the quick preview produced a stable estimate, was sparse/incomplete,
                // failed fatally, timed out, or was cancelled: mark it previewed so claims
                // proceed on existing settings without looping, and schedule/retain full
                // confirmation at idle time (with bounded exponential backoff on non-done).
                self.autobench.previewed.insert(ck.clone());
                let kind = run.full_kind.unwrap_or(FullBenchKind::Full);
                let due = self
                    .autobench
                    .confirm_due
                    .entry(ck.clone())
                    .or_insert_with(|| ConfirmDue {
                        key: ck.clone(),
                        kind,
                        backoff_until: 0.0,
                        failures: 0,
                    });
                if state != "done" {
                    due.failures = due.failures.saturating_add(1);
                    let exp = due.failures.saturating_sub(1).min(10) as i32;
                    let delay = (BENCH_CONFIRM_BACKOFF_INITIAL_SECONDS * 2.0f64.powi(exp))
                        .min(BENCH_CONFIRM_BACKOFF_MAX_SECONDS);
                    due.backoff_until = now + delay;
                }
            }
        } else {
            // Legacy full / precision-only autobench (no CAP_BENCH_MODES).
            if state != "done" || !run.verified_complete {
                let left = machine != LOCAL && self.machine_by_name(machine).is_none();
                if left {
                    self.autobench.asked.remove(&key);
                } else {
                    self.autobench.failed.insert(key);
                }
            }
        }
        self.bump();
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
    }

    /// `_drain_autobench_requests`: fire what claims asked for.
    pub fn drain_autobench_requests(&mut self) {
        let wanted = std::mem::take(&mut self.autobench.wanted);
        for (profile, gid) in wanted {
            let machine = if profile == crate::ocr::profiles::LOCAL_PROFILE {
                LOCAL.to_string()
            } else {
                profile.clone()
            };
            let pid = self.machine_by_name(&machine).map(|m| m.pid.clone());
            let row = self.row(&gid).cloned();
            let (Some(pid), Some(row)) = (pid, row) else {
                self.autobench.inflight.remove(&(profile, gid));
                continue;
            };
            let Some(kind) = self.autobench_kind(&pid, &row) else {
                // Answered meanwhile (a pick landed, the row changed).
                self.autobench.inflight.remove(&(profile, gid));
                self.bump();
                for lane in &mut self.lanes {
                    lane.idle_at = None;
                }
                continue;
            };
            let full_kind = self.full_autobench_kind(&pid, &row);
            let mode = if kind == "quick" {
                BenchMode::Quick
            } else {
                BenchMode::Full
            };
            let precision_only = kind == "precision";
            let label = self
                .machines
                .get(&pid)
                .map(|m| m.label())
                .unwrap_or_default();
            self.log(if mode == BenchMode::Quick {
                format!(
                    "Running quick benchmark estimate for {} on {label} before it runs there",
                    row.name
                )
            } else if precision_only {
                format!(
                    "Benchmarking {}'s precision ({}) on {label} before it runs there; its pools stay as set",
                    row.name, row.precision
                )
            } else {
                format!("Benchmarking {} on {label} before it runs there", row.name)
            });
            // Quick preview and precision-only runs measure the machine's pools as it
            // currently runs them; a whole search starts from the row.
            let spec = (mode == BenchMode::Quick || precision_only).then(|| {
                let run = self.row_spec(&machine, &row);
                let mut v = row.to_value();
                if let Value::Object(m) = &mut v {
                    m.insert(
                        "pools".into(),
                        json!({
                            "stage_workers": run.pools.stage_workers,
                            "queue_capacity": run.pools.queue_capacity,
                            "stage_device": run.pools.stage_device,
                        }),
                    );
                }
                v
            });
            let req = BenchRequest {
                key: gid.clone(),
                spec,
                pages: None,
                processor: machine.clone(),
                autobench: true,
                precision_only,
                mode,
                background_confirm: false,
                full_kind,
            };
            if let Err((_, body)) = self.bench_enqueue(req) {
                self.log(format!(
                    "Could not benchmark {} on {label}: {}",
                    row.name,
                    body["error"].as_str().unwrap_or_default()
                ));
                let key = (profile_key(&machine).to_string(), gid.clone());
                self.autobench.inflight.remove(&key);
                let left = machine != LOCAL && self.machine_by_name(&machine).is_none();
                if left {
                    self.autobench.asked.remove(&key);
                } else {
                    self.autobench.failed.insert(key);
                }
                self.bump();
                for lane in &mut self.lanes {
                    lane.idle_at = None;
                }
            }
        }
    }

    /// True when at least one benchmark is actually in flight (running on a processor or
    /// actively packing its sample on a helper thread). An unsent, non-building run waiting
    /// on an update drain is NOT active and must not deadlock the updater.
    pub(super) fn has_active_benchmark(&self) -> bool {
        self.bench
            .lines
            .values()
            .flatten()
            .any(|r| r.sent || r.building)
    }

    /// Reconstruct owed idle-time confirmations for a connected machine from persisted
    /// profiles: if a row already ran volumes on this machine (non-empty `runs`) after a
    /// quick preview before restart, yet still lacks a current full benchmark, restore
    /// both `previewed` and `confirm_due`.
    pub(super) fn reconstruct_confirm_due(&mut self, pid: &str) {
        if !self.settings.autobench {
            return;
        }
        let Some((name, supports_modes)) = self
            .machines
            .get(pid)
            .filter(|m| m.connected())
            .map(|m| (m.name.clone(), m.supports(CAP_BENCH_MODES)))
        else {
            return;
        };
        if !supports_modes {
            return;
        }
        let rows = self.settings.rows.clone();
        for row in &rows {
            if !row.runnable() || self.refusal(pid, row).is_some() {
                continue;
            }
            let Some(kind) = self.full_autobench_kind(pid, row) else {
                continue;
            };
            let has_runs = self
                .machine_profile(&name, row)
                .is_some_and(|p| !p.runs.is_empty());
            if !has_runs {
                continue;
            }
            let Some(ck) = self.confirm_key(pid, row) else {
                continue;
            };
            self.autobench.previewed.insert(ck.clone());
            self.autobench
                .confirm_due
                .entry(ck.clone())
                .or_insert_with(|| ConfirmDue {
                    key: ck,
                    kind,
                    backoff_until: 0.0,
                    failures: 0,
                });
        }
    }

    /// Reconstruct owed idle-time confirmations across every connected machine.
    pub(super) fn reconstruct_all_confirm_due(&mut self) {
        let pids: Vec<String> = self
            .machines
            .values()
            .filter(|m| m.connected())
            .map(|m| m.pid.clone())
            .collect();
        for pid in pids {
            self.reconstruct_confirm_due(&pid);
        }
    }

    /// True if machine `pid` has any runnable owed job waiting that it can actually claim
    /// right now (sharing candidate ordering, `by_volume` ownership, page-format support,
    /// and memoized per-row refusal/backoff checks with claim selection).
    pub(super) fn machine_has_runnable_work(&mut self, pid: &str) -> bool {
        let Some((mname, local, installing)) = self
            .machines
            .get(pid)
            .filter(|m| m.connected())
            .map(|m| (m.name.clone(), m.local, m.installing()))
        else {
            return false;
        };
        if local && !self.settings.local_processing {
            return false;
        }
        if self.machine_paused(pid) || installing || self.breaker_open(pid) {
            return false;
        }
        let unavailable: HashSet<Job> = self
            .claims
            .keys()
            .cloned()
            .chain(self.attempted.iter().cloned())
            .collect();
        let mut proposed = self.candidates(&unavailable, true);
        if self.upgrade_hold().is_some() {
            proposed.retain(|j| !self.replaces_in_place(j));
        }
        if proposed.is_empty() {
            return false;
        }
        let jobs_for_machine: Vec<Job> = if self.settings.by_volume {
            let my_lanes: Vec<super::Lane> = self
                .lanes
                .iter()
                .filter(|l| l.pid == pid)
                .cloned()
                .collect();
            if my_lanes.is_empty() {
                return false;
            }
            let mut open_jobs = Vec::new();
            let mut seen = HashSet::new();
            for lane in &my_lanes {
                let (mine, open) = self.volume_turns(lane, proposed.clone());
                for job in mine.into_iter().chain(open) {
                    if seen.insert(job.clone()) {
                        open_jobs.push(job);
                    }
                }
            }
            open_jobs
        } else {
            proposed
        };
        if jobs_for_machine.is_empty() {
            return false;
        }
        let now = self.now();
        let mut row_allowed: HashMap<String, bool> = HashMap::new();
        for job in &jobs_for_machine {
            let gid = job.gid.as_ref();
            let ok = match row_allowed.get(gid) {
                Some(&v) => v,
                None => {
                    let v = self.row(gid).cloned().is_some_and(|row| {
                        if self.stopped.contains(&(row.id.clone(), mname.clone())) {
                            return false;
                        }
                        if self.refusal(pid, &row).is_some() {
                            return false;
                        }
                        if let Some(backoff) =
                            self.start_backoff.get(&(row.id.clone(), mname.clone()))
                        {
                            let sig = self.start_signature(pid, &row);
                            if bunko_sched::breaker::backoff_state(backoff, &sig, now)
                                == bunko_sched::breaker::BackoffState::Waiting
                            {
                                return false;
                            }
                        }
                        true
                    });
                    row_allowed.insert(gid.to_string(), v);
                    v
                }
            };
            if !ok {
                continue;
            }
            if self.returned_by.get(job).is_some_and(|by| by.contains(pid)) {
                continue;
            }
            if !self.may_retry_on(pid, job) {
                continue;
            }
            if self.machine_reading(pid, job) != Some(true) {
                continue;
            }
            return true;
        }
        false
    }

    /// Yield EVERY running or queued background idle confirmation across all machines
    /// (used when an update drain starts so the updater never waits on background tuning).
    pub(super) fn yield_all_confirm_benchmarks(&mut self) {
        let candidates: Vec<(String, usize, Option<String>)> = self
            .bench
            .lines
            .iter()
            .filter_map(|(machine, line)| {
                let pos = line.iter().position(|r| r.background_confirm)?;
                let cancel_bid = (pos == 0 && line[0].sent).then(|| line[0].bid.clone());
                Some((machine.clone(), pos, cancel_bid))
            })
            .collect();
        for (machine, pos, cancel_bid) in candidates {
            if let Some(bid) = cancel_bid
                && let Some(m) = self.machine_by_name(&machine)
            {
                m.send(Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
            self.bench_finish_inner(&machine, pos, "cancelled", None, true);
        }
    }

    /// Yield any running or queued background idle confirmation on machines that now have
    /// runnable OCR work waiting, without penalising its backoff so it resumes at next idle.
    pub(super) fn maybe_yield_confirm_benchmarks(&mut self) {
        let confirm_machines: Vec<(String, String)> = self
            .bench
            .lines
            .iter()
            .filter_map(|(machine, line)| {
                line.iter().any(|r| r.background_confirm).then(|| {
                    self.machine_by_name(machine)
                        .map(|m| (machine.clone(), m.pid.clone()))
                })?
            })
            .collect();
        let mut to_yield: Vec<(String, usize, Option<String>)> = Vec::new();
        for (machine, pid) in confirm_machines {
            if !self.machine_has_runnable_work(&pid) {
                continue;
            }
            if let Some(line) = self.bench.lines.get(&machine)
                && let Some(pos) = line.iter().position(|r| r.background_confirm)
            {
                let cancel_bid = (pos == 0 && line[0].sent).then(|| line[0].bid.clone());
                to_yield.push((machine, pos, cancel_bid));
            }
        }
        for (machine, pos, cancel_bid) in to_yield {
            if let Some(bid) = cancel_bid
                && let Some(m) = self.machine_by_name(&machine)
            {
                m.send(Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
            self.bench_finish_inner(&machine, pos, "cancelled", None, true);
        }
    }

    /// When a machine is idle (no claims, no sessions, no bench line, no runnable work
    /// waiting) and has a pending full confirmation whose backoff has elapsed, start it
    /// in the background so the authoritative full search completes and stores settings.
    pub(super) fn maybe_start_confirm(&mut self) {
        if !self.settings.autobench
            || self.update_drain
            || self.stopping
            || self.autobench.confirm_due.is_empty()
        {
            return;
        }
        let now = self.mono();
        let keys: Vec<ConfirmKey> = self.autobench.confirm_due.keys().cloned().collect();
        let mut started_machines: std::collections::HashSet<String> = Default::default();
        let mut library_has_archive: Option<bool> = (!self.owed.volumes.is_empty()).then_some(true);
        for ck in keys {
            let Some(due) = self.autobench.confirm_due.get(&ck).cloned() else {
                continue;
            };
            let machine = if ck.profile == crate::ocr::profiles::LOCAL_PROFILE {
                LOCAL.to_string()
            } else {
                ck.profile.clone()
            };
            if started_machines.contains(&machine) {
                continue;
            }
            let Some((pid, label)) = self
                .machine_by_name(&machine)
                .filter(|m| m.connected() && !m.installing())
                .map(|m| (m.pid.clone(), m.label()))
            else {
                continue;
            };
            if self.machine_paused(&pid) {
                continue;
            }
            let Some(row) = self.row(&ck.row_id).cloned() else {
                self.autobench.drop_confirm(&ck);
                continue;
            };
            if self.confirm_key(&pid, &row).as_ref() != Some(&ck) {
                self.autobench.drop_confirm(&ck);
                continue;
            }
            let Some(live_kind) = self.full_autobench_kind(&pid, &row) else {
                self.autobench.drop_confirm(&ck);
                continue;
            };
            if due.backoff_until > now {
                continue;
            }
            if self.held(&machine)
                || self
                    .bench
                    .lines
                    .get(&machine)
                    .is_some_and(|l| !l.is_empty())
                || self.bench.parked.contains_key(&machine)
                || self.claims.values().any(|c| c.pid == pid)
                || self.sessions.values().any(|s| s.pid == pid)
                || self.machine_has_runnable_work(&pid)
            {
                continue;
            }
            // Defer archive check until an eligible confirmation is actually ready to enqueue.
            let has_any = *library_has_archive.get_or_insert_with(|| has_archive(&self.library()));
            if !has_any {
                return;
            }
            // Honour the originally required search kind unless the live row now only
            // requires precision (e.g. pools were hand-set meanwhile).
            let effective_kind = match (due.kind, live_kind) {
                (_, FullBenchKind::PrecisionOnly) => FullBenchKind::PrecisionOnly,
                (FullBenchKind::PrecisionOnly, FullBenchKind::Full) => FullBenchKind::Full,
                (k, _) => k,
            };
            let precision_only = effective_kind == FullBenchKind::PrecisionOnly;
            let spec = precision_only.then(|| {
                let run = self.row_spec(&machine, &row);
                let mut v = row.to_value();
                if let Value::Object(m) = &mut v {
                    m.insert(
                        "pools".into(),
                        json!({
                            "stage_workers": run.pools.stage_workers,
                            "queue_capacity": run.pools.queue_capacity,
                            "stage_device": run.pools.stage_device,
                        }),
                    );
                }
                v
            });
            self.log(format!(
                "Confirming {} benchmark on {label} while idle",
                row.name
            ));
            let req = BenchRequest {
                key: row.id.clone(),
                spec,
                pages: None,
                processor: machine.clone(),
                autobench: true,
                precision_only,
                mode: BenchMode::Full,
                background_confirm: true,
                full_kind: Some(effective_kind),
            };
            if self.bench_enqueue(req).is_ok() {
                started_machines.insert(machine);
            } else if let Some(entry) = self.autobench.confirm_due.get_mut(&ck) {
                entry.failures = entry.failures.saturating_add(1);
                let exp = entry.failures.saturating_sub(1).min(10) as i32;
                let delay = (BENCH_CONFIRM_BACKOFF_INITIAL_SECONDS * 2.0f64.powi(exp))
                    .min(BENCH_CONFIRM_BACKOFF_MAX_SECONDS);
                entry.backoff_until = now + delay;
            }
        }
    }

    /// The bench a sample URL serves, if `pid` owns it: its file.
    pub fn bench_sample(&self, pid: &str, bid: &str) -> Result<PathBuf, (u16, &'static str)> {
        let Some(machine) = self.machines.get(pid) else {
            return Err((404, "No such processor"));
        };
        let live = self
            .bench
            .lines
            .get(&machine.name)
            .is_some_and(|l| l.iter().any(|r| r.bid == bid && r.sent));
        if !bid.starts_with("bench-") || !live {
            return Err((404, "No such sample"));
        }
        Ok(self.sample_path(bid))
    }
}

/// `bench_ready`: startup, tunable, where each model came up, the sample's real size,
/// a fresh progress block.
fn bench_ready(run: &mut BenchRun, detail: &Map<String, Value>) {
    run.data.insert(
        "startup_seconds".into(),
        as_float(detail.get("startup_seconds")).map_or(Value::Null, bunko_sched::py::float_value),
    );
    let tunable = detail
        .get("tunable")
        .is_none_or(|v| bunko_sched::py::truthy(Some(v)));
    run.data.insert("tunable".into(), json!(tunable));
    if let Some(Value::Object(placed)) = detail.get("stage_device") {
        let mut host = run
            .data
            .get("host")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let devices: Map<String, Value> = placed
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.as_str().unwrap_or_default())))
            .collect();
        host.insert("devices".into(), Value::Object(devices));
        run.data.insert("host".into(), Value::Object(host));
    }
    let pages = detail.get("pages").and_then(int_of).filter(|p| *p != 0);
    if let Some(p) = pages
        && let Some(Value::Object(sample)) = run.data.get_mut("sample")
    {
        sample.insert("pages".into(), json!(p));
    }
    let sample_pages = run
        .data
        .get("sample")
        .and_then(|s| s.get("pages"))
        .cloned()
        .unwrap_or(Value::Null);
    let max_trials = detail
        .get("max_trials")
        .and_then(int_of)
        .filter(|n| *n != 0)
        .unwrap_or(BENCH_MAX_TRIALS);
    run.data.insert(
        "progress".into(),
        json!({
            "trial": 0,
            "max_trials": max_trials,
            "pages_done": 0,
            "pages": pages.map_or(sample_pages, |p| json!(p)),
            "stage_workers": {},
            "pages_per_second": null,
        }),
    );
}

/// `bench_progress`: merged into the progress block (a trial now spans several passes).
fn bench_progress(run: &mut BenchRun, detail: &Map<String, Value>) {
    let mut progress = run
        .data
        .get("progress")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let field = |k: &str| detail.get(k).cloned().unwrap_or(Value::Null);
    let pages = detail
        .get("pages")
        .cloned()
        .or_else(|| progress.get("pages").cloned())
        .unwrap_or(Value::Null);
    progress.insert("trial".into(), field("trial"));
    progress.insert("pages_done".into(), field("pages_done"));
    progress.insert("pages".into(), pages);
    let workers = detail
        .get("stage_workers")
        .filter(|v| bunko_sched::py::truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    progress.insert("stage_workers".into(), workers);
    progress.insert("pages_per_second".into(), field("pages_per_second"));
    // The rate as the panel shows every rate: pages a minute.
    progress.insert(
        "rate_text".into(),
        detail
            .get("pages_per_second")
            .and_then(Value::as_f64)
            .and_then(bunko_core::presets::pages_per_minute_text)
            .map_or(Value::Null, Value::String),
    );
    progress.insert("pass_index".into(), field("pass_index"));
    progress.insert("window_seconds".into(), field("window_seconds"));
    progress.insert("pages_measured".into(), field("pages_measured"));
    progress
        .entry("max_trials")
        .or_insert(json!(BENCH_MAX_TRIALS));
    run.data.insert("progress".into(), Value::Object(progress));
}

impl Scheduler {
    /// For tests and the admin: queue a message to run after the current one.
    pub fn defer(&mut self, msg: Msg) {
        self.internal.push_back(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn apply_tables_never_persist_an_unmeasured_pin() {
        let pins = BTreeMap::from([("detect".to_string(), 3u32), ("post".to_string(), 2)]);
        // The search moved nothing; detect ran at its pin, post did not.
        let t = table_to_apply(
            Some(&json!({})),
            &pins,
            Some(&json!({"detect": 3, "engine": 1, "post": 1})),
        );
        assert_eq!(Value::Object(t), json!({"detect": 3, "post": "auto"}));
        let t = table_to_apply(Some(&json!({"detect": 4})), &pins, None);
        assert_eq!(Value::Object(t), json!({"detect": 4, "post": "auto"}));
        let devices = BTreeMap::from([
            ("detect".to_string(), "cpu".to_string()),
            ("engine".to_string(), "gpu:1".to_string()),
        ]);
        let placed = json!({"detect": "cpu", "engine": "gpu:0"});
        let t = placement_to_apply(&devices, Some(&placed), Some(&json!({})));
        assert_eq!(
            Value::Object(t),
            json!({"detect": "cpu", "engine": "gpu:0"}),
            "a pin the runner did not honour is replaced by where it ran"
        );
        // A text-box row left on auto whose CPU trial beat the GPU: the result names the
        // CPU, so "Apply these settings" (the only way it reaches the row, per machine)
        // says "engine on CPU" and the user pins it knowingly. A later benchmark honours
        // that pin; a placement the benchmark chose is not kept apart from a user's pin.
        let auto = BTreeMap::from([("engine".to_string(), "auto".to_string())]);
        let t = placement_to_apply(
            &auto,
            Some(&json!({"engine": "cpu"})),
            Some(&json!({"engine": "cpu"})),
        );
        assert_eq!(Value::Object(t), json!({"engine": "cpu"}));
    }

    #[test]
    fn s3_table_to_apply_verified_preserves_unsearched_pins_when_another_key_searched() {
        let pins = BTreeMap::from([("detect".to_string(), 2u32), ("post".to_string(), 3)]);
        let searched = HashSet::from(["detect".to_string()]);
        let t = table_to_apply_verified(
            Some(&json!({})),
            &pins,
            Some(&json!({"detect": 1, "post": 1})),
            &searched,
        );
        assert_eq!(
            Value::Object(t),
            json!({"detect": "auto", "post": 3}),
            "searched key resets to auto; unsearched pin is preserved"
        );
    }

    /// A stored `.cbz` of `pages` members `NNN.<suffix>`.
    #[allow(clippy::disallowed_methods)] // fixtures are written with std::fs
    fn cbz_of(path: &Path, pages: usize, suffix: &str) {
        use std::io::Write;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..pages {
            z.start_file(format!("{:03}.{suffix}", i + 1), opts)
                .unwrap();
            z.write_all(b"page").unwrap();
        }
        z.finish().unwrap();
    }

    #[allow(clippy::disallowed_methods)] // the sample is read back with std::fs
    fn sample_suffixes(sample: &Path) -> Vec<String> {
        let mut zip = zip::ZipArchive::new(std::fs::File::open(sample).unwrap()).unwrap();
        let mut out: Vec<String> = (0..zip.len())
            .map(|i| {
                let name = zip.by_index(i).unwrap().name().unwrap().into_owned();
                name[name.rfind('.').unwrap()..].to_string()
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Regression: the one benchmark sample every machine reads could hold JPEG XL
    /// pages, which a processor older than 0.7.5 cannot read. Pages every 0.7 release
    /// reads come first; a library of nothing else still benchmarks with what it has.
    #[test]
    fn the_sample_keeps_to_pages_every_release_reads() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("library");
        cbz_of(&lib.join("A/V1.cbz"), 8, "jpg");
        cbz_of(&lib.join("B/J1.cbz"), 8, "jxl");
        let out = dir.path().join("sample.zip");
        build_sample(&lib, &out, 16).unwrap();
        assert_eq!(sample_suffixes(&out), vec![".jpg"]);

        let only = dir.path().join("only-jxl");
        cbz_of(&only.join("B/J1.cbz"), 8, "jxl");
        build_sample(&only, &out, 16).unwrap();
        assert_eq!(sample_suffixes(&out), vec![".jxl"]);
    }

    /// On a cloud library opening a volume is a provider read: the sample opens the
    /// volumes it takes pages from, not every volume in the library (it opened all of
    /// them to sort out page formats first, minutes of reads on a large library).
    #[test]
    fn a_cloud_sample_opens_only_the_volumes_it_needs() {
        use bunko_remote::fake::FakeBackend;
        use bunko_remote::{RemoteStore, RemoteStoreConfig};
        use bunko_store::LibraryStore;
        use std::collections::HashSet;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        let fake = FakeBackend::drive_like();
        fake.reader_mkdir("mokuro-reader");
        for i in 0..10 {
            let local = staging.join(format!("S{i}/V1.cbz"));
            cbz_of(&local, 8, "jpg");
            fake.reader_put(
                &format!("mokuro-reader/S{i}/V1.cbz"),
                &bunko_store::fs::read(&local).unwrap(),
            );
        }
        let mut cfg = RemoteStoreConfig::new(
            dir.path().join("cloud/s/library"),
            dir.path().join("cloud/s"),
            "mokuro-reader",
        );
        cfg.poll_active = Duration::from_secs(3600);
        cfg.poll_idle = Duration::from_secs(3600);
        cfg.lease = false;
        let root = cfg.root.clone();
        let store = RemoteStore::open(cfg, fake).unwrap();
        assert!(store.wait_steady(Duration::from_secs(20)));
        let _mount = bunko_store::mount(store.clone() as Arc<dyn LibraryStore>);
        store.backend().reset_calls();

        let out = dir.path().join("sample.zip");
        let (pages, volumes) = build_sample(&root, &out, 16).unwrap();
        assert_eq!((pages, volumes), (16, 4));
        let opened: HashSet<String> = store
            .backend()
            .read_log()
            .into_iter()
            .map(|r| r.pid)
            .collect();
        assert_eq!(opened.len(), 4, "volumes read: {opened:?}");
    }

    #[test]
    fn drafts_and_sample_names() {
        assert!(is_draft("draft-ab-1"));
        assert!(!is_draft("draft-"));
        assert!(!is_draft("draft-UPPER"));
        assert!(!is_draft("g-1"));
        assert_eq!(bench_sample_filename("bench-a/b"), "bench-ab.cbz");
        assert_eq!(bench_sample_filename("///"), "sample.cbz");
    }

    #[test]
    fn s6_maybe_start_confirm_does_not_walk_library_when_confirm_due_empty() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let layout = bunko_core::StorageLayout::new(dir.path().to_path_buf());
        layout.ensure_directories().unwrap();
        let settings = super::super::Settings {
            rows: Vec::new(),
            poll_interval: 30.0,
            local_processing: false,
            concurrency: 1,
            autobench: true,
            upgrade: Default::default(),
            by_volume: false,
        };
        let mut sched = Scheduler::new(
            super::super::SchedDeps {
                layout,
                db: None,
                facts: Arc::new(crate::ocr::FileFacts),
                locks: Arc::new(bunko_library::service::NoPathLocks),
                clock: Arc::new(bunko_sched::rate::ManualClock::new(100.0)),
                exec: super::super::Exec::Inline,
                upgrade: None,
                generator: "test".into(),
                version: "0.8.0-test".into(),
            },
            settings,
        );
        let before = HAS_ARCHIVE_CALLS.load(Ordering::SeqCst);
        for _ in 0..5 {
            sched.maybe_start_confirm();
        }
        let after = HAS_ARCHIVE_CALLS.load(Ordering::SeqCst);
        assert_eq!(
            after, before,
            "maybe_start_confirm must NOT call has_archive when confirm_due is empty"
        );
    }
}
