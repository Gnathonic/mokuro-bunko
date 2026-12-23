//! The OCR half of the admin panel (spec ocr-generations-bench §8, db-auth-admin §18.8,
//! web-frontend-contract §5.8 "Settings > OCR Generations").
//!
//! The HTTP side (routing, body parsing, the config lock, saving `ocr.generations`, the
//! generic validation 0.5.2 did before reaching its OCR objects) lives here; everything
//! that needs the scheduler, processors, device probes or benchmarks goes through
//! [`OcrAdmin`]. [`NoOcr`] answers for a process that runs no OCR at all, with the
//! shapes 0.5.2 sent when it had no OCR control, so the panel renders and degrades.
//!
//! The helpers [`catalog`], [`generation_entry`], [`stage_rows`] and [`default_devices`]
//! build the registry-derived JSON from `bunko_core::engines`; a real implementation can
//! start from them and fill in what only it knows (counts, benches, processors).
//! Engines removed in 0.7 are never offered; a config row still naming one is shown with
//! its `retired` reason.

use ::http::Method;
use bunko_core::Config;
use bunko_core::engines::{self, Road};
use bunko_core::generations::{self, Generation, GenerationError, ParsedGenerations};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// One machine's measured speed of each row, as the preset panel shows it: its
/// benchmark where the profile accepts it, else its measured processing rate
/// ([`crate::ocr::sched::run_order`]). `machine` is the
/// processor's name, `local` for this server's own OCR. The scheduler's run order and
/// the admin panel read the same list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MachineRates {
    pub machine: String,
    pub local: bool,
    /// Not connected now: what its profile remembers.
    pub remembered: bool,
    pub rates: HashMap<String, RowRate>,
}

/// One row's measured speed on one machine, in pages a second, unrounded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowRate {
    pub pages_per_second: f64,
    pub basis: RateBasis,
}

/// [`OcrAdmin::run_order`]: the rates and the decision made from them, together.
#[derive(Debug, Clone, Default)]
pub struct RunOrderFacts {
    pub rates: Vec<MachineRates>,
    /// The runnable rows' ids in the order they run, and why (None: no scheduler).
    pub decided: Option<(Vec<String>, bunko_core::presets::RunOrderReason)>,
}

/// Where a [`RowRate`] comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateBasis {
    /// The machine's benchmark of the row, where its profile accepts it.
    Benchmark,
    /// The machine's measured processing rate of the row.
    Processing,
}

impl RowRate {
    pub fn benchmark(pages_per_second: f64) -> RowRate {
        RowRate {
            pages_per_second,
            basis: RateBasis::Benchmark,
        }
    }
    pub fn processing(pages_per_second: f64) -> RowRate {
        RowRate {
            pages_per_second,
            basis: RateBasis::Processing,
        }
    }
    /// A finite rate above 0: anything else is no measurement.
    pub fn usable(&self) -> Option<f64> {
        Some(self.pages_per_second).filter(|r| r.is_finite() && *r > 0.0)
    }
}

/// An OCR endpoint's refusal: the status and the whole JSON body (`{"error", ...}`;
/// generation errors also carry `row` and `field`).
#[derive(Debug, Clone, PartialEq)]
pub struct OcrError {
    pub status: u16,
    pub body: Value,
}

impl OcrError {
    /// `{"error": message}`.
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        OcrError {
            status,
            body: json!({"error": message.into()}),
        }
    }

    /// `{"error", "row", "field"}` (the generations editor puts the message on that row).
    pub fn at(
        status: u16,
        message: impl Into<String>,
        row: Option<usize>,
        field: Option<&str>,
    ) -> Self {
        OcrError {
            status,
            body: json!({"error": message.into(), "row": row, "field": field}),
        }
    }

    /// `404 {"error": "API endpoint not found"}`: what a server without the feature says
    /// (the page hides benchmark controls on a 404 for a real row).
    pub fn not_found() -> Self {
        OcrError::new(404, "API endpoint not found")
    }

    /// `400 {"error": "no processor called 'x' is known"}`.
    pub fn unknown_processor(name: &str) -> Self {
        OcrError::new(
            400,
            format!(
                "no processor called {} is known",
                bunko_db::pyfmt::repr_str(name)
            ),
        )
    }
}

impl From<GenerationError> for OcrError {
    fn from(e: GenerationError) -> Self {
        OcrError::at(400, e.message, e.row, e.field)
    }
}

/// `/api/ocr/generations/<key>/bench`, by method.
#[derive(Debug, Clone, PartialEq)]
pub enum BenchRequest {
    /// POST: `spec`/`pages` as sent (absent → None); `processor` defaults to `local`.
    Enqueue {
        spec: Option<Value>,
        pages: Option<Value>,
        processor: String,
    },
    /// GET `?processor=` (None → this server's own).
    Get { processor: Option<String> },
    /// DELETE `?processor=`.
    Cancel { processor: Option<String> },
}

