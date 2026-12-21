//! `impl admin::OcrAdmin for OcrControl`: the OCR half of the admin panel, answered
//! from the scheduler, the profiles and the stored benchmarks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use bunko_core::Config;
use bunko_core::generations::{Generation, parse_bench_spec};
use http::Method;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use super::OcrControl;

/// One row's `precision_on`, and each connected machine's benchmark of it (judged for
/// the row's mode), by profile key.
type JudgedRow = (Map<String, Value>, HashMap<String, Value>);
use super::profiles::{LOCAL_PROFILE, Profiles, profile_key};
use super::sched::{BenchRequest as SchedBench, Scheduler};
use crate::admin::ocr::{
    BenchRequest, OcrAdmin, OcrError, RunOrderFacts, catalog, default_devices, generation_entry,
    stage_rows,
};
use bunko_core::engines::{LicenseClass, MachineMemory};

const WAIT: Duration = Duration::from_secs(10);
pub const GEN_STATS_TTL_SECONDS: u64 = 60;

/// The last stats worked out, by what they were worked out for ([`stats_key`]): a
/// changed list of rows (or another library) is never answered with stale counts.
static STATS: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);

/// What the stats depend on besides the disk: the library and each row's id, name,
/// primary, enabled and files (0.5.3 keyed its cache on the rows the same way).
fn stats_key(ocr: &OcrControl, rows: &[Generation]) -> String {
    let mut key = ocr.core().layout.library().display().to_string();
    for r in rows {
        key.push_str(&format!(
            "\0{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}",
            r.id,
            r.name,
            r.primary,
            r.enabled,
            r.files_suffix()
        ));
    }
    key
}

fn cached_stats(key: &str) -> Option<(Instant, Value)> {
    STATS.lock().as_ref().and_then(|m| m.get(key).cloned())
}

/// Every device any connected or remembered machine could place a model on. Read live
/// from the machines' catalogs: this server's own is replaced each time its OCR (re)starts
/// (`LocalUp`), so a backend installed in the background shows here at once.
///
/// `auto` carries what it `resolves` to for the row's own (this server's) table: the
/// first card of this server's catalog while its OCR runs, else the first card any
/// machine reports.
fn merged_devices(s: &Scheduler) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let mut gpus: BTreeMap<String, String> = BTreeMap::new();
    for m in s.machines.values() {
        for d in &m.catalog.devices {
            if d.id.starts_with("gpu:") {
                gpus.entry(d.id.clone()).or_insert_with(|| d.label.clone());
            }
        }
    }
    let resolves = match s.machines.values().find(|m| m.local) {
        Some(local) => local
            .catalog
            .devices
            .iter()
            .find(|d| d.id.starts_with("gpu:") && !d.formats.is_empty())
            .map_or_else(|| "cpu".to_string(), |d| d.id.clone()),
        None => gpus.keys().next().cloned().unwrap_or_else(|| "cpu".into()),
    };
    if gpus.is_empty() {
        return default_devices();
    }
    let auto_label = match resolves.strip_prefix("gpu:") {
        Some(i) => format!("Auto \u{2014} GPU {i}"),
        None => "Auto \u{2014} CPU".into(),
    };
    out.push(json!({"id": "auto", "label": auto_label, "resolves": resolves}));
    out.push(json!({"id": "cpu", "label": "CPU"}));
    for (id, label) in gpus {
        out.push(json!({"id": id, "label": label}));
    }
    Value::Array(out)
}

fn ask<T: Send + 'static>(
    ocr: &OcrControl,
    f: impl FnOnce(&mut Scheduler) -> T + Send + 'static,
) -> Option<T> {
    ocr.ask_blocking(WAIT, f)
}

/// The volumes the stats count, as 0.5.3 did (`_generation_volume_counts` over the
/// library index): archives inside a series folder that is not hidden. A loose archive
/// at the library root, or one under a `.folder`, is in no series the catalog shows (OCR
/// still reads it), so it is not one of the library's volumes here.
pub fn stats_volumes(library: &std::path::Path) -> Vec<std::path::PathBuf> {
    super::owed::list_archives(library)
        .into_iter()
        .filter(|cbz| {
            super::types::rel_of(library, cbz).is_some_and(|rel| {
                let parts: Vec<&str> = rel.split('/').collect();
                parts.len() > 1 && !parts[..parts.len() - 1].iter().any(|p| p.starts_with('.'))
            })
        })
        .collect()
}

