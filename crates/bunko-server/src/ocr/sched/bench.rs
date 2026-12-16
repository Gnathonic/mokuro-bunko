//! Benchmarks: the queue, hold and pre-empt contract and the stored results (spec
//! ocr-generations-bench §6; 0.5.2 `ocr/bench.py` `BenchService`). The measurement
//! itself runs on a processor — this server's own in-process one or a remote one —
//! answering a `bench` op (`bunko_processor::bench`); the library builds the sample,
//! holds and pre-empts that machine's OCR while its line runs, follows the `bench_*`
//! events, completes the result the way `_read_composed` did and stores it.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use bunko_core::generations::{Generation, parse_bench_spec};
use bunko_proto::{BenchOp, Event, Op, PoolsSpec, RowSpec};
use bunko_sched::precision as policy;
use bunko_sched::py::as_float;
use serde_json::{Map, Value, json};

use super::bench_verify;
use super::claim::catalog_can_run;
use super::{Msg, Scheduler};
use crate::ocr::profiles::{POOL_AUTO, profile_key};
use crate::ocr::types::{Job, LOCAL};
use bunko_sched::bench::evidence;

pub const BENCH_MAX_TRIALS: i64 = 8;
pub const BENCH_BUDGET_SECONDS: f64 = 900.0;
pub const BENCH_SLACK_SECONDS: f64 = 1800.0;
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
    /// The quick first estimate ([`super::quick`]): asked for by the scheduler alone
    /// (`autobench`), never through the API, of the saved row as the machine runs it.
    pub quick: bool,
    /// An automatic full search that searches automatic settings again: why
    /// ([`super::search_again`]), shown on the admin page.
    pub reason: Option<&'static str>,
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
    /// This attempt's `bench_ready`, as said (shown on the panel; a result is accepted
    /// only from an attempt that said it, [`super::bench_verify`]).
    pub ready: Option<Map<String, Value>>,
    /// Which attempt this is: 0, one more each time the run is sent again after its
    /// processor dropped off ([`BenchRun::wire_bid`]).
    pub attempt: u32,
    /// The processor said more than a benchmark ever says (a report over
    /// [`super::bench_verify::DETAIL_BYTES`], or trials past
    /// [`super::bench_verify::TRIAL_LIMIT`]): nothing of it was held, and its result is
    /// not kept.
    pub oversized: bool,
    /// Why its result can never be kept, decided when it was asked for: it measures an
    /// unsaved edit of a saved row (a save later does not make it the saved row's
    /// answer: that is benchmarked again).
    pub unsaved: Option<String>,
    /// When it was asked for, when it entered its `phase`, and when it last said
    /// anything (the scheduler's monotonic clock): what lets the panel show a slow
    /// benchmark is alive ([`BenchRun::clock`]).
    pub enqueued_mono: f64,
    pub phase_mono: f64,
    pub progress_mono: f64,
    /// A quick first estimate ([`super::quick`]), not the full search.
    pub quick: bool,
    /// When this attempt first said `bench_ready`: a quick estimate must end within
    /// [`super::QUICK_MEASURE_LIMIT_SECONDS`] of it, whatever it says after.
    pub ready_mono: Option<f64>,
    /// The row exactly as a quick estimate sent it (the machine's own settings), which
    /// its answer must echo.
    pub sent_spec: Option<Value>,
}