/// What the admin panel asks of the OCR subsystem. Every method is synchronous and may
/// block (the HTTP side calls it from `spawn_blocking`); the `Config` passed in is a
/// snapshot of the live config. Returned values are the JSON bodies of the contracts in
/// spec ocr-generations-bench §8.
pub trait OcrAdmin: Send + Sync + 'static {
    /// `ocr_runtime` of `GET /api/settings` (also echoed after OCR settings changes).
    /// Must at least carry `available` and `local_processing`.
    fn runtime_status(&self, config: &Config) -> Value;

    /// `GET /api/processors`: `{processors, speed, failed_logins, last_disconnect,
    /// local_processing, processing_hold}`.
    fn processors(&self, config: &Config) -> Value;

    /// `GET /api/ocr/generations`: `{stats_pending, generations, catalog, processors,
    /// local_processing, autobench}`. Also the body of a successful PUT.
    fn generations_payload(&self, config: &Config) -> Value;

    /// `GET /api/ocr/generations/stats`: `{stats_pending: true}` or
    /// `{stats_pending: false, computed_at, generations: {id: {...}}}`.
    fn generation_stats(&self, config: &Config) -> Value;

    /// Validate a full replacement list (`PUT /api/ocr/generations`), against every
    /// machine's devices. The default is the registry-only check of `bunko_core`.
    fn parse_generations(
        &self,
        config: &Config,
        rows: &Value,
    ) -> Result<ParsedGenerations, GenerationError> {
        let _ = config;
        generations::parse_generation_list(rows)
    }

    /// Push saved OCR settings (generations, poll interval) into the running scheduler.
    /// Returns `{applied, installing, restart_required, reason}`; `None` means "nothing
    /// to push into" and the caller answers `restart_required: <changed>`.
    fn apply(&self, config: &Config) -> Option<Value>;

    /// `ocr.preset` was saved and the rows were not changed: the scheduler decides only
    /// its run order again. The default: nothing to tell.
    fn preset_changed(&self, config: &Config) {
        let _ = config;
    }

    /// Called from a blocking thread after OCR on this machine was turned off (through
    /// [`Self::apply`]): wait, bounded, until it has stopped (its sessions ended, its
    /// engine freed, its scratch swept), so that its files may go.
    fn wait_local_stopped(&self) {}

    /// Forget benchmarks and processor profiles of rows that no longer exist.
    fn prune(&self, known_ids: &[String]) {
        let _ = known_ids;
    }

    /// `POST /api/ocr/generations/derive`: `{road, stages}` for an unsaved spec, as this
    /// server (processor None) or the named processor would run it.
    fn derive(
        &self,
        config: &Config,
        spec: &Value,
        processor: Option<&str>,
    ) -> Result<Value, OcrError>;

    /// `PUT /api/ocr/generations/<id>/pools` after the generic checks (a processor is
    /// named, the row exists): unknown machine, `pools must be an object`, validation,
    /// storage. Returns `{"success": true, "pools": {...}}`.
    fn set_pools(
        &self,
        config: &Config,
        row: &Generation,
        processor: &str,
        pools: &Value,
    ) -> Result<Value, OcrError>;

    /// The bench endpoints: `(status, body)` (POST answers 202).
    fn bench(
        &self,
        config: &Config,
        key: &str,
        request: BenchRequest,
    ) -> Result<(u16, Value), OcrError>;

    /// `POST /api/ocr/devices/refresh`: `{"success": true, "devices": [...]}`.
    fn refresh_devices(&self) -> Value;

    /// `PUT /api/settings/queue` saved: the queue page's state must move.
    fn queue_changed(&self) {}

    /// The licence classes some machine of this library runs (the presets offer only
    /// layers of these). The default knows no machine and restricts nothing.
    fn license_classes(&self, config: &Config) -> Vec<engines::LicenseClass> {
        let _ = config;
        vec![
            engines::LicenseClass::Permissive,
            engines::LicenseClass::Gpl,
            engines::LicenseClass::NonCommercial,
        ]
    }

    /// The scheduler's run order as decided, from one request: each machine's measured
    /// speed of the rows (the snapshot it was decided from), and the order and its
    /// reason. The default: nothing measured, nothing decided.
    fn run_order(&self, config: &Config) -> RunOrderFacts {
        let _ = config;
        RunOrderFacts::default()
    }

    /// The memory of each machine that runs OCR for this library, by the name the
    /// panel gives it (`this computer`, a processor's name). The default: none known.
    fn machine_memory(&self, config: &Config) -> Vec<(String, engines::MachineMemory)> {
        let _ = config;
        Vec::new()
    }

    /// Any other `/api/ocr/...` path (`path` = the segments after `/api/`), so the OCR
    /// subsystem can add endpoints without touching the admin router. `None` → 404.
    fn other(
        &self,
        config: &Config,
        method: &Method,
        path: &[&str],
        query: &str,
        body: &Value,
    ) -> Option<Result<(u16, Value), OcrError>> {
        let _ = (config, method, path, query, body);
        None
    }
}

// --- registry-derived JSON ------------------------------------------------------------------

/// `catalog.devices` when nothing was probed: `auto` (resolving to the CPU) and `cpu`.
pub fn default_devices() -> Value {
    json!([{"id": "auto", "label": "Auto — CPU"}, {"id": "cpu", "label": "CPU"}])
}

fn precision_label(mode: &str) -> &'static str {
    match mode {
        engines::MODE_ACCURACY => "Auto: accuracy",
        engines::MODE_BALANCED => "Auto: balanced",
        engines::MODE_SPEED => "Auto: speed",
        engines::PRECISION_FP32 => "fp32 only",
        engines::PRECISION_BF16 => "bf16 only (cards that support it)",
        engines::PRECISION_FP16 => "fp16 only (GPUs)",
        _ => "",
    }
}