/// `generations/stats`: done / total / skipped per row and who wrote them.
fn compute_stats(ocr: &OcrControl, rows: &[Generation]) -> Value {
    let library = ocr.core().layout.library();
    let archives = stats_volumes(&library);
    let mut out = Map::new();
    let skipped: HashMap<String, Vec<String>> = ask(ocr, |s| {
        s.owed
            .volumes
            .iter()
            .map(|(rel, v)| {
                (
                    rel.clone(),
                    v.skipped.iter().map(|g| g.to_string()).collect(),
                )
            })
            .collect()
    })
    .unwrap_or_default();
    let producers = ocr
        .db()
        .and_then(|db| db.ocr_sidecar_producers().ok())
        .unwrap_or_default();
    // Each folder's names, folded and listed once: a row's files count in any spelling,
    // as they do on a case-insensitive disk (`v.mokuro` for `V.cbz`).
    let mut folded: HashMap<std::path::PathBuf, std::collections::HashSet<String>> = HashMap::new();
    for row in rows {
        let mut done = 0u64;
        let mut present: std::collections::HashSet<String> = Default::default();
        let mut skip = 0u64;
        for cbz in &archives {
            let rel = super::types::rel_of(&library, cbz).unwrap_or_default();
            // The row's own files: a row retired from primary left bare ones.
            let (plain, gz) = super::owed::sidecar_paths(cbz, &row.files_suffix());
            let dir = cbz.parent().unwrap_or(std::path::Path::new(""));
            let names = folded.entry(dir.to_path_buf()).or_insert_with(|| {
                bunko_library::sidecar::list_names(dir)
                    .unwrap_or_default()
                    .iter()
                    .map(|n| bunko_core::sidecar_names::fold(n))
                    .collect()
            });
            let listed = |p: &std::path::Path| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| names.contains(&bunko_core::sidecar_names::fold(n)))
            };
            if listed(&plain) || listed(&gz) {
                done += 1;
                present.insert(rel.clone());
            } else if !row.primary && skipped.get(&rel).is_some_and(|g| g.contains(&row.id)) {
                skip += 1;
            }
        }
        let mut latest: HashMap<String, String> = HashMap::new();
        for (gid, volume, machine) in &producers {
            if gid == &row.id {
                latest.insert(volume.clone(), machine.clone());
            }
        }
        let mut by_machine: BTreeMap<String, u64> = BTreeMap::new();
        for (volume, machine) in latest {
            if present.contains(&volume) {
                *by_machine.entry(machine).or_insert(0) += 1;
            }
        }
        out.insert(row.id.clone(), json!({"volumes_done": done, "volumes_total": archives.len(), "volumes_skipped": skip, "volumes_by_machine": by_machine}));
    }
    json!({"stats_pending": false, "computed_at": crate::ops::dyndns::utc_stamp(), "generations": out})
}

fn stats(ocr: &OcrControl, config: &Config) -> Value {
    let key = stats_key(ocr, &config.ocr.generations);
    if let Some((at, v)) = cached_stats(&key)
        && at.elapsed().as_secs() < GEN_STATS_TTL_SECONDS
    {
        return v;
    }
    let v = compute_stats(ocr, &config.ocr.generations);
    let mut cache = STATS.lock();
    let map = cache.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _)| at.elapsed().as_secs() < GEN_STATS_TTL_SECONDS);
    map.insert(key, (Instant::now(), v.clone()));
    v
}

impl OcrControl {
    /// Why this server's own OCR cannot benchmark yet: its backend is still being
    /// installed, or the install it needs failed (None: nothing in the way).
    fn local_not_ready(&self) -> Option<String> {
        let installer = self.installer()?;
        let view = installer.view();
        if let Some(v) = view.as_ref().filter(|v| v.running()) {
            return Some(format!(
                "This server's OCR is still being set up ({}); benchmark once it finishes",
                v.summary()
            ));
        }
        if !installer.backend_ready() {
            let what =
                view.map_or_else(|| "OCR backend not installed".to_string(), |v| v.summary());
            return Some(format!(
                "This server's OCR waits for its backend ({what}); install it from Processors, then benchmark"
            ));
        }
        None
    }
}