/// `phase` of a benchmark: where it is, in the order it gets there. `queued` (waiting
/// for the machine), `sampling` (picking pages from the library), `loading` (the
/// machine fetches the model if it has not got it, loads it, and reads a few warm-up
/// pages: on a card's first run this includes choosing its kernels and can take
/// minutes), `measuring` (trials, with `progress`), then its end state (`done`,
/// `failed`, `cancelled`).
impl BenchRun {
    /// The benchmark id this attempt was sent with: the run's own id, with the attempt
    /// beside it once it was sent again. A late message of an earlier attempt names
    /// that attempt's id, so it reaches nothing.
    pub fn wire_bid(&self) -> String {
        if self.attempt == 0 {
            self.bid.clone()
        } else {
            format!("{}-a{}", self.bid, self.attempt)
        }
    }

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

#[derive(Default, Debug)]
pub struct BenchState {
    /// One FIFO line per machine.
    pub lines: HashMap<String, VecDeque<BenchRun>>,
    /// Global FIFO of keys for `queue.running` / `queue.queued`.
    pub order: Vec<(String, String)>,
    /// The last result of each `(key, machine)`.
    pub recent: indexmap::IndexMap<(String, String), Map<String, Value>>,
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

/// Whether two rows are different recipes: engine, detector, patch budget or (where
/// it applies) precision mode.
fn recipe_differs(a: &Generation, b: &Generation) -> bool {
    let mode = |g: &Generation| {
        g.precision_applies()
            .then(|| policy::normalize_mode(Some(&g.precision)).unwrap_or(policy::DEFAULT_MODE))
    };
    a.output_affecting() != b.output_affecting() || mode(a) != mode(b)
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
/// A row's device pins, as [`catalog_can_run`] reads them.
fn stage_devices(row: &Generation) -> Map<String, Value> {
    row.pools
        .stage_device
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect()
}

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

/// Is there any `.cbz` under the library? (Stops at the first.)
fn has_archive(library: &Path) -> bool {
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

/// `_placement_to_apply`: the spec's pins (a pin the run did not honour replaced by
/// where it ran), then what the search moved.
pub(super) fn placement_to_apply(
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
        // An unsaved edit of a saved row is measured, never kept: decided now, so a save
        // later never makes it the saved row's answer.
        let saved_recipe = saved.clone();
        let row = match &req.spec {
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
            None => match saved {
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
        // Judged on the MEASURED row's own placement, against that machine's catalog. An
        // automatic estimate measures the row as the machine runs it (the placement its
        // profile gives it there), and is judged on that.
        let stage_device = if req.quick && req.autobench && req.spec.is_none() && !draft {
            self.machine_row_pools(&machine, &row)
                .get("stage_device")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        } else {
            stage_devices(&row)
        };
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
        // A benchmark by hand takes the place of the row's first estimate there (queued
        // or running): the estimate goes as it is queued, and the machine stays held.
        let replaces = self
            .bench
            .lines
            .get(&machine)
            .and_then(|l| l.iter().position(|r| r.key == req.key && r.quick))
            .filter(|_| !req.autobench);
        if replaces.is_none()
            && self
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
        let unsaved = saved_recipe
            .filter(|s| !draft && recipe_differs(&row, s))
            .map(|_| {
                "it measured an unsaved edit of the row: save it, then benchmark again".into()
            });
        let bid = format!("bench-{}", crate::ocr::types::token_hex(6));
        let mono = self.mono();
        let mut data = Map::new();
        data.insert("state".into(), json!("queued"));
        data.insert("phase".into(), json!("queued"));
        data.insert("key".into(), json!(req.key));
        data.insert("generation".into(), json!(req.key));
        data.insert("processor".into(), json!(machine));
        data.insert("autobench".into(), json!(req.autobench));
        data.insert(
            "search_reason".into(),
            req.reason
                .filter(|_| req.autobench && !req.quick)
                .map_or(Value::Null, |r| json!(r)),
        );
        data.insert("precision_only".into(), json!(req.precision_only));
        let quick = req.quick && req.autobench && req.spec.is_none() && !draft;
        data.insert(
            "mode".into(),
            if quick {
                json!(bunko_proto::BENCH_QUICK)
            } else {
                Value::Null
            },
        );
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
            pages,
            data,
            started_mono: None,
            building: false,
            built: None,
            sent: false,
            fatal: None,
            ready: None,
            attempt: 0,
            oversized: false,
            unsaved,
            enqueued_mono: mono,
            phase_mono: mono,
            progress_mono: mono,
            quick,
            ready_mono: None,
            sent_spec: None,
        };
        let entry = (req.key.clone(), machine.clone());
        let line = self.bench.lines.entry(machine.clone()).or_default();
        match replaces {
            // In the estimate's place, in its line and in the global order: right
            // behind it, which then goes (the first match of the pair is the estimate).
            Some(pos) => {
                line.insert(pos + 1, run);
                let at = self.bench.order.iter().position(|e| *e == entry);
                match at {
                    Some(i) => self.bench.order.insert(i + 1, entry),
                    None => self.bench.order.push(entry),
                }
                self.quick_replaced(&machine, pos);
            }
            None => {
                line.push_back(run);
                self.bench.order.push(entry);
            }
        }
        self.bump_page();
        self.bench_advance(&machine);
        Ok(self.bench_get(&req.key, &machine))
    }

    /// `get(key, processor)`: live → recent → saved (local, saved rows) → idle.
    pub fn bench_get(&self, key: &str, machine: &str) -> Value {
        let machine = if machine.is_empty() { LOCAL } else { machine };
        // Said in every answer (null when there is none), so a page that follows the
        // row sees it come and go whatever runs.
        let quick = self.quick_view(key, machine).unwrap_or(Value::Null);
        if let Some(line) = self.bench.lines.get(machine)
            && let Some(pos) = line.iter().position(|r| r.key == key)
        {
            let mut data = line[pos].data.clone();
            if data.get("state") != Some(&json!("running")) {
                data.insert("progress".into(), Value::Null);
            }
            data.extend(line[pos].clock(self.mono()));
            data.insert("can_apply".into(), json!(false));
            data.insert("position".into(), json!(pos));
            data.insert("queue".into(), self.queue_value());
            data.insert("quick_estimate".into(), quick);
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
            data.insert("quick_estimate".into(), quick);
            return Value::Object(data);
        }
        let mut found = self
            .bench
            .recent
            .get(&(key.to_string(), machine.to_string()))
            .cloned();
        if found.is_none() && machine == LOCAL && !is_draft(key) {
            found = bunko_sched::bench_file::BenchFile::new(&self.storage())
                .load()
                .get(key)
                .and_then(Value::as_object)
                .cloned();
        }
        let Some(mut data) = found else {
            return json!({"state": "idle", "generation": key, "key": key, "queue": self.queue_value(), "quick_estimate": quick});
        };
        self.bench_applicability(&mut data, key, machine);
        data.insert("position".into(), Value::Null);
        data.insert("queue".into(), self.queue_value());
        data.insert("quick_estimate".into(), quick);
        Value::Object(data)
    }

    /// When the last finished benchmark of `key` on `machine` (the one its bench read
    /// shows when nothing runs) started: what a page that follows the pair after a pool
    /// save compares a finished run with, whatever runs meanwhile.
    pub fn bench_finished(&self, key: &str, machine: &str) -> Option<String> {
        let machine = if machine.is_empty() { LOCAL } else { machine };
        let mut found = self
            .bench
            .recent
            .get(&(key.to_string(), machine.to_string()))
            .cloned();
        if found.is_none() && machine == LOCAL && !is_draft(key) {
            found = bunko_sched::bench_file::BenchFile::new(&self.storage())
                .load()
                .get(key)
                .and_then(Value::as_object)
                .cloned();
        }
        found?
            .get("started_at")
            .and_then(Value::as_str)
            .map(str::to_string)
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
            let bid = self.bench.lines[&machine][0].wire_bid();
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
        // Discarded for good: an asked-for refresh is not owed any more.
        self.autobench
            .refresh
            .remove(&(profile_key(machine).to_string(), run.row.id.clone()));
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

    /// `paused_for_benchmark()`: the head of the global line (`quick`: a first estimate,
    /// after which the machine's volumes start).
    pub fn paused_for_benchmark(&self) -> Option<Value> {
        let (key, machine) = self.bench.order.first()?;
        let quick = self
            .bench
            .lines
            .get(machine)
            .and_then(|l| l.iter().find(|r| &r.key == key))
            .is_some_and(|r| r.quick);
        Some(json!({
            "key": key,
            "generation": self.bench_display_name(key),
            "queued": self.bench.order.len() - 1,
            "processor": machine,
            "quick": quick,
        }))
    }

    /// A benchmark was handed to its machine and has not finished: what an update's
    /// drain waits for. A queued one waits for the drain instead (never both).
    pub fn bench_dispatched(&self) -> bool {
        self.bench.lines.values().flatten().any(|r| r.sent)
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

    /// Cancel every claim running on `machine` now and close its sessions (visible to
    /// other machines at once): `[{generation, volume}]` cancelled, for the panel. Only
    /// the jobs this call cancels: a claim cancelled before and still held (a local one
    /// fetching its archive outlives its session) is not cancelled, nor listed, again.
    fn cancel_for_bench(&mut self, machine: &str) -> Vec<Value> {
        let mut jobs: Vec<(Job, String)> = self
            .claims
            .iter()
            .filter(|(_, c)| c.machine == machine && !c.settling)
            .map(|(j, c)| (j.clone(), c.row.name.clone()))
            .collect();
        jobs.sort_by(|a, b| (&a.0.rel, &a.0.gid).cmp(&(&b.0.rel, &b.0.gid)));
        for (job, _) in &jobs {
            self.attempted.remove(job);
        }
        jobs.retain(|(job, _)| self.cancelled.insert(job.clone()));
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
        // Held before anything else (once per line, however many heads it starts): a
        // line back from parking may have its head's sample still being packed. A
        // benchmark asked for by hand cancels what runs there as it starts, behind
        // another head too (an automatic one cancelled while it waited for the work to
        // drain); an automatic one (the first or a retry) only stops new work starting.
        let holds = self.bench.holding.contains_key(machine);
        if !holds {
            self.hold_queue(machine);
        }
        let starts = !run.sent && !run.building;
        if !holds || (!run.autobench && starts) {
            let preempted = if run.autobench {
                Vec::new()
            } else {
                self.cancel_for_bench(machine)
            };
            self.bench
                .holding
                .entry(machine.to_string())
                .or_default()
                .extend(preempted.iter().cloned());
            // Added to what it cancelled before (a start held back by an update's
            // drain starts again, with nothing left to cancel).
            if let Some(head) = self.head_mut(machine) {
                match head.data.get_mut("preempted") {
                    Some(Value::Array(before)) => before.extend(preempted),
                    _ => {
                        head.data
                            .insert("preempted".into(), Value::Array(preempted));
                    }
                }
            }
        }
        if !starts {
            return;
        }
        if run.autobench {
            // It never cancels a running job: it waits for the machine's claims to
            // finish ([`Self::bench_start_waiting`] starts it then), and closes only the
            // sessions left idle.
            if self.bench_work_in_progress(machine) || !self.autobench_may_start(machine) {
                return;
            }
            self.cancel_for_bench(machine);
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

    /// Claims `machine` holds, settling ones included: work an automatic benchmark
    /// waits for.
    fn bench_work_in_progress(&self, machine: &str) -> bool {
        self.claims.values().any(|c| c.machine == machine)
    }

    /// Whether the automatic benchmark at the head of `machine`'s line may start now: it
    /// is decided again, since it may have waited a long time. Its machine paused: not
    /// yet (it starts once the machine resumes, nothing failed). Not the benchmark a
    /// fresh decision would ask for now (the row disabled or gone, automatic benchmarks
    /// off, nothing owed, another kind or another spec): it is retired with no failure,
    /// the line moves on, and the next claim of the row there asks for what is owed.
    fn autobench_may_start(&mut self, machine: &str) -> bool {
        let Some(run) = self
            .bench
            .lines
            .get(machine)
            .and_then(|l| l.front())
            .filter(|r| r.autobench && !r.sent)
            .cloned()
        else {
            return true;
        };
        let Some(pid) = self.machine_by_name(machine).map(|m| m.pid.clone()) else {
            // Gone: sending says so.
            return true;
        };
        // Paused: only a row disabled or gone is retired now (no profile is read for
        // it); the rest is decided again when the machine resumes. A paused head is
        // looked at after every message, from any machine.
        let paused = self.machine_paused(&pid);
        if paused && self.row(&run.row.id).is_some() {
            return false;
        }
        if let Some(why) = self.autobench_obsolete(&pid, &run) {
            self.log(format!(
                "Benchmark of {}: not started ({why})",
                self.bench_display_name(&run.key)
            ));
            if let Some(head) = self.head_mut(machine) {
                head.data.insert("superseded".into(), json!(why));
            }
            self.bench_finish(machine, 0, "cancelled", Some(why));
            return false;
        }
        !paused
    }

    /// Why an automatic benchmark that has not started is not the one a fresh decision
    /// would ask for of `pid` now ([`Self::drain_autobench_requests`]); None: it is.
    fn autobench_obsolete(&self, pid: &str, run: &BenchRun) -> Option<String> {
        let Some(row) = self.row(&run.row.id) else {
            return Some("its row is disabled or gone".into());
        };
        let Some(kind) = self.autobench_kind(pid, row) else {
            return Some("nothing is owed there any more".into());
        };
        if run.quick {
            let machine = self.machines.get(pid).map(|m| m.name.clone())?;
            let asked = self
                .autobench
                .quick
                .get(&(profile_key(&machine).to_string(), row.id.clone()))
                .map(|q| q.signature.clone());
            return (!self.quick_offered(pid)
                || asked.is_none()
                || asked != self.quick_signature(pid, row))
            .then(|| "the row's settings there changed while it waited".into());
        }
        let precision_only = kind == "precision";
        if precision_only != run.precision_only {
            return Some(format!("a {kind} benchmark is owed there now"));
        }
        let machine = self.machines.get(pid).map(|m| m.name.clone())?;
        let fresh = match self.autobench_spec(&machine, row, precision_only) {
            None => row.clone(),
            Some(spec) => parse_bench_spec(&spec).ok()?,
        };
        // What a fresh request would be refused for: a device it pins that the machine's
        // catalog no longer has, an engine it no longer offers.
        let refused = self
            .machines
            .get(pid)
            .and_then(|m| catalog_can_run(&m.catalog, &fresh, &stage_devices(&fresh)));
        if let Some(refusal) = refused {
            return Some(format!("{machine} cannot run it now: {refusal}"));
        }
        let same = |g: &Generation| RowSpec {
            id: String::new(),
            name: String::new(),
            primary: false,
            ..bench_spec(g)
        };
        (same(&fresh) != same(&run.row))
            .then(|| "the row's settings there changed while it waited".into())
    }

    /// The spec an automatic benchmark of `row` on `machine` sends: a precision-only one
    /// measures the machine's pools exactly as it runs them; a whole one (None) starts
    /// from the saved row.
    fn autobench_spec(
        &self,
        machine: &str,
        row: &Generation,
        precision_only: bool,
    ) -> Option<Value> {
        precision_only.then(|| {
            let run = self.row_spec(machine, row);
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
        })
    }

    /// Start each automatic benchmark that waited for its machine's work, now that none
    /// is left there (after every message: claims end in many ways).
    pub fn bench_start_waiting(&mut self) {
        let ready: Vec<String> = self
            .bench
            .lines
            .iter()
            .filter(|(m, l)| {
                l.front()
                    .is_some_and(|r| r.autobench && !r.sent && !r.building)
                    && self.bench.holding.contains_key(*m)
                    && !self.bench_work_in_progress(m)
            })
            .map(|(m, _)| m.clone())
            .collect();
        for machine in ready {
            self.bench_advance(&machine);
        }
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
        // Packing takes a while: what an automatic one waited on may have changed again.
        if self
            .head_mut(machine)
            .is_some_and(|r| r.autobench && !r.sent)
            && !self.autobench_may_start(machine)
        {
            return;
        }
        let Some(target) = self
            .machine_by_name(machine)
            .map(|m| (m.pid.clone(), m.local))
        else {
            self.bench_finish(
                machine,
                0,
                "failed",
                Some(format!("{machine} is no longer connected")),
            );
            return;
        };
        let Some(row) = self
            .head_mut(machine)
            .map(|r| (r.row.clone(), r.precision_only, r.wire_bid(), r.quick))
        else {
            return;
        };
        // A quick estimate measures the row as this machine runs it now: its pools,
        // devices and pick there. The full search starts from the saved row.
        let spec = if row.3 {
            self.row_spec(machine, &row.0)
        } else {
            bench_spec(&row.0)
        };
        if row.3
            && let Some(head) = self.head_mut(machine)
        {
            head.sent_spec = serde_json::to_value(&spec).ok();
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
        let op = Op::Bench(BenchOp {
            bid: row.2,
            spec,
            sample,
            pages: pages as u32,
            precision_only: row.1,
            // Every benchmark is a full search, the one asked for by the library itself
            // too: a result is kept only when its search finished
            // ([`super::bench_verify`]), and one cut by a shorter bound never would.
            budget_seconds: None,
            evidence: bunko_proto::BENCH_EVIDENCE,
            mode: row.3.then(|| bunko_proto::BENCH_QUICK.to_string()),
        });
        let sent = self.machines.get(&target.0).is_some_and(|m| m.send(op));
        let mono = self.mono();
        // The hardware it is measured on: the result is tied to this, not to what the
        // machine registers by the time it answers.
        let hardware = self.bench_hardware(machine);
        if let Some(head) = self.head_mut(machine) {
            head.data.insert("hardware".into(), hardware);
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
    /// one to keep) BEFORE the state is visible, then the next run of the line.
    pub(super) fn bench_finish(
        &mut self,
        machine: &str,
        pos: usize,
        state: &str,
        error: Option<String>,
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
        if run.quick {
            // Never a result: nothing of it is stored or kept as a run to show; its
            // estimate (if any) is held beside the row ([`super::quick`]).
            self.quick_finished(machine, &run, state, error);
            self.bump_page();
            if pos == 0 {
                self.bench_advance(machine);
            }
            return;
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
        let proven = state == "done"
            && run.data.get("outcome").and_then(Value::as_str) == Some(evidence::COMPLETE)
            && run.data.get("verified_by").and_then(Value::as_u64)
                == Some(bench_verify::VERIFIED_BY);
        if proven && !run.draft {
            match run.unsaved.clone().or_else(|| self.bench_superseded(&run)) {
                // Answered a question nobody asks any more: shown, never stored over
                // what the row and the machine have now.
                Some(why) => {
                    self.log(format!(
                        "Benchmark of {}: not kept ({why})",
                        self.bench_display_name(&run.key)
                    ));
                    run.data.insert("superseded".into(), json!(why));
                }
                None => {
                    self.bench_store(&run);
                    if !run.autobench {
                        // Kept by hand: the pair's earlier automatic failure and its
                        // estimate are answered too.
                        let key = (profile_key(machine).to_string(), run.row.id.clone());
                        self.autobench.failed.remove(&key);
                        self.autobench.quick.remove(&key);
                    }
                }
            }
        }
        self.bench
            .recent
            .insert((run.key.clone(), machine.to_string()), run.data.clone());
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
        let error = run
            .data
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| {
                (state == "done" && !proven)
                    .then(|| run.data.get("reason").and_then(Value::as_str))
                    .flatten()
            })
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        let shown = match run.data.get("outcome").and_then(Value::as_str) {
            Some(o) if state == "done" && !proven => o.to_string(),
            _ => state.to_string(),
        };
        let on = if machine == LOCAL {
            String::new()
        } else {
            format!(" on {machine}")
        };
        self.log(format!(
            "Benchmark of {}{on}: {shown}{error}",
            self.bench_display_name(&run.key)
        ));
        // Answered at older evidence than asked for (by hand or automatically): that
        // processor version cannot give a result this server keeps. Not a failure: no
        // automatic search is asked of it again until it registers with another version.
        // A fact about the machine and its version, whatever the recipe it measured: the
        // recipe guards stay on storing a result and on the row's persisted record below.
        let old_evidence = run.data.get("answered_evidence").and_then(Value::as_u64);
        if let Some(answered) = old_evidence {
            self.note_old_evidence(machine, answered);
        }
        if run.autobench {
            // An unproven result answers nothing: like a failure, it is asked for again
            // after a backoff. A superseded one answered a question nobody asks any
            // more: the current row and machine are judged afresh.
            let settled = if old_evidence.is_some() {
                "old_evidence"
            } else if state == "done" && !proven {
                "unproven"
            } else if run.data.contains_key("superseded") {
                "superseded"
            } else {
                state
            };
            // A search asked again that could only answer unverified: nothing more is
            // asked again of this processor version ([`super::search_again`]). A reply
            // to a question nobody asks any more (the recipe or the machine changed)
            // records nothing.
            if matches!(settled, "unproven" | "old_evidence")
                && run.data.get("outcome").and_then(Value::as_str) == Some("unverified")
                && run.data.get("search_reason").is_some_and(Value::is_string)
                && run.unsaved.is_none()
                && self.bench_superseded(&run).is_none()
            {
                self.search_again_unverified(machine, &run.row);
            }
            self.autobench_settled(machine, &run.row.id, settled);
        }
        self.bump_page();
        if pos == 0 {
            self.bench_advance(machine);
        }
    }

    /// Why a proven result of a saved row is no longer the answer to keep: the row's
    /// recipe (engine, detector, patch budget, precision mode) is not the one measured
    /// (a save while it ran), or the machine's hardware changed while it was measured.
    /// None: it is kept. Superseded is for good: the result is shown, never applied, even
    /// once the row or the machine is back to what it measured.
    fn bench_superseded(&self, run: &BenchRun) -> Option<String> {
        if let Some(why) = self.recipe_changed(&run.data, &run.key) {
            return Some(why);
        }
        let now = self.bench_hardware(&run.machine);
        (run.data.get("hardware") != Some(&now)).then(|| {
            format!(
                "{}'s hardware changed while it was measured: benchmark again",
                run.machine
            )
        })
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
        self.run_order_changed();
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
        if run.autobench && !run.precision_only {
            // The automatic settings and what decided them, in one write
            // ([`super::search_again`]): an earlier automatic winner (a device it chose,
            // widths) is replaced, or cleared when the row's own settings won.
            let search = self.auto_search_record(&run.machine);
            if best.get("same_as_spec") == Some(&json!(true)) {
                self.profiles.clear_auto_pools(
                    profile_key(&run.machine),
                    &run.key,
                    Some(&recipe),
                    &search,
                );
            } else {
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
                self.profiles.set_pools_marked(
                    profile_key(&run.machine),
                    &run.key,
                    &pools,
                    Some(&recipe),
                    true,
                    Some(&search),
                );
            }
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
            .and_then(|l| l.iter().position(|r| r.wire_bid() == bid && r.sent))
        else {
            return;
        };
        if let Event::BenchDone { detail, .. } = &event {
            // A processor that said `fatal` has failed this attempt: what it says
            // after that is not its result ([`Event::Exit`] ends the run).
            if self.bench.lines[&machine][pos].fatal.is_some() {
                return;
            }
            if self.bench.lines[&machine][pos].quick {
                let run = &self.bench.lines[&machine][pos];
                let spec = run.sent_spec.clone().unwrap_or(Value::Null);
                let bid = run.wire_bid();
                let asked = bench_verify::QuickAsked {
                    bid: &bid,
                    spec: &spec,
                };
                let checked = bench_verify::verify_estimate(
                    &asked,
                    detail,
                    run.ready.as_ref(),
                    run.oversized,
                );
                // A valid answer at older evidence than asked for, with a rate or without
                // one (too few pages, say), already says what this processor version can
                // give: no full search is asked of it ([`Self::evidence_unavailable`]).
                // The rate is checked on its own; a valid one is kept.
                let identified = bench_verify::verify_quick_answer(
                    &asked,
                    detail,
                    run.ready.as_ref(),
                    run.oversized,
                );
                let answered = detail.get("evidence").and_then(Value::as_u64);
                if identified.is_ok()
                    && let Some(answered) =
                        answered.filter(|v| *v < u64::from(bunko_proto::BENCH_EVIDENCE))
                {
                    self.note_old_evidence(&machine, answered);
                }
                if let Some(run) = self
                    .bench
                    .lines
                    .get_mut(&machine)
                    .and_then(|l| l.get_mut(pos))
                {
                    run.data
                        .insert("outcome".into(), json!(bunko_sched::quick::ESTIMATE));
                    match checked {
                        Ok(estimate) => {
                            run.data.insert("estimate".into(), Value::Object(estimate));
                        }
                        Err(why) => {
                            run.data.insert("estimate".into(), Value::Null);
                            run.data.insert("reason".into(), json!(why));
                        }
                    }
                }
                self.bench_finish(&machine, pos, "done", None);
                return;
            }
            let done = self.complete_done(&machine, pos, detail);
            if let Some(run) = self
                .bench
                .lines
                .get_mut(&machine)
                .and_then(|l| l.get_mut(pos))
            {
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
                    if oversized(&detail) {
                        run.oversized = true;
                    } else {
                        bench_ready(run, &detail);
                        run.ready = Some(detail);
                    }
                    if run.ready_mono.is_none() {
                        run.ready_mono = Some(now);
                    }
                    run.set_phase("measuring", now);
                }
                // After its first load a processor says each later one (`loading`, a
                // format or placement opening) and each trial (`measuring`).
                Event::BenchProgress { detail, .. } => {
                    // Its size first, whatever it says: one over the bound is never
                    // read, and its run's result is not kept.
                    if oversized(&detail) {
                        run.oversized = true;
                        run.progress_mono = now;
                    } else {
                        match detail.get("phase").and_then(Value::as_str) {
                            Some(phase @ ("loading" | "measuring")) => run.set_phase(phase, now),
                            Some(_) => run.progress_mono = now,
                            None => {
                                bench_progress(run, &detail);
                                run.progress_mono = now;
                            }
                        }
                    }
                }
                Event::BenchTrial { detail, .. } => {
                    run.progress_mono = now;
                    // A trial carries the busy percentages sampled on the machine that
                    // ran it (the processor samples them, local or remote).
                    // Held up to the limit, each within its bound: past either the
                    // run is marked and its result is not kept.
                    let held = run
                        .data
                        .get("trials")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    if held >= super::bench_verify::TRIAL_LIMIT || oversized(&detail) {
                        run.oversized = true;
                    } else if let Some(Value::Array(trials)) = run.data.get_mut("trials") {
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

    /// `bench_done`, completed: checked first ([`bench_verify::verify`]: the answer to
    /// this attempt's request, complete by the processor's account, within bounds). An
    /// accepted result gets `best` as whole tables (applying it is `pools = best`), the
    /// precision kept beside it (never in it), `same_as_spec`, the winning trial's busy
    /// numbers and the estimates. One that is not accepted keeps what the panel may
    /// show, its outcome and the reason, and no table, pick or estimate: nothing of it
    /// is stored or applied.
    fn complete_done(
        &self,
        machine: &str,
        pos: usize,
        event: &Map<String, Value>,
    ) -> Map<String, Value> {
        let Some(run) = self.bench.lines.get(machine).and_then(|l| l.get(pos)) else {
            return Map::new();
        };
        let wire = run.wire_bid();
        let spec = serde_json::to_value(bench_spec(&run.row)).unwrap_or(Value::Null);
        let verdict = bench_verify::verify(
            &bench_verify::Asked {
                bid: &wire,
                precision_only: run.precision_only,
                spec: &spec,
                row: &run.row,
            },
            &bench_verify::Heard {
                done: event,
                ready: run.ready.as_ref(),
                oversized: run.oversized,
            },
        );
        // What the panel shows of the processor's own words: only from a `bench_done`
        // within its bound.
        let shown = bench_verify::serialized_len(event) <= bench_verify::DONE_BYTES;
        let mut out = Map::new();
        for k in [
            "coverage",
            "target_window_seconds",
            "measured_window_seconds",
        ] {
            let v = event.get(k).filter(|_| shown).cloned();
            out.insert(k.into(), v.unwrap_or(Value::Null));
        }
        let accepted = match verdict {
            bench_verify::Verdict::Complete(a) => a,
            bench_verify::Verdict::Incomplete(reason) => {
                return self.unproven(run, event, shown, out, "incomplete", reason);
            }
            bench_verify::Verdict::Unverified(why) => {
                tracing::warn!(
                    "benchmark {} on {machine}: its result is not kept: {why}",
                    run.bid
                );
                // Older evidence than asked for (none said: 0): no transient failure,
                // what this processor version always answers ([`Self::bench_finish`]).
                let answered = event.get("evidence").and_then(Value::as_u64).unwrap_or(0);
                if answered < u64::from(bunko_proto::BENCH_EVIDENCE) {
                    out.insert("answered_evidence".into(), json!(answered));
                }
                return self.unproven(run, event, shown, out, "unverified", why);
            }
        };
        let (workers, capacity, placement) = bench_verify::tables(&run.row, &accepted);
        let mut best = accepted.best.clone();
        best.insert("stage_workers".into(), Value::Object(workers));
        best.insert("queue_capacity".into(), Value::Object(capacity));
        best.insert("stage_device".into(), Value::Object(placement));
        if let Some(ran) = accepted.precision {
            out.insert("precision".into(), json!(ran));
            if let Some(mode) = accepted.precision_mode {
                out.insert("precision_mode".into(), json!(mode));
            }
            if let Some(tried) = accepted.precision_trials {
                out.insert("precision_trials".into(), tried);
                out.insert("precision_why".into(), json!(accepted.precision_why));
            }
        }
        best.insert("same_as_spec".into(), json!(same_as_spec(&run.row, &best)));
        // The busy numbers of the trial the best one is, as the library holds it.
        let winner = best.get("trial").and_then(Value::as_u64).and_then(|n| {
            run.data
                .get("trials")
                .and_then(Value::as_array)?
                .iter()
                .find(|t| t.get("n").and_then(Value::as_u64) == Some(n))
                .cloned()
        });
        for k in ["gpu_busy_pct", "cpu_busy_pct"] {
            if !best.contains_key(k) {
                let v = winner
                    .as_ref()
                    .and_then(|t| t.get(k))
                    .filter(|v| v.as_f64().is_some_and(f64::is_finite))
                    .cloned();
                best.insert(k.into(), v.unwrap_or(Value::Null));
            }
        }
        let pps = as_float(best.get("pages_per_second"));
        out.insert("outcome".into(), json!(evidence::COMPLETE));
        out.insert("reason".into(), Value::Null);
        out.insert("verified_by".into(), json!(bench_verify::VERIFIED_BY));
        self.done_common(run, event, shown, best, pps, out)
    }

    /// The panel's view of a result that is not accepted: what it measured (when the
    /// processor said it within its bound), its outcome and why, and nothing anyone
    /// could apply.
    fn unproven(
        &self,
        run: &BenchRun,
        event: &Map<String, Value>,
        shown: bool,
        mut out: Map<String, Value>,
        outcome: &str,
        reason: String,
    ) -> Map<String, Value> {
        let (mut best, tried) = bench_verify::display(event);
        if !best.is_empty() {
            for t in crate::ocr::profiles::POOL_TABLES {
                best.insert(t.into(), json!({}));
            }
            best.insert("same_as_spec".into(), json!(false));
        }
        if let Some(tried) = tried {
            out.insert("precision_trials".into(), tried);
        }
        out.insert("outcome".into(), json!(outcome));
        out.insert(
            "reason".into(),
            json!(reason.chars().take(512).collect::<String>()),
        );
        let mut out = self.done_common(run, event, shown, best, None, out);
        out.insert("estimates".into(), Value::Null);
        out
    }

    fn done_common(
        &self,
        run: &BenchRun,
        event: &Map<String, Value>,
        shown: bool,
        best: Map<String, Value>,
        pps: Option<f64>,
        mut out: Map<String, Value>,
    ) -> Map<String, Value> {
        let number = |k: &str| {
            event
                .get(k)
                .filter(|v| shown && v.as_f64().is_some_and(f64::is_finite))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let baseline = bench_verify::numbers(event.get("baseline").filter(|_| shown));
        out.insert(
            "baseline".into(),
            if baseline.is_empty() {
                Value::Null
            } else {
                Value::Object(baseline)
            },
        );
        out.insert(
            "best".into(),
            if best.is_empty() {
                Value::Null
            } else {
                Value::Object(best)
            },
        );
        out.insert("peak_rss_mb".into(), number("peak_rss_mb"));
        out.insert("peak_vram_mb".into(), number("peak_vram_mb"));
        out.insert("estimates".into(), self.bench_estimates(&run.row, pps));
        out.insert("progress".into(), Value::Null);
        out
    }

    /// The machine as a result is tied to: its devices and their formats, and its host,
    /// as it registered them (`null` when it is not connected). Compared when a run is
    /// sent, when it finishes and whenever its result is read.
    fn bench_hardware(&self, machine: &str) -> Value {
        self.machine_by_name(machine)
            .filter(|m| m.connected())
            .map(|m| {
                // What the machine is, not which release runs on it: its devices and
                // the host's processor, card, backend, system and cores.
                let h = &m.host;
                json!({
                    "devices": m.catalog.devices,
                    "host": {
                        "cpu": h.cpu,
                        "gpu": h.gpu,
                        "backend": h.backend,
                        "os": h.os,
                        "cores": h.cores,
                    },
                })
            })
            .unwrap_or(Value::Null)
    }

    /// Whether a result on hand may be applied, decided each time it is read: proven by
    /// these rules, complete, its row's recipe unchanged (a draft's is the editor's),
    /// and its machine connected with the hardware it was measured on.
    /// `can_apply` and, when not, `cannot_apply` (why).
    pub fn bench_applicability(&self, data: &mut Map<String, Value>, key: &str, machine: &str) {
        if data.get("state").and_then(Value::as_str) != Some("done") {
            data.insert("can_apply".into(), json!(false));
            data.insert("status".into(), Value::Null);
            return;
        }
        let outcome = data
            .get("outcome")
            .and_then(Value::as_str)
            .unwrap_or("unverified")
            .to_string();
        let superseded = data
            .get("superseded")
            .and_then(Value::as_str)
            .map(str::to_string);
        let why: Option<String> = if data.get("verified_by").and_then(Value::as_u64)
            != Some(bench_verify::VERIFIED_BY)
            || outcome != evidence::COMPLETE
        {
            Some(match outcome.as_str() {
                evidence::INCOMPLETE => {
                    "the search did not finish, so nothing it measured is applied".into()
                }
                evidence::COMPLETE => {
                    "measured before this version checked a search's evidence: benchmark again to apply".into()
                }
                _ => "its evidence was not proven, so nothing it measured is applied".into(),
            })
        } else if let Some(why) = superseded {
            Some(format!("not kept when it finished: {why}"))
        } else if data.get("precision_only").and_then(Value::as_bool) == Some(true) {
            Some("it measured the precision only, at the machine's pools as they are".into())
        } else if let Some(why) = self.recipe_changed(data, key) {
            Some(why)
        } else {
            match self.bench_hardware(machine) {
                Value::Null => Some(format!("{machine} is not connected")),
                now if data.get("hardware") != Some(&now) => Some(format!(
                    "{machine}'s hardware changed since it was measured: benchmark again"
                )),
                _ => None,
            }
        };
        // What the result is, whatever may be done with it now: the panel labels it by
        // this, never by its own reading of the fields.
        let status = if data.contains_key("superseded") {
            "superseded"
        } else if outcome == evidence::INCOMPLETE {
            "incomplete"
        } else if outcome == evidence::COMPLETE
            && data.get("verified_by").and_then(Value::as_u64) == Some(bench_verify::VERIFIED_BY)
        {
            "verified"
        } else {
            "unverified"
        };
        data.insert("status".into(), json!(status));
        data.insert("outcome".into(), json!(outcome));
        data.insert("can_apply".into(), json!(why.is_none()));
        data.insert(
            "cannot_apply".into(),
            why.map_or(Value::Null, Value::String),
        );
    }

    /// A saved row's result measured another recipe (engine, detector, patch budget or
    /// precision mode) than the row has now.
    fn recipe_changed(&self, data: &Map<String, Value>, key: &str) -> Option<String> {
        if is_draft(key) {
            return None;
        }
        let Some(row) = self.settings.rows.iter().find(|r| r.id == key) else {
            return Some("its row is gone".into());
        };
        let Some(measured) = data.get("spec").and_then(|s| parse_bench_spec(s).ok()) else {
            return Some("it does not say which recipe it measured".into());
        };
        recipe_differs(&measured, row)
            .then(|| "the row's recipe changed since it was measured: benchmark again".into())
    }

    /// The look at running benchmarks: give up on a silent one.
    pub fn bench_tick(&mut self) {
        let now = self.mono();
        let overdue: Vec<String> = self
            .bench
            .lines
            .iter()
            .filter_map(|(m, l)| {
                l.front()
                    .filter(|r| {
                        r.started_mono
                            .is_some_and(|t| now - t > BENCH_BUDGET_SECONDS + BENCH_SLACK_SECONDS)
                            || (r.quick
                                && r.ready_mono
                                    .is_some_and(|t| now - t > super::QUICK_MEASURE_LIMIT_SECONDS))
                    })
                    .map(|_| m.clone())
            })
            .collect();
        for machine in overdue {
            if let Some(bid) = self
                .bench
                .lines
                .get(&machine)
                .and_then(|l| l.front())
                .map(BenchRun::wire_bid)
                && let Some(m) = self.machine_by_name(&machine)
            {
                m.send(Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
            self.bench_finish(
                &machine,
                0,
                "failed",
                Some("the benchmark ran past its time budget and was stopped".into()),
            );
        }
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
            if identity.is_some() && run.autobench && !run.quick {
                // The processor lost what it was running: the run starts over, as a
                // new attempt that keeps nothing the last one said.
                if run.sent {
                    run.attempt += 1;
                }
                run.sent = false;
                run.started_mono = None;
                run.fatal = None;
                run.ready = None;
                run.oversized = false;
                for k in ["progress", "startup_seconds", "baseline", "best"] {
                    run.data.insert(k.into(), Value::Null);
                }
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
        if run.quick {
            // Its machine left before it answered: nothing was measured, and the next
            // claim there asks afresh.
            self.quick_forget(machine, &run.row.id);
            return;
        }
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
            // Discarded for good: an asked-for refresh is not owed any more.
            self.autobench.refresh.remove(&key);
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
                self.autobench
                    .refresh
                    .remove(&(profile_key(&name).to_string(), run.row.id.clone()));
                // unmounted: the benchmark sample lives in the `.processing` spool.
                #[allow(clippy::disallowed_methods)]
                let _ = std::fs::remove_file(self.sample_path(&run.bid));
                continue;
            }
            let kind = if run.precision_only {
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
            // The ask is for the machine as it came back (its lanes, its version).
            let asked_for = (self.machine_lanes(&name), self.processor_version(&name));
            self.autobench.asked_for.insert(key.clone(), asked_for);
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

    /// `_autobench_settled`.
    fn autobench_settled(&mut self, machine: &str, gid: &str, state: &str) {
        let key = (profile_key(machine).to_string(), gid.to_string());
        self.autobench.inflight.remove(&key);
        // An asked-for refresh is answered either way (not asked again within the day).
        self.autobench.refresh.remove(&key);
        if state == "done" {
            self.autobench.failed.remove(&key);
            // The full search is the answer: an estimate is no longer shown.
            self.autobench.quick.remove(&key);
        } else if state == "superseded" {
            // Nothing failed, and nothing was kept: the next claim asks again for what
            // the row and the machine are now.
            self.autobench.asked.remove(&key);
        } else if state == "old_evidence" {
            // Nothing failed either: the processor version cannot give the evidence, and
            // nothing is asked of it until it registers with another one
            // ([`Self::evidence_unavailable`]); then the next claim asks afresh.
            self.autobench.asked.remove(&key);
        } else {
            let left = machine != LOCAL && self.machine_by_name(machine).is_none();
            if left {
                self.autobench.asked.remove(&key);
            } else {
                // Asked again after a wait that grows with each failure in a row, so
                // one bad attempt never leaves the machine untuned for good, and a
                // failing one never loops.
                let failures = self.autobench.failed.get(&key).map_or(0, |r| r.failures) + 1;
                let not_before = self.mono() + super::AutobenchRetry::backoff(failures);
                self.autobench.asked.remove(&key);
                self.autobench.failed.insert(
                    key,
                    super::AutobenchRetry {
                        failures,
                        not_before,
                    },
                );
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
                self.autobench
                    .refresh
                    .remove(&(profile.clone(), gid.clone()));
                self.autobench.inflight.remove(&(profile, gid));
                continue;
            };
            let Some(kind) = self.autobench_kind(&pid, &row) else {
                // Answered meanwhile (a pick landed, the row changed).
                self.autobench_settled(&machine, &gid, "done");
                continue;
            };
            // An idle refresh is the full search itself: no estimate first.
            let refresh = self
                .autobench
                .refresh
                .contains(&(profile.clone(), gid.clone()));
            if !refresh && self.quick_due(&pid, &row) {
                self.quick_request(&machine, &pid, &row);
                continue;
            }
            let precision_only = kind == "precision";
            let label = self
                .machines
                .get(&pid)
                .map(|m| m.label())
                .unwrap_or_default();
            // After a first estimate the row has already run there (or the machine
            // had nothing else to do): this is its tuning, not a benchmark before it.
            let follows = self.quick_follows(&machine, &gid);
            let reason = (!precision_only)
                .then(|| self.owed_reason(&machine, &row))
                .flatten();
            if let Some(why) = reason {
                self.log(format!(
                    "Benchmarking {} on {label} again: {}",
                    row.name,
                    super::search_again::reason_text(why)
                ));
            } else {
                self.log(match (follows, precision_only) {
                (true, true) => format!(
                    "Now tuning {}'s precision ({}) on {label}: the full search that follows its first estimate; its pools stay as set",
                    row.name, row.precision
                ),
                (true, false) => format!(
                    "Now tuning {} on {label}: the full search that follows its first estimate",
                    row.name
                ),
                (false, true) => format!(
                    "Benchmarking {}'s precision ({}) on {label} before it runs there; its pools stay as set",
                    row.name, row.precision
                ),
                (false, false) => {
                    format!("Benchmarking {} on {label} before it runs there", row.name)
                }
            });
            }
            let spec = self.autobench_spec(&machine, &row, precision_only);
            let req = BenchRequest {
                key: gid.clone(),
                spec,
                pages: None,
                processor: machine.clone(),
                autobench: true,
                precision_only,
                quick: false,
                reason,
            };
            if let Err((_, body)) = self.bench_enqueue(req) {
                self.log(format!(
                    "Could not benchmark {} on {label}: {}",
                    row.name,
                    body["error"].as_str().unwrap_or_default()
                ));
                self.autobench_settled(&machine, &gid, "refused");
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

/// A processor's report over [`bench_verify::DETAIL_BYTES`]: never held.
fn oversized(detail: &Map<String, Value>) -> bool {
    bench_verify::serialized_len(detail) > bench_verify::DETAIL_BYTES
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
    // An untimed pass: warming up, nothing measured yet.
    progress.insert(
        "warming".into(),
        json!(detail.get("warming").and_then(Value::as_bool) == Some(true)),
    );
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

    /// The pool tables of a result: [`bench_verify`]'s `only_a_searched_pool_changes`;
    /// the device pins here.
    #[test]
    fn apply_tables_never_persist_an_unmeasured_pin() {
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
        cfg.disk = bunko_remote::disk::DiskProbe::roomy();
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
}