/// The 0.5.2 `GENERATION_NAME_RE` source the page builds its name check from.
pub const NAME_PATTERN: &str = "^[a-z0-9][a-z0-9-]{0,31}$";

/// `catalog`: what a row may be set to: the registry's engines and detectors, each with
/// its weights' licence and licence class (a processor built without that class's
/// feature does not offer it). The 0.5.2 flags for the mokuro engine (`monolithic`,
/// `served`, `own_environment`) are always false and kept because `admin.js` reads them.
pub fn catalog(devices: Value) -> Value {
    let engines: Vec<Value> = engines::ENGINES
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "label": e.label,
                "license": e.license,
                "license_class": e.class.as_str(),
                "reads_blocks": e.blocks,
                "monolithic": false,
                "served": false,
                "own_environment": false,
                "own_detector": e.detector,
                "patch_budget": e.patch_budget,
                "precision": e.precision,
                "precision_modes": engines::engine_modes(e.id),
                "devices": if e.cpu_only() { json!(["cpu"]) } else { json!("any") },
                "cpu_note": (!e.cpu_note.is_empty()).then_some(e.cpu_note),
            })
        })
        .collect();
    let detectors: Vec<Value> = engines::DETECTORS
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "label": d.label,
                "license": d.license,
                "license_class": d.class.as_str(),
                "line_level": d.line_level,
                "devices": if d.cpu_only_reason.is_empty() { json!("any") } else { json!(["cpu"]) },
            })
        })
        .collect();
    json!({
        "engines": engines,
        "detectors": detectors,
        "devices": devices,
        "patch_budgets": engines::PATCH_BUDGETS,
        "precision_modes": engines::PRECISION_MODES.iter().map(|m| json!({"id": m, "label": precision_label(m)})).collect::<Vec<_>>(),
        "precision_default": engines::DEFAULT_PRECISION_MODE,
        "name_pattern": NAME_PATTERN,
        "reserved_names": generations::RESERVED_NAMES,
        "reserved_prefixes": generations::RESERVED_PREFIXES,
    })
}

/// The stage names `STAGE_GRAPHS` declares (kept verbatim from 0.5.2).
fn stage_name(road: Road, key: &str) -> &'static str {
    match (road, key) {
        (_, engines::STAGE_DETECT) => "detect + CTC read",
        (Road::Line, engines::STAGE_LAYOUT) => "layout + dump",
        (Road::Reconciled, engines::STAGE_ENGINE) => "engine read + reconcile",
        (Road::Reconciled, engines::STAGE_POST) => "layout + dump",
        _ => "",
    }
}

/// Why a model stage may not leave the CPU, from the registry (0.5.2 `stage_lock_reason`
/// without the host's onnxruntime facts).
pub fn stage_lock_reason(row: &Generation, key: &str) -> Option<String> {
    let engine = row.engine_spec()?;
    let road = engine.road();
    if !road.device_stage_keys().contains(&key) {
        return None;
    }
    let text = if key == engines::STAGE_ENGINE {
        engine.cpu_only_reason
    } else if engine.detector.is_some() && !engine.cpu_only_reason.is_empty() {
        // The engine brings its own detector: its reason is the engine's.
        engine.cpu_only_reason
    } else {
        engines::detector(row.effective_detector())
            .map(|d| d.cpu_only_reason)
            .unwrap_or("")
    };
    (!text.is_empty()).then(|| text.to_string())
}

fn device_short(device: &str) -> String {
    match device {
        "cpu" => "CPU".into(),
        d => match d.strip_prefix("gpu:") {
            Some(i) => format!("GPU {i}"),
            None => d.to_string(),
        },
    }
}

/// What `auto` places a model stage on, given a device list: the `auto` entry's own
/// `resolves` when the caller worked it out (this server's first card while its OCR
/// runs), else the list's first card (a processor's own list), else the CPU. The engines
/// place an automatic stage on the first GPU (`runtime::place_runnable`).
pub fn auto_device(devices: &Value) -> String {
    let list = devices.as_array().map(Vec::as_slice).unwrap_or_default();
    let id_of = |d: &Value| d.get("id").and_then(Value::as_str).map(str::to_string);
    if let Some(r) = list
        .iter()
        .find(|d| d.get("id").and_then(Value::as_str) == Some("auto"))
        .and_then(|d| d.get("resolves"))
        .and_then(Value::as_str)
    {
        return r.to_string();
    }
    list.iter()
        // A card that reports no formats runs no model (as the claim reads it).
        .filter(|d| {
            d.get("formats")
                .and_then(Value::as_array)
                .is_none_or(|f| !f.is_empty())
        })
        .filter_map(id_of)
        .find(|id| id.starts_with("gpu:"))
        .unwrap_or_else(|| "cpu".into())
}