impl OcrAdmin for OcrControl {
    fn runtime_status(&self, config: &Config) -> Value {
        let local = config.processes_locally(self.has_local());
        // What this server's own machine runs now (`rocm`, `cpu`), and whether its
        // backend is in place: a running install or a failed one with nothing in place
        // is "not installed yet".
        let installer = self.installer();
        let running = installer.as_ref().is_some_and(|i| i.running());
        let ready = installer.as_ref().is_none_or(|i| i.backend_ready());
        let installed_backend = ask(self, |s| {
            s.machines
                .get(super::types::LOCAL)
                .map(|m| m.host.backend.clone())
                .filter(|b| !b.is_empty())
        })
        .flatten();
        let engines: Vec<String> =
            bunko_core::generations::enabled_generations(&config.ocr.generations)
                .map(|g| g.engine.clone())
                .collect();
        json!({
            "available": self.has_local(),
            "launch_only": true,
            "configured_backend": config.ocr.backend,
            "installed": ready && !running,
            "installed_backend": installed_backend,
            "local_processing": local,
            "generations": config.ocr.generations.iter().map(Generation::to_value).collect::<Vec<_>>(),
            "detectors": [bunko_core::engines::DEFAULT_DETECTOR],
            "supported_backends": [],
            "cli_hint": if self.has_local() { "" } else { crate::admin::ocr::NO_OCR_HINT },
            "driver_hint": "",
            "active_engines": engines,
            "install": self.install_view(),
        })
    }

    fn processors(&self, config: &Config) -> Value {
        let local = config.processes_locally(self.has_local());
        // 0.7: this server's background OCR backend install (null: none ran).
        let install = serde_json::to_value(self.install_view()).unwrap_or(Value::Null);
        let install2 = install.clone();
        ask(self, move |s| {
            let mut processors = s.processors();
            for p in &mut processors {
                let name = p.get("name").and_then(Value::as_str).map(|n| if p.get("local") == Some(&json!(true)) { super::types::LOCAL.to_string() } else { n.to_string() });
                if let (Some(name), Value::Object(m)) = (name, p) {
                    let host = m.get("host").cloned().unwrap_or(Value::Null);
                    let cpu = host.get("cpu").cloned().unwrap_or(Value::Null);
                    let gpu = host.get("gpu").cloned().unwrap_or(Value::Null);
                    if m.get("local") == Some(&json!(true)) {
                        // This server's `_local_host()`: its CPU with its core count.
                        let cpu = cpu
                            .as_str()
                            .map(|c| json!(super::sched::cpu_label(c, super::sched::physical_cores())))
                            .unwrap_or(cpu);
                        m.insert("host".into(), json!({"cpu": cpu, "gpu": gpu}));
                    }
                    m.insert("cannot_start".into(), Value::Array(s.start_backoffs(&name)));
                }
            }
            let local_host = s
                .machines
                .values()
                .find(|m| m.local)
                .map(|m| json!({"cpu": super::sched::cpu_label(&m.host.cpu, super::sched::physical_cores()), "gpu": m.host.gpu}));
            json!({
                "processors": processors,
                "speed": s.admin_speed(local_host.as_ref()),
                "failed_logins": s.failed_logins(),
                "last_disconnect": s.last_disconnect(),
                "local_processing": local,
                "processing_hold": s.processing_hold(),
                "local_install": install,
            })
        })
        .unwrap_or_else(|| json!({"processors": [], "speed": [], "failed_logins": [], "last_disconnect": null, "local_processing": local, "processing_hold": null, "local_install": install2}))
    }