/// `stages[]` of a row as the registry and the device list describe it: keys, names,
/// which stages take a device and which are locked to the CPU, and where `auto` puts
/// each ([`auto_device`]). With no host facts (`NoOcr`) the list holds no card, so
/// `auto` reads as the CPU; the derived widths/capacities are unknown (null).
pub fn stage_rows(row: &Generation, devices: &Value) -> Vec<Value> {
    let Some(road) = row.road() else {
        return vec![];
    };
    let ids: Vec<String> = devices
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|d| d.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let auto = auto_device(devices);
    let label_of = |id: &str| -> String {
        devices
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|d| d.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|d| d.get("label").and_then(Value::as_str))
            .map(str::to_string)
            .unwrap_or_else(|| device_short(id))
    };
    road.stage_keys()
        .iter()
        .map(|key| {
            let takes_device = road.device_stage_keys().contains(key);
            let locked = stage_lock_reason(row, key);
            let allowed: Vec<String> = if !takes_device {
                vec![]
            } else if locked.is_some() {
                vec!["auto".into(), "cpu".into()]
            } else {
                ids.clone()
            };
            let device = match row.pools.stage_device.get(*key).map(String::as_str) {
                _ if !takes_device || locked.is_some() => "cpu".to_string(),
                Some(d) if !d.is_empty() && d != "auto" => d.to_string(),
                _ => auto.clone(),
            };
            let options: Vec<Value> = allowed
                .iter()
                .map(|id| {
                    let label = if id == "auto" {
                        // What it resolves to here: a locked stage stays on the CPU.
                        let to = if locked.is_some() {
                            "cpu"
                        } else {
                            auto.as_str()
                        };
                        format!("Auto → {}", device_short(to))
                    } else {
                        label_of(id)
                    };
                    json!({"id": id, "label": label})
                })
                .collect();
            // The engine stage of an engine that runs on the CPU but is slow there
            // (paddle-manga): the note the page shows when the CPU is picked for it.
            let cpu_note = (*key == engines::STAGE_ENGINE && allowed.iter().any(|d| d == "cpu"))
                .then(|| row.engine_spec())
                .flatten()
                .map(|e| e.cpu_note)
                .filter(|n| !n.is_empty());
            let means = if *key == engines::STAGE_ENGINE && device.starts_with("gpu") {
                "copies"
            } else {
                "pool"
            };
            json!({
                "key": key,
                "name": stage_name(road, key),
                "device": device,
                "max_workers": null,
                "derived_workers": null,
                "derived_capacity": null,
                "devices_allowed": allowed,
                "device_options": options,
                "device_locked_reason": locked,
                "device_cpu_note": cpu_note,
                "workers_means": means,
            })
        })
        .collect()
}

/// One `generations[]` entry with everything the registry can derive, in 0.5.2's key
/// order; counts, benches and per-machine data are null/empty for the caller to fill in.
/// Adds `retired` (new in 0.7): why the row no longer runs, or null.
pub fn generation_entry(row: &Generation, devices: &Value) -> Map<String, Value> {
    let mut entry = match row.to_value() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    entry.entry("detector").or_insert(Value::Null);
    let spec = row.engine_spec().filter(|_| row.retired.is_none());
    let mut put = |k: &str, v: Value| {
        entry.insert(k.to_string(), v);
    };
    // A row retired from primary: the bare files it left (`files_suffix`).
    put("sidecar", json!(format!("<Volume>{}", row.files_suffix())));
    put(
        "effective_detector",
        if spec.is_some() {
            json!(row.effective_detector())
        } else {
            Value::Null
        },
    );
    put(
        "detector_locked",
        json!(spec.is_none_or(|e| e.detector.is_some())),
    );
    put(
        "patch_budget_applies",
        json!(spec.is_some() && row.patch_budget_applies()),
    );
    put(
        "precision_applies",
        json!(spec.is_some() && row.precision_applies()),
    );
    put(
        "road",
        spec.map(|e| json!(e.road().as_str()))
            .unwrap_or(Value::Null),
    );
    put(
        "stages",
        json!(if spec.is_some() {
            stage_rows(row, devices)
        } else {
            vec![]
        }),
    );
    put("volumes_done", Value::Null);
    put("volumes_total", Value::Null);
    put("congestion", Value::Null);
    put("processor_stages", json!({}));
    put("volumes_skipped", json!(0));
    put("volumes_by_machine", json!({}));
    put("bench", Value::Null);
    if spec.is_some() && row.precision_applies() {
        put("precision", json!(row.precision));
        put("precision_on", json!({}));
    }
    put("precision_hold", Value::Null);
    put("configured", json!(!row.pools.is_empty()));
    put("local_pools", Value::Null);
    put("local_bench", Value::Null);
    put("local_runs", Value::Null);
    put("processor_pools", json!({}));
    put("processor_bench", json!({}));
    put("processor_runs", json!({}));
    put("processor_congestion", json!({}));
    put("retired", json!(row.retired));
    entry
}

// --- NoOcr ---------------------------------------------------------------------------------

/// The admin side of a process that runs no OCR at all (the lite build before an OCR
/// scheduler is wired in): the generations list is still viewable and editable (it is
/// config), and every OCR-only feature answers the way 0.5.2 did without OCR control.
#[derive(Debug, Clone, Default)]
pub struct NoOcr;

/// Shown as the OCR environment hint when this process runs no OCR.
pub const NO_OCR_HINT: &str =
    "This server process runs no OCR itself; volumes are read by processors connected to it.";

impl OcrAdmin for NoOcr {
    fn runtime_status(&self, config: &Config) -> Value {
        json!({
            "available": false,
            "launch_only": true,
            "configured_backend": config.ocr.backend,
            "local_processing": false,
            "generations": config.ocr.generations.iter().map(Generation::to_value).collect::<Vec<_>>(),
            "detectors": [],
            "supported_backends": [],
            "cli_hint": NO_OCR_HINT,
            "driver_hint": "",
        })
    }

    fn processors(&self, _config: &Config) -> Value {
        json!({
            "processors": [],
            "failed_logins": [],
            "last_disconnect": null,
            "local_processing": false,
            "processing_hold": null,
            "speed": [],
        })
    }

    fn generations_payload(&self, config: &Config) -> Value {
        let devices = default_devices();
        let rows: Vec<Value> = config
            .ocr
            .generations
            .iter()
            .map(|g| Value::Object(generation_entry(g, &devices)))
            .collect();
        json!({
            "stats_pending": false,
            "generations": rows,
            "catalog": catalog(devices),
            "processors": [],
            "local_processing": false,
            "autobench": config.ocr.autobench,
        })
    }

    fn generation_stats(&self, config: &Config) -> Value {
        let generations: Map<String, Value> = config
            .ocr
            .generations
            .iter()
            .map(|g| {
                (g.id.clone(), json!({"volumes_done": null, "volumes_total": null, "volumes_skipped": 0, "volumes_by_machine": {}}))
            })
            .collect();
        json!({"stats_pending": false, "computed_at": crate::ops::dyndns::utc_stamp(), "generations": generations})
    }

    fn apply(&self, _config: &Config) -> Option<Value> {
        Some(json!({
            "applied": false,
            "installing": false,
            "restart_required": false,
            "reason": "Saved. This server process runs no OCR itself, so there is nothing to restart.",
        }))
    }

    fn derive(
        &self,
        _config: &Config,
        spec: &Value,
        processor: Option<&str>,
    ) -> Result<Value, OcrError> {
        if let Some(name) = processor {
            return Err(OcrError::unknown_processor(name));
        }
        let row = generations::parse_bench_spec(spec)?;
        let road = row.road().map(|r| r.as_str());
        Ok(json!({"road": road, "stages": stage_rows(&row, &default_devices())}))
    }

    fn set_pools(
        &self,
        _config: &Config,
        _row: &Generation,
        processor: &str,
        _pools: &Value,
    ) -> Result<Value, OcrError> {
        Err(OcrError::unknown_processor(processor))
    }

    fn bench(
        &self,
        _config: &Config,
        _key: &str,
        _request: BenchRequest,
    ) -> Result<(u16, Value), OcrError> {
        Err(OcrError::not_found())
    }

    fn refresh_devices(&self) -> Value {
        json!({"success": true, "devices": default_devices()})
    }
}

// --- HTTP ------------------------------------------------------------------------------------

pub(super) mod http {
    use super::{BenchRequest, OcrError};
    use crate::admin::settings::{default_outcome, merge};
    use crate::admin::{
        AdminState, ApiRequest, blocking, error, json_response, not_found, ok, parse_qs,
        save_config,
    };
    use axum::response::Response;
    use bunko_core::Config;
    use serde_json::{Map, Value, json};

    fn respond(r: Result<(u16, Value), OcrError>) -> Response {
        match r {
            Ok((status, body)) => json_response(status, &body),
            Err(e) => json_response(e.status, &e.body),
        }
    }

    fn snapshot(s: &AdminState) -> Config {
        s.core().config.read().clone()
    }