    fn generations_payload(&self, config: &Config) -> Value {
        let rows = config.ocr.generations.clone();
        let asked_rows = rows.clone();
        let (devices, holds, processors, judged) = ask(self, move |s| {
            let holds: HashMap<String, String> = s.precision_holds().into_iter().collect();
            let processors: Vec<Value> = s
                .processors()
                .into_iter()
                .filter(|p| p.get("local") != Some(&json!(true)))
                .collect();
            // Per row: where each machine's precision stands, and each connected
            // machine's benchmark judged for the row's mode on its own device.
            let mut judged: HashMap<String, JudgedRow> = HashMap::new();
            for row in &asked_rows {
                let mut benches = HashMap::new();
                for m in s.machines.values() {
                    let key = profile_key(if m.local {
                        super::types::LOCAL
                    } else {
                        &m.name
                    })
                    .to_string();
                    let bench = s
                        .machine_profile(&m.name, row)
                        .and_then(|p| p.bench)
                        .map_or(Value::Null, Value::Object);
                    benches.insert(key, bench);
                }
                judged.insert(row.id.clone(), (s.precision_on(row), benches));
            }
            // Where marked widths are left out (searched under other lanes), the
            // tables are shown as they are in force: the editor cannot save them back.
            let left_out: HashMap<String, HashSet<String>> = asked_rows
                .iter()
                .map(|row| (row.id.clone(), s.widths_left_out_on(row)))
                .collect();
            (
                merged_devices(s),
                holds,
                processors,
                (judged, left_out, s.settings.autobench),
            )
        })
        .unwrap_or_else(|| {
            (
                default_devices(),
                HashMap::new(),
                Vec::new(),
                (HashMap::new(), HashMap::new(), config.ocr.autobench),
            )
        });
        let (judged, left_out, autobench_on) = judged;
        // A machine's tables as they are in force: an automatic search's (marked) ones
        // with the row's own entries over them key by key, less widths searched under
        // other lanes; somebody's "Save for" as stored.
        let in_force = |row: &bunko_core::generations::Generation,
                        key: &str,
                        profile: &super::profiles::RowProfile| {
            let mut pools = profile.pools.clone();
            if !(autobench_on && profile.autobench) {
                return pools;
            }
            if left_out.get(&row.id).is_some_and(|k| k.contains(key)) {
                pools.remove("stage_workers");
                pools.remove("queue_capacity");
            }
            super::profiles::marked_tables_in_force(&pools, &row.pools.to_value())
        };
        let storage = self.storage().to_path_buf();
        let profiles = Profiles::new(&storage);
        let names = profiles.names();
        let saved = bunko_sched::bench_file::BenchFile::new(&storage).load();
        // Each saved result as the bench endpoint reads it: whether it may be applied
        // is decided now (`can_apply`), never taken from the file.
        let checked: HashMap<String, Map<String, Value>> = {
            let saved: Vec<(String, Map<String, Value>)> = rows
                .iter()
                .filter_map(|r| {
                    saved
                        .get(&r.id)
                        .and_then(Value::as_object)
                        .map(|b| (r.id.clone(), b.clone()))
                })
                .collect();
            ask(self, move |s| {
                saved
                    .into_iter()
                    .map(|(id, mut b)| {
                        s.bench_applicability(&mut b, &id, super::types::LOCAL);
                        (id, b)
                    })
                    .collect()
            })
            .unwrap_or_default()
        };
        let history = bunko_sched::congestion::CongestionHistory::new(&storage);
        let stats = cached_stats(&stats_key(self, &rows)).map(|(_, v)| v);
        let mut entries = Vec::new();
        for row in &rows {
            let mut e = generation_entry(row, &devices);
            if let Some(Value::Object(st)) = stats
                .as_ref()
                .and_then(|s| s.get("generations"))
                .and_then(|g| g.get(&row.id))
            {
                for (k, v) in st {
                    e.insert(k.clone(), v.clone());
                }
            }
            e.insert(
                "congestion".into(),
                history.summary(&row.id).map_or(Value::Null, Value::Object),
            );
            if let Some(Value::Object(b)) = saved.get(&row.id) {
                let mut b = checked.get(&row.id).cloned().unwrap_or_else(|| {
                    let mut b = b.clone();
                    b.insert("can_apply".into(), json!(false));
                    b
                });
                b.remove("trials");
                b.insert("progress".into(), Value::Null);
                e.insert("bench".into(), Value::Object(b));
            }
            e.insert(
                "precision_hold".into(),
                holds.get(&row.id).map_or(Value::Null, |r| json!(r)),
            );
            let (precision_on, benches) = judged.get(&row.id).cloned().unwrap_or_default();
            if row.precision_applies() {
                e.insert("precision_on".into(), Value::Object(precision_on));
            }
            let recipe = row.output_affecting();
            if let Some(local) = profiles.row(LOCAL_PROFILE, &row.id, Some(&recipe)) {
                let local_pools = in_force(row, LOCAL_PROFILE, &local);
                e.insert(
                    "local_pools".into(),
                    if local_pools.is_empty() {
                        Value::Null
                    } else {
                        Value::Object(local_pools)
                    },
                );
                e.insert(
                    "local_bench".into(),
                    benches
                        .get(LOCAL_PROFILE)
                        .cloned()
                        .unwrap_or_else(|| local.bench.clone().map_or(Value::Null, Value::Object)),
                );
                e.insert(
                    "local_runs".into(),
                    if local.runs.is_empty() {
                        Value::Null
                    } else {
                        Value::Object(local.runs.clone())
                    },
                );
            }
            let (mut pools, mut bench, mut runs, mut cong) =
                (Map::new(), Map::new(), Map::new(), Map::new());
            for name in &names {
                let Some(p) = profiles.row(name, &row.id, Some(&recipe)) else {
                    continue;
                };
                let shown = in_force(row, name, &p);
                if !shown.is_empty() {
                    pools.insert(name.clone(), Value::Object(shown));
                }
                // A connected machine's benchmark as judged for the row's mode there.
                match benches.get(name.as_str()) {
                    Some(Value::Object(b)) => {
                        bench.insert(name.clone(), Value::Object(b.clone()));
                    }
                    Some(_) => {}
                    None => {
                        if let Some(b) = p.bench.clone() {
                            bench.insert(name.clone(), Value::Object(b));
                        }
                    }
                }
                if !p.runs.is_empty() {
                    if let Some(c) = p
                        .runs
                        .get("congestion")
                        .and_then(Value::as_array)
                        .and_then(|r| bunko_sched::congestion::average_runs(r))
                    {
                        cong.insert(name.clone(), Value::Object(c));
                    }
                    runs.insert(name.clone(), Value::Object(p.runs.clone()));
                }
            }
            e.insert("processor_pools".into(), Value::Object(pools));
            e.insert("processor_bench".into(), Value::Object(bench));
            e.insert("processor_runs".into(), Value::Object(runs));
            e.insert("processor_congestion".into(), Value::Object(cong));
            entries.push(Value::Object(e));
        }
        json!({
            "stats_pending": stats.is_none(),
            "generations": entries,
            "catalog": catalog(devices),
            "processors": processors,
            "local_processing": config.processes_locally(self.has_local()),
            "autobench": config.ocr.autobench,
        })
    }

    fn generation_stats(&self, config: &Config) -> Value {
        stats(self, config)
    }

    fn apply(&self, config: &Config) -> Option<Value> {
        STATS.lock().take();
        Some(self.apply_config(config))
    }

    fn preset_changed(&self, config: &Config) {
        self.set_preset(&config.ocr.preset);
    }

    fn wait_local_stopped(&self) {
        OcrControl::wait_local_stopped(self, "its OCR backend is being removed");
    }

    fn prune(&self, known_ids: &[String]) {
        let storage = self.storage().to_path_buf();
        let _ = bunko_sched::bench_file::BenchFile::new(&storage).prune(known_ids);
        Profiles::new(&storage).prune(known_ids);
    }

    fn derive(
        &self,
        _config: &Config,
        spec: &Value,
        processor: Option<&str>,
    ) -> Result<Value, OcrError> {
        let devices = match processor.filter(|p| *p != "local") {
            Some(name) => {
                let n = name.to_string();
                let found = ask(self, move |s| {
                    s.machine_by_name(&n)
                        .map(|m| serde_json::to_value(&m.catalog.devices).unwrap_or(Value::Null))
                        .or_else(|| {
                            s.profiles
                                .load(&n)
                                .get("catalog")
                                .and_then(|c| c.get("devices"))
                                .cloned()
                        })
                })
                .flatten();
                match found {
                    Some(Value::Array(d)) if !d.is_empty() => {
                        let mut list = vec![
                            json!({"id": "auto", "label": "Auto"}),
                            json!({"id": "cpu", "label": "CPU"}),
                        ];
                        list.extend(d.into_iter().filter(|x| {
                            x.get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|i| i.starts_with("gpu:"))
                        }));
                        Value::Array(list)
                    }
                    Some(_) => default_devices(),
                    None => return Err(OcrError::unknown_processor(name)),
                }
            }
            None => ask(self, |s| merged_devices(s)).unwrap_or_else(default_devices),
        };
        let row = parse_bench_spec(spec)?;
        Ok(json!({"road": row.road().map(|r| r.as_str()), "stages": stage_rows(&row, &devices)}))
    }

    fn set_pools(
        &self,
        _config: &Config,
        row: &Generation,
        processor: &str,
        pools: &Value,
    ) -> Result<Value, OcrError> {
        let storage = self.storage().to_path_buf();
        let profiles = Profiles::new(&storage);
        let name = processor.to_string();
        let connected = ask(self, move |s| s.machine_by_name(&name).is_some()).unwrap_or(false);
        if !connected && !profiles.names().iter().any(|n| n == processor) {
            return Err(OcrError::unknown_processor(processor));
        }
        let Value::Object(p) = pools else {
            return Err(OcrError {
                status: 400,
                body: json!({"error": "pools must be an object", "field": "pools"}),
            });
        };
        // `"auto"` widths/capacities are validated as 1 and stored as "auto".
        let mut check = p.clone();
        for table in ["stage_workers", "queue_capacity"] {
            if let Some(Value::Object(t)) = check.get_mut(table) {
                for v in t.values_mut() {
                    if v.as_str() == Some(super::profiles::POOL_AUTO) {
                        *v = json!(1);
                    }
                }
            }
        }
        let mut spec = match row.to_value() {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        spec.insert("pools".into(), Value::Object(check));
        parse_bench_spec(&Value::Object(spec))?;
        let mut stored = Map::new();
        for t in super::profiles::POOL_TABLES {
            stored.insert(
                t.into(),
                p.get(t)
                    .cloned()
                    .filter(Value::is_object)
                    .unwrap_or(json!({})),
            );
        }
        profiles.set_pools(
            profile_key(processor),
            &row.id,
            &stored,
            Some(&row.output_affecting()),
            false,
            false,
        );
        // The run order is recomputed from the rates as they stand (a benchmark the
        // profile still accepts keeps counting), within the order's usual tenth.
        let _ = ask(self, |s| s.run_order_changed());
        // The pair's last finished benchmark as of now: the admin page follows the
        // tuning these pools may owe until a finished run other than this one shows.
        let (key, machine) = (row.id.clone(), processor.to_string());
        let finished = ask(self, move |s| s.bench_finished(&key, &machine)).flatten();
        Ok(json!({"success": true, "pools": stored, "bench_finished": finished}))
    }

    fn bench(
        &self,
        _config: &Config,
        key: &str,
        request: BenchRequest,
    ) -> Result<(u16, Value), OcrError> {
        let key = key.to_string();
        let to_err = |(status, body): (u16, Value)| OcrError { status, body };
        match request {
            BenchRequest::Enqueue {
                spec,
                pages,
                processor,
            } => {
                if processor == "local"
                    && let Some(why) = self.local_not_ready()
                {
                    return Err(OcrError::new(409, why));
                }
                let req = SchedBench {
                    key,
                    spec,
                    pages,
                    processor,
                    autobench: false,
                    precision_only: false,
                    // A benchmark asked for by hand is always the full search.
                    quick: false,
                    reason: None,
                };
                match ask(self, move |s| s.bench_enqueue(req)) {
                    Some(Ok(v)) => Ok((202, v)),
                    Some(Err(e)) => Err(to_err(e)),
                    None => Err(OcrError::new(400, "OCR is disabled in this server process")),
                }
            }
            BenchRequest::Get { processor } => {
                let m = processor.unwrap_or_else(|| "local".into());
                ask(self, move |s| s.bench_get(&key, &m))
                    .map(|v| (200, v))
                    .ok_or_else(|| OcrError::new(400, "OCR is disabled in this server process"))
            }
            BenchRequest::Cancel { processor } => {
                let m = processor.unwrap_or_else(|| "local".into());
                match ask(self, move |s| s.bench_cancel(&key, &m)) {
                    Some(Ok(v)) => Ok((200, v)),
                    Some(Err(e)) => Err(to_err(e)),
                    None => Err(OcrError::new(400, "OCR is disabled in this server process")),
                }
            }
        }
    }

    fn refresh_devices(&self) -> Value {
        let devices = ask(self, |s| merged_devices(s)).unwrap_or_else(default_devices);
        json!({"success": true, "devices": devices})
    }

    fn queue_changed(&self) {
        let _ = ask(self, |s| s.bump_page_pub());
    }

    /// The permissive class, this server's own build's classes while it does OCR, and
    /// the class of every model a machine of the library (connected or remembered)
    /// offers in its catalog.
    fn license_classes(&self, config: &Config) -> Vec<LicenseClass> {
        let mut out = vec![LicenseClass::Permissive];
        if config.processes_locally(self.has_local()) {
            out.extend(self.local_license_classes());
        }
        let offered: Vec<String> = ask(self, |s| {
            let mut ids: Vec<String> = Vec::new();
            for m in s.machines.values() {
                ids.extend(m.catalog.engines.iter().cloned());
                ids.extend(m.catalog.detectors.iter().cloned());
            }
            for name in s.profiles.names() {
                if let Some(c) = s.profiles.load(&name).get("catalog") {
                    for k in ["engines", "detectors"] {
                        if let Some(list) = c.get(k).and_then(Value::as_array) {
                            ids.extend(list.iter().filter_map(Value::as_str).map(str::to_string));
                        }
                    }
                }
            }
            ids
        })
        .unwrap_or_default();
        for id in offered {
            let class = bunko_core::engines::engine(&id)
                .map(|e| e.class)
                .or_else(|| bunko_core::engines::detector(&id).map(|d| d.class));
            if let Some(c) = class {
                out.push(c);
            }
        }
        let mut seen = Vec::new();
        out.retain(|c| {
            let new = !seen.contains(c);
            seen.push(*c);
            new
        });
        out
    }

    /// The scheduler's run order and the rates it was decided from, in one request.
    fn run_order(&self, _config: &Config) -> RunOrderFacts {
        ask(self, |s| s.run_order_view())
            .map(|v| RunOrderFacts {
                rates: v.rates.as_ref().clone(),
                decided: Some((v.ids, v.reason)),
            })
            .unwrap_or_default()
    }

    /// This server (while it does OCR) and every connected processor: the memory each
    /// reported, and whether it has a card that runs models. This server's memory is
    /// read here when its own OCR has not reported yet.
    fn machine_memory(&self, config: &Config) -> Vec<(String, MachineMemory)> {
        let local = config.processes_locally(self.has_local());
        let mut out = ask(self, move |s| {
            s.machines
                .values()
                .filter(|m| m.connected() && (!m.local || local))
                .map(|m| {
                    let has_card = m
                        .catalog
                        .devices
                        .iter()
                        .any(|d| d.id.starts_with("gpu:") && !d.formats.is_empty());
                    let who = if m.local {
                        "this computer".to_string()
                    } else {
                        m.name.clone()
                    };
                    let ram_mb = m.host.memory_mb.or_else(|| {
                        m.local
                            .then(bunko_core::engines::system_memory_mb)
                            .flatten()
                    });
                    (
                        who,
                        MachineMemory {
                            ram_mb,
                            card_mb: m.host.gpu_memory_mb,
                            has_card,
                        },
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        if local && !out.iter().any(|(who, _)| who == "this computer") {
            out.insert(
                0,
                (
                    "this computer".to_string(),
                    MachineMemory {
                        ram_mb: bunko_core::engines::system_memory_mb(),
                        card_mb: None,
                        has_card: false,
                    },
                ),
            );
        }
        out
    }

    /// `/api/ocr/upgrade` (GET census), `/api/ocr/upgrade/<volume>` (POST: upgrade that
    /// volume now). `/api/ocr/upgrade/<volume>/revert` is gone (410).
    fn other(
        &self,
        _config: &Config,
        method: &Method,
        path: &[&str],
        _query: &str,
        body: &Value,
    ) -> Option<Result<(u16, Value), OcrError>> {
        // `POST /api/ocr/failures/retry` (`{"volume": "<series>/<volume>.cbz"}`, or no
        // volume: every one): drop the failure records, so those volumes are tried again
        // at once, parked or not (a failure of the volume itself waits for an archive or
        // release change otherwise). With a volume, the OCR results the cloud library
        // refused for good there are released too: that OCR runs again. `cleared` is null
        // when the scheduler did not answer in time (the retry may still be done).
        if path == ["ocr", "failures", "retry"] {
            if *method != Method::POST {
                return Some(Err(OcrError::not_found()));
            }
            let volume = body
                .get("volume")
                .and_then(Value::as_str)
                .map(str::to_string);
            let cleared = match ask(self, move |s| s.retry_failed(volume.as_deref())) {
                Some(Ok(n)) => n,
                Some(Err(e)) => {
                    return Some(Err(OcrError::new(
                        500,
                        format!("the refused results could not be released: {e}"),
                    )));
                }
                None => return Some(Ok((200, json!({"success": true, "cleared": null})))),
            };
            return Some(Ok((200, json!({"success": true, "cleared": cleared}))));
        }
        // 0.7: `GET /api/ocr/install` (where this server's background OCR backend
        // install stands) and `POST /api/ocr/install` (start it, or retry a failed one).
        if path == ["ocr", "install"] {
            return Some(match *method {
                Method::GET => Ok((200, json!({"install": self.install_view()}))),
                Method::POST => match self.start_install() {
                    Ok(running) => Ok((
                        202,
                        json!({"success": true, "installing": running, "install": self.install_view()}),
                    )),
                    Err(e) => Err(OcrError::new(409, e)),
                },
                _ => Err(OcrError::not_found()),
            });
        }
        if path.len() < 2 || path[0] != "ocr" || path[1] != "upgrade" {
            return None;
        }
        let up = self.upgrade().clone();
        if path.len() == 2 {
            if *method != Method::GET {
                return Some(Err(OcrError::not_found()));
            }
            return Some(Ok((200, up.census())));
        }
        if *method != Method::POST {
            return Some(Err(OcrError::not_found()));
        }
        if path.last() == Some(&"revert") {
            return Some(Err(OcrError::new(
                410,
                "there is no revert: an upgrade replaces the main OCR file outright (on a cloud library the old file is in the provider's trash)",
            )));
        }
        let rel: String = path[2..]
            .iter()
            .map(|p| {
                percent_encoding::percent_decode_str(p)
                    .decode_utf8_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
            .join("/");
        let rel = if rel.to_lowercase().ends_with(".cbz") {
            rel
        } else {
            format!("{rel}.cbz")
        };
        // Every part one plain component: on Windows `C:x` or `\\server\x` would make
        // the join below REPLACE the library path, and `a\..\b` would climb out.
        if rel.split('/').any(|p| p == ".." || p.is_empty())
            || !std::path::Path::new(&rel)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Some(Err(OcrError::new(400, "not a volume of the library")));
        }
        // In the library's spelling, whatever case the request has (as DAV paths).
        let library = self.core().layout.library();
        let rel = bunko_dav::LibraryPathCanonicalizer::new(&library).canonicalize(&rel, None);
        let cbz = library.join(&rel);
        if !bunko_store::fs::is_file(&cbz) {
            return Some(Err(OcrError::new(404, "no such volume")));
        }
        let verdict = up.judge(&cbz, &rel).1;
        let answer = match verdict {
            super::upgrade::Verdict::Ready(layer) => match up.direct_replace(&cbz, &layer) {
                Ok(_) => json!({"success": true, "mode": "direct"}),
                Err(e) => return Some(Err(OcrError::new(409, e))),
            },
            super::upgrade::Verdict::NeedsOcr => {
                self.archive_arrived(&cbz);
                json!({"success": true, "mode": "generated"})
            }
            super::upgrade::Verdict::SkippedMissingPages => {
                return Some(Err(OcrError::new(
                    409,
                    "the archive is missing pages its sidecar names; replace it with a whole volume first",
                )));
            }
            super::upgrade::Verdict::Edited => {
                return Some(Err(OcrError::new(
                    409,
                    "a reader marked this OCR file edited; Bunko never replaces it",
                )));
            }
            super::upgrade::Verdict::Current => json!({"success": true, "mode": "current"}),
        };
        Some(Ok((200, answer)))
    }
}

impl Scheduler {
    pub fn bump_page_pub(&mut self) {
        self.bump_page();
    }
}