    /// Run `f(ocr, config snapshot)` off the async workers.
    async fn with_ocr<T: Send + 'static>(
        s: &AdminState,
        f: impl FnOnce(&dyn super::OcrAdmin, &Config) -> T + Send + 'static,
    ) -> Result<T, Response> {
        let ocr = s.ocr();
        let cfg = snapshot(s);
        blocking(move || f(ocr.as_ref(), &cfg)).await
    }

    pub async fn processors(s: &AdminState) -> Response {
        with_ocr(s, |o, c| o.processors(c))
            .await
            .map(ok)
            .unwrap_or_else(|r| r)
    }

    pub async fn list(s: &AdminState) -> Response {
        with_ocr(s, |o, c| {
            let mut body = match o.generations_payload(c) {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            crate::admin::presets::merge_payload(&mut body, o, c);
            Value::Object(body)
        })
        .await
        .map(ok)
        .unwrap_or_else(|r| r)
    }

    pub async fn stats(s: &AdminState) -> Response {
        with_ocr(s, |o, c| o.generation_stats(c))
            .await
            .map(ok)
            .unwrap_or_else(|r| r)
    }

    pub async fn refresh_devices(s: &AdminState) -> Response {
        with_ocr(s, |o, _| o.refresh_devices())
            .await
            .map(ok)
            .unwrap_or_else(|r| r)
    }

    /// Python `str(value)` for an id in a message.
    fn id_text(v: &Value) -> String {
        match v {
            Value::String(s) => s.clone(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            other => other.to_string(),
        }
    }

    /// `PUT /api/ocr/generations`: the whole list, in its configured order.
    pub async fn replace(s: &AdminState, req: &ApiRequest) -> Response {
        let data = match &req.body {
            Ok(d) => d.clone(),
            Err(e) => return json_response(400, &json!({"error": e, "row": null, "field": null})),
        };
        let Some(rows) = data.get("generations").cloned() else {
            return json_response(
                400,
                &json!({"error": "generations is required (a list of rows, in their configured order)", "row": null, "field": null}),
            );
        };
        let s2 = s.clone();
        blocking(move || {
            let ocr = s2.ocr();
            let _guard = s2.config_lock.lock();
            let current = snapshot(&s2);
            if let Some(list) = rows.as_array() {
                for (index, row) in list.iter().enumerate() {
                    let Some(raw_id) = row.as_object().and_then(|r| r.get("id")) else { continue };
                    if raw_id.is_null() {
                        continue;
                    }
                    let text = id_text(raw_id);
                    let id = bunko_db::pyfmt::strip(&text);
                    if id.is_empty() {
                        continue;
                    }
                    if !current.ocr.generations.iter().any(|g| g.id == id) {
                        return json_response(
                            400,
                            &json!({
                                "error": format!(
                                    "ocr.generations[{index}]: id {} is not a generation this server knows; leave id out for a new row",
                                    bunko_db::pyfmt::repr_str(&text)
                                ),
                                "row": index,
                                "field": "id",
                            }),
                        );
                    }
                }
            }
            let parsed = match ocr.parse_generations(&current, &rows) {
                Ok(p) => p,
                Err(e) => {
                    let e = OcrError::from(e);
                    return json_response(e.status, &e.body);
                }
            };
            let as_values = |g: &[bunko_core::generations::Generation]| g.iter().map(|r| r.to_value()).collect::<Vec<_>>();
            let changed = as_values(&parsed.rows) != as_values(&current.ocr.generations);
            // A list edited by hand is no preset's any more (a pools edit leaves it be).
            let hand = bunko_core::presets::hand_edited(&current.ocr.generations, &parsed.rows);
            {
                let mut cfg = s2.core().config.write();
                cfg.ocr.generations = parsed.rows;
                if hand {
                    cfg.ocr.preset = bunko_core::presets::CUSTOM.to_string();
                }
            }
            if let Err(r) = save_config(&s2) {
                return r;
            }
            let saved = snapshot(&s2);
            let outcome = if changed { ocr.apply(&saved).unwrap_or_else(|| default_outcome(true)) } else { default_outcome(false) };
            if changed {
                let ids: Vec<String> = saved.ocr.generations.iter().map(|g| g.id.clone()).collect();
                ocr.prune(&ids);
            }
            let mut body = Map::new();
            body.insert("success".into(), json!(true));
            merge(&mut body, ocr.generations_payload(&saved));
            merge(&mut body, outcome);
            body.insert("ocr_runtime".into(), ocr.runtime_status(&saved));
            crate::admin::presets::merge_payload(&mut body, ocr.as_ref(), &saved);
            ok(Value::Object(body))
        })
        .await
        .unwrap_or_else(|r| r)
    }

    /// A processor named in a body: a non-empty string other than `local`.
    fn named_processor(v: Option<&Value>) -> Option<String> {
        v.and_then(Value::as_str)
            .filter(|n| !n.is_empty() && *n != "local")
            .map(str::to_string)
    }

    pub async fn derive(s: &AdminState, req: &ApiRequest) -> Response {
        let data = match req.json() {
            Ok(d) => d.clone(),
            Err(r) => return r,
        };
        let spec = data.get("spec").cloned().unwrap_or(Value::Null);
        let processor = named_processor(data.get("processor"));
        with_ocr(s, move |o, c| {
            o.derive(c, &spec, processor.as_deref()).map(|v| (200, v))
        })
        .await
        .map(respond)
        .unwrap_or_else(|r| r)
    }

    pub async fn pools(s: &AdminState, req: &ApiRequest, generation_id: &str) -> Response {
        let data = match req.json() {
            Ok(d) => d.clone(),
            Err(r) => return r,
        };
        let Some(processor) = named_processor(data.get("processor")) else {
            return error(400, "processor must name a processor");
        };
        let id = generation_id.to_string();
        let pools = data.get("pools").cloned().unwrap_or(Value::Null);
        with_ocr(s, move |o, c| {
            let Some(row) = c.ocr.generations.iter().find(|g| g.id == id) else {
                return Err(OcrError::new(
                    400,
                    format!("there is no generation {}", bunko_db::pyfmt::repr_str(&id)),
                ));
            };
            o.set_pools(c, row, &processor, &pools).map(|v| (200, v))
        })
        .await
        .map(respond)
        .unwrap_or_else(|r| r)
    }

    pub async fn bench(s: &AdminState, req: &ApiRequest, key: &str) -> Response {
        let query = parse_qs(&req.query);
        // `?processor=`: the first value as given (0.5.2 did not strip it).
        let asked = query
            .iter()
            .find(|(k, _)| k == "processor")
            .map(|(_, v)| v.clone());
        let request = match req.method.as_str() {
            "POST" => {
                // A body that will not parse is treated as `{}` (0.5.2).
                let body = req.body.clone().unwrap_or_default();
                let processor = match body.get("processor") {
                    None => "local".to_string(),
                    Some(v) if !bunko_db::pyfmt::truthy(v) => "local".to_string(),
                    Some(Value::String(p)) => p.clone(),
                    Some(other) => other.to_string(),
                };
                BenchRequest::Enqueue {
                    spec: body.get("spec").cloned(),
                    pages: body.get("pages").cloned(),
                    processor,
                }
            }
            "GET" => BenchRequest::Get { processor: asked },
            "DELETE" => BenchRequest::Cancel { processor: asked },
            _ => return not_found(),
        };
        let key = key.to_string();
        with_ocr(s, move |o, c| o.bench(c, &key, request))
            .await
            .map(respond)
            .unwrap_or_else(|r| r)
    }

    pub async fn other(s: &AdminState, req: &ApiRequest, path: &[&str]) -> Response {
        let method = req.method.clone();
        let query = req.query.clone();
        let body = Value::Object(req.body.clone().unwrap_or_default());
        let path: Vec<String> = path.iter().map(|p| p.to_string()).collect();
        match with_ocr(s, move |o, c| {
            let segs: Vec<&str> = path.iter().map(String::as_str).collect();
            o.other(c, &method, &segs, &query, &body)
        })
        .await
        {
            Ok(Some(r)) => respond(r),
            Ok(None) => not_found(),
            Err(r) => r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_offers_only_shipped_components() {
        let c = catalog(default_devices());
        let engines: Vec<&str> = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            engines,
            [
                "hayai-nova",
                "paddle-manga",
                "ppocr-manga",
                "charspot-small",
                "nar-small"
            ]
        );
        let detectors: Vec<&str> = c["detectors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(detectors, ["ppocr-manga", "ctd-lines", "animetext-blocks"]);
        // The block detector goes with the engines that read blocks, and no others.
        assert_eq!(c["detectors"][2]["line_level"], json!(false));
        assert_eq!(c["detectors"][2]["license"], json!("GPL-3.0"));
        let readers: Vec<&str> = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["reads_blocks"] == json!(true))
            .map(|e| e["id"].as_str().unwrap())
            .collect();
        assert_eq!(readers, ["paddle-manga", "charspot-small", "nar-small"]);
        // Each entry says what its weights are licensed as: the default stack is
        // permissive, the text-box recognizers are non-commercial, ctd's weights GPL.
        for e in &c["engines"].as_array().unwrap()[..3] {
            assert_eq!(e["license"], json!("Apache-2.0"), "{e}");
            assert_eq!(e["license_class"], json!("permissive"), "{e}");
        }
        for e in &c["engines"].as_array().unwrap()[3..] {
            assert_eq!(e["license"], json!("CC-BY-NC-SA-4.0"), "{e}");
            assert_eq!(e["license_class"], json!("non-commercial"), "{e}");
        }
        // charspot-small and nar-small read on the CPU and on a GPU (the libtorch route).
        assert_eq!(c["engines"][3]["devices"], json!("any"));
        assert_eq!(c["engines"][4]["devices"], json!("any"));
        assert_eq!(c["detectors"][0]["license_class"], json!("permissive"));
        assert_eq!(c["detectors"][1]["license"], json!("GPL-3.0"));
        assert_eq!(c["detectors"][1]["license_class"], json!("gpl"));
        assert_eq!(c["engines"][2]["precision_modes"], json!([]));
        assert_eq!(c["engines"][2]["devices"], json!(["cpu"]));
        assert_eq!(c["engines"][0]["devices"], json!("any"));
        assert_eq!(c["name_pattern"], json!(NAME_PATTERN));
    }

    #[test]
    fn nar_offers_no_bf16_mode() {
        let c = catalog(default_devices());
        let nar = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "nar-small")
            .unwrap();
        assert_eq!(
            nar["precision_modes"],
            json!([
                "auto-accuracy",
                "auto-balanced",
                "auto-speed",
                "fp32",
                "fp16"
            ])
        );
        let cs = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "charspot-small")
            .unwrap();
        assert_eq!(cs["precision_modes"], json!([]));
    }

    /// nar-small may be put on any device (its libtorch GPU route), with no CPU note.
    #[test]
    fn the_catalog_offers_nar_small_any_device() {
        let c = catalog(default_devices());
        let nar = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "nar-small")
            .unwrap();
        assert_eq!(nar["devices"], json!("any"));
        assert_eq!(nar["cpu_note"], Value::Null);
    }

    /// So may charspot-small (its libtorch GPU route), with no CPU note.
    #[test]
    fn the_catalog_offers_charspot_small_any_device() {
        let c = catalog(default_devices());
        let cs = c["engines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == "charspot-small")
            .unwrap();
        assert_eq!(cs["devices"], json!("any"));
        assert_eq!(cs["cpu_note"], Value::Null); // an empty note is dropped
    }

    /// AnimeText may be put on any device (its libtorch GPU route); the line detectors
    /// stay on the CPU.
    #[test]
    fn animetext_may_take_any_device() {
        let c = catalog(default_devices());
        let devices = |id: &str| {
            c["detectors"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == id)
                .unwrap()["devices"]
                .clone()
        };
        assert_eq!(devices("animetext-blocks"), json!("any"));
        assert_eq!(devices("ppocr-manga"), json!(["cpu"]));
        assert_eq!(devices("ctd-lines"), json!(["cpu"]));
    }

    #[test]
    fn entry_of_default_row() {
        let row = generations::default_generation("g-1");
        let e = generation_entry(&row, &default_devices());
        assert_eq!(e["sidecar"], json!("<Volume>.mokuro"));
        assert_eq!(e["road"], json!("reconciled"));
        assert_eq!(e["detector_locked"], json!(false));
        assert_eq!(e["retired"], Value::Null);
        let stages = e["stages"].as_array().unwrap();
        let keys: Vec<&str> = stages.iter().map(|s| s["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["detect", "engine", "post"]);
        assert_eq!(
            stages[0]["device_locked_reason"],
            json!("the PP-OCRv6 detector runs on the CPU")
        );
        assert_eq!(stages[1]["devices_allowed"], json!(["auto", "cpu"]));
        assert_eq!(stages[2]["devices_allowed"], json!([]));
        let first: Vec<&String> = e.keys().take(4).collect();
        assert_eq!(first, ["id", "name", "primary", "enabled"]);
    }

    /// paddle-manga runs on the CPU, with a note wherever the CPU is picked for it: in
    /// the catalog and on its engine stage when that stage may take the CPU.
    #[test]
    fn paddle_manga_carries_its_cpu_note() {
        let c = catalog(default_devices());
        assert_eq!(c["engines"][1]["id"], json!("paddle-manga"));
        assert_eq!(c["engines"][1]["devices"], json!("any"));
        let note = c["engines"][1]["cpu_note"].as_str().unwrap();
        assert!(
            note.contains("slow") && note.contains("3.6 GB") && note.contains("hayai-nova"),
            "{note}"
        );
        assert_eq!(c["engines"][0]["cpu_note"], Value::Null);
        let parsed = generations::parse_generation_list(&json!([
            {"name": "nova", "engine": "hayai-nova", "primary": true},
            {"name": "vl", "engine": "paddle-manga", "pools": {"stage_device": {"engine": "cpu"}}},
        ]))
        .unwrap();
        let devices = json!([
            {"id": "auto", "label": "Auto"}, {"id": "cpu", "label": "CPU"},
            {"id": "gpu:0", "label": "RTX 4090"},
        ]);
        let vl = stage_rows(&parsed.rows[1], &devices);
        // a 0.5.x CPU pin of paddle-manga's engine stage stands
        assert_eq!(vl[1]["device"], json!("cpu"));
        assert_eq!(vl[1]["devices_allowed"], json!(["auto", "cpu", "gpu:0"]));
        assert_eq!(vl[1]["device_cpu_note"], json!(note));
        // not on its detect stage, nor on hayai-nova's engine stage
        assert_eq!(vl[0]["device_cpu_note"], Value::Null);
        let nova = stage_rows(&parsed.rows[0], &devices);
        assert_eq!(nova[1]["device_cpu_note"], Value::Null);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    /// `auto` reads as where it lands: the `auto` entry's `resolves`, else the list's
    /// first card that runs a model, else the CPU; a stage locked to the CPU says so.
    #[test]
    fn auto_reads_as_the_device_it_resolves_to() {
        let row = generations::default_generation("g-1");
        let device = |devices: Value| -> (Value, Value, Value) {
            let st = stage_rows(&row, &devices);
            (
                st[1]["device"].clone(),
                st[1]["device_options"][0]["label"].clone(),
                st[0]["device_options"][0]["label"].clone(),
            )
        };
        assert_eq!(
            device(default_devices()),
            (json!("cpu"), json!("Auto → CPU"), json!("Auto → CPU"))
        );
        // A processor's own list (`derive`): its first card with formats.
        assert_eq!(
            device(json!([
                {"id": "auto", "label": "Auto"}, {"id": "cpu", "label": "CPU"},
                {"id": "gpu:0", "label": "old card", "formats": []},
                {"id": "gpu:1", "label": "RX 9070 XT", "formats": ["fp32", "bf16"]},
            ])),
            (json!("gpu:1"), json!("Auto → GPU 1"), json!("Auto → CPU"))
        );
        // This server's list says what auto is here, though another machine has a card.
        assert_eq!(
            device(json!([
                {"id": "auto", "label": "Auto — CPU", "resolves": "cpu"},
                {"id": "cpu", "label": "CPU"}, {"id": "gpu:0", "label": "a processor's card"},
            ])),
            (json!("cpu"), json!("Auto → CPU"), json!("Auto → CPU"))
        );
        // A pin stands.
        let mut pinned = row.clone();
        pinned
            .pools
            .stage_device
            .insert("engine".into(), "cpu".into());
        let st = stage_rows(
            &pinned,
            &json!([{"id": "auto", "resolves": "gpu:0"}, {"id": "gpu:0"}]),
        );
        assert_eq!(st[1]["device"], json!("cpu"));
        assert_eq!(st[1]["workers_means"], json!("pool"));
    }

    #[test]
    fn retired_row_is_shown_with_its_reason() {
        let parsed = generations::parse_generation_list(&json!([
            {"name": "legacy", "engine": "mokuro", "primary": true},
        ]))
        .unwrap();
        let retired = parsed.rows.iter().find(|g| g.retired.is_some()).unwrap();
        let e = generation_entry(retired, &default_devices());
        assert!(e["retired"].as_str().unwrap().contains("removed"));
        assert_eq!(e["stages"], json!([]));
        assert_eq!(e["road"], Value::Null);
    }
}
