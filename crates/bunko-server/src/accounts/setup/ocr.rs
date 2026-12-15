//! The setup wizard's OCR step and its install (0.8): `/setup/api/ocr...`, behind the
//! same gate as the rest of the setup API (this machine, a setup session, or the setup
//! code; a page of another origin is refused) and only while setup is needed (410
//! after: the admin panel's OCR section and This computer tab do it then, behind the
//! admin sign-in). POSTs must be JSON, so no cross-site form can send one.
//!
//! * `GET /setup/api/ocr?backend=auto`: the presets ([`bunko_core::presets`], the
//!   admin picker's), each with its layers, the licences that are not Apache-2.0,
//!   whether this build runs it (and why not), what it downloads here (the backend
//!   pack once, then its models, with sizes) and a memory warning where this computer
//!   has less than it needs; and what this computer reads with.
//! * `POST /setup/api/ocr {preset, backend}`: OCR on this computer with that preset:
//!   saved (the layers as [`presets::apply_preset`] makes them, as the admin panel's
//!   preset does), then the install of what they need starts.
//! * `GET /setup/api/ocr/install`: where the install stands, part by part.
//! * `POST /setup/api/ocr/install`: retry it (the downloads go on where they stopped).

use super::*;
use crate::machine::Machine;
use bunko_core::engines::{self, LicenseClass, MachineMemory};
use bunko_core::generations::{Generation, enabled_generations};
use bunko_core::presets;

pub(super) fn routes() -> Router<AccountsDeps> {
    Router::new()
        .route("/setup/api/ocr", get(step).post(choose))
        .route("/setup/api/ocr/install", get(install_status).post(retry))
}

/// What "the backend this computer uses" may be set to in the wizard.
const BACKENDS: [&str; 5] = ["auto", "cpu", "cuda", "rocm", "vulkan"];

/// The gate: setup still needed, this caller may run it, and a build with OCR of its
/// own.
async fn allowed(
    d: &AccountsDeps,
    client: &Client,
    parts: &Parts,
) -> Result<Arc<dyn Machine>, Response> {
    match needs_setup(d).await {
        Err(resp) => return Err(resp),
        Ok(false) => {
            return Err(json_error(
                410,
                "Setup already completed: the admin panel's OCR section sets the layers",
            ));
        }
        Ok(true) => {}
    }
    match gate_of(d, client, parts) {
        Gate::Allowed => {}
        g => return Err(refusal(g)),
    }
    d.machine
        .clone()
        .ok_or_else(|| json_error(404, "This build runs no OCR of its own"))
}

#[derive(serde::Deserialize)]
struct StepQuery {
    backend: Option<String>,
}

/// The variable that fixes the layers at every start, if one does.
fn layers_pinned() -> Option<&'static str> {
    ["MOKURO_OCR_GENERATIONS", "MOKURO_OCR_PRESET"]
        .into_iter()
        .find(|n| env_pin(n).is_some())
}

/// The machine's facts for `backend` (`null`: a build without OCR of its own).
async fn facts(machine: Arc<dyn Machine>, backend: String) -> Result<Value, Response> {
    blocking(move || machine.setup_ocr(&backend)).await
}

fn classes_of(facts: &Value) -> Vec<LicenseClass> {
    let named: Vec<&str> = facts["licence_classes"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    [
        LicenseClass::Permissive,
        LicenseClass::Gpl,
        LicenseClass::NonCommercial,
    ]
    .into_iter()
    .filter(|c| *c == LicenseClass::Permissive || named.contains(&c.as_str()))
    .collect()
}

fn memory_of(facts: &Value) -> MachineMemory {
    let m = &facts["memory"];
    MachineMemory {
        ram_mb: m["ram_mb"].as_u64(),
        card_mb: m["card_mb"].as_u64(),
        has_card: m["has_card"].as_bool().unwrap_or(false),
    }
}

/// A model's download here, in bytes: the bf16/fp16 files on a card that runs them,
/// else the fp32 ones (the figures of [`engines::FOOTPRINTS`], in MiB).
fn model_bytes(model: &str, card: bool) -> Option<u64> {
    let f = engines::footprint(model)?;
    let mb = match (card, f.download_half_mb) {
        (true, Some(half)) => half,
        _ => f.download_mb,
    };
    Some(u64::from(mb) * 1024 * 1024)
}

/// Custom keeps the current rows, including any nonstandard detector choices.
fn preset_cards(facts: &Value, rows: &[Generation], current: &str) -> Vec<Value> {
    let offered = classes_of(facts);
    let memory = memory_of(facts);
    let card = facts["card"].as_bool().unwrap_or(false);
    let present: Vec<&str> = facts["models_present"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let pack = &facts["pack"];
    // The backend pack's archive and what its install fetches on top of it (NVIDIA's
    // CUDA libraries from PyPI, `external_bytes`; null: not known, counted as 0 here and
    // named without a figure by the page).
    // A pack copied from the install folder or the files bundled with this copy is no
    // download; NVIDIA's libraries its install fetches are.
    let local_pack = matches!(pack["source"].as_str(), Some("folder" | "bundled"));
    let pack_bytes = if pack["in_place"].as_bool().unwrap_or(false) {
        0
    } else {
        let archive = if local_pack {
            0
        } else {
            pack["bytes"].as_u64().unwrap_or(0)
        };
        archive + pack["external_bytes"].as_u64().unwrap_or(0)
    };
    let mut cards = Vec::new();
    // An older preset the models still hold is offered as itself, beside the others:
    // keeping it keeps it (and its order by measured speed), where Custom would not.
    let legacy = presets::active_legacy(current, rows);
    for preset in presets::PRESETS
        .iter()
        .chain(legacy)
        .map(Some)
        .chain([None])
    {
        let older = legacy.is_some_and(|l| preset.is_some_and(|p| p.id == l.id));
        let (id, label, blurb, recipes): (_, _, _, Vec<(&str, &str)>) = match preset {
            Some(p) => (
                p.id,
                if older {
                    format!("{} (older preset)", p.label)
                } else {
                    p.label.to_string()
                },
                if older {
                    presets::LEGACY_BLURB
                } else {
                    p.blurb
                },
                p.layers
                    .iter()
                    .map(|l| {
                        (
                            presets::layer_engine(l),
                            presets::layer_effective_detector(l),
                        )
                    })
                    .collect(),
            ),
            None => (
                presets::CUSTOM,
                presets::CUSTOM_LABEL.to_string(),
                "Keep your current models and edit them individually in the admin panel after setup.",
                enabled_generations(rows)
                    .map(|r| (r.engine.as_str(), r.effective_detector()))
                    .collect(),
            ),
        };
        let mut models = Vec::new();
        let mut warnings = Vec::new();
        let mut why_not = None;
        let mut layers = Vec::new();
        for (engine, detector) in recipes {
            for model in [engine, detector] {
                if !models.contains(&model) {
                    models.push(model);
                }
            }
            let refusal = presets::recipe_refusal(engine, detector, &offered);
            if let Some(reason) = &refusal {
                why_not.get_or_insert_with(|| format!("{reason}, which this build does not have"));
            }
            let memory: Vec<_> = engines::memory_shortfall(engine, &memory, "this computer")
                .map(|w| format!("{engine} {w}"))
                .into_iter()
                .collect();
            warnings.extend(memory.iter().cloned());
            layers.push(json!({
                "layer":engine,"engine":engine,"detector":detector,
                "licences":presets::recipe_licences(engine,detector),
                "offered":refusal.is_none(),"why_not":refusal,"memory":memory,
            }));
        }
        let downloads: Vec<Value> = models
            .iter()
            .map(|m| {
                let have = present.contains(m);
                json!({
                    "model": m,
                    "bytes": model_bytes(m, card),
                    "present": have,
                })
            })
            .collect();
        let model_total: u64 = models
            .iter()
            .filter(|m| !present.contains(m))
            .filter_map(|m| model_bytes(m, card))
            .sum();
        let mut entry = json!({
            "id": id, "label": label, "blurb": blurb,
            "layers": layers,
            "offered": why_not.is_none(),
            "why_not": why_not,
            "memory": warnings,
            "downloads": downloads,
            "models_bytes": model_total,
            "total_bytes": model_total + pack_bytes,
        });
        if older {
            entry["legacy"] = json!(true);
        }
        cards.push(entry);
    }
    cards
}

/// `GET /setup/api/ocr?backend=auto`.
async fn step(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    axum::extract::Query(q): axum::extract::Query<StepQuery>,
) -> Response {
    let machine = match allowed(&d, &client, &parts).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    let backend = q.backend.unwrap_or_else(|| "auto".into());
    if !BACKENDS.contains(&backend.as_str()) {
        return json_error(400, &format!("backend: one of {}", BACKENDS.join(", ")));
    }
    let facts = match facts(machine, backend).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if facts.is_null() {
        return json_response(200, json!({"offered": false}));
    }
    let config = d.core.config.read();
    let current = &config.ocr.preset;
    let cards = preset_cards(&facts, &config.ocr.generations, current);
    let default = cards
        .iter()
        .find(|card| card["offered"] == true)
        .map(|c| &c["id"]);
    json_response(
        200,
        json!({
            "offered": true,
            "machine": facts,
            "presets": cards,
            "default": default,
            "current": if current == presets::DEFAULT_PRESET
                || presets::active_legacy(current, &config.ocr.generations).is_some()
            {
                current.as_str()
            } else {
                presets::displayed_preset(current)
            },
            "layers_pinned": layers_pinned(),
        }),
    )
}

/// `POST /setup/api/ocr {preset, backend}`: OCR on this computer with `preset`, saved;
/// the install of what it needs starts.
async fn choose(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    body: Body,
) -> Response {
    let machine = match allowed(&d, &client, &parts).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    // One choice at a time, among callers the gate let in: two must not both apply a
    // preset and start installs.
    static CHOOSING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = CHOOSING.lock().await;
    let body = match super::storage::json_body(&parts, body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let asked = body
        .get("preset")
        .and_then(Value::as_str)
        .unwrap_or(presets::ESSENTIAL)
        .trim();
    let preset = presets::preset(asked);
    if preset.is_none() && asked != presets::CUSTOM {
        return json_error(400, "Unknown OCR preset");
    }
    let backend = match body.get("backend") {
        None | Some(Value::Null) => None,
        Some(Value::String(b)) if b.is_empty() => None,
        Some(Value::String(b)) if BACKENDS.contains(&b.as_str()) => Some(b.clone()),
        Some(_) => return json_error(400, &format!("backend: one of {}", BACKENDS.join(", "))),
    };
    let facts = match facts(
        machine.clone(),
        backend.clone().unwrap_or_else(|| "auto".into()),
    )
    .await
    {
        Ok(v) => v,
        Err(r) => return r,
    };
    if facts.is_null() {
        return json_error(404, "This build runs no OCR of its own");
    }
    let offered = classes_of(&facts);
    let refusal = match preset {
        Some(p) => p
            .layers
            .iter()
            .find_map(|l| presets::class_refusal(l, &offered)),
        None => enabled_generations(&d.core.config.read().ocr.generations)
            .find_map(|r| presets::recipe_refusal(&r.engine, r.effective_detector(), &offered)),
    };
    if let Some(reason) = refusal {
        return json_error(400, &format!("{reason}, which this build does not have"));
    }
    let pinned = layers_pinned();
    let before = d.core.config.read().clone();
    let snapshot = {
        let mut c = d.core.config.write();
        if env_pin("MOKURO_OCR_LOCAL_PROCESSING").is_none() {
            c.ocr.local_processing = true;
        }
        if let Some(b) = &backend
            && env_pin("MOKURO_OCR_BACKEND").is_none()
            && machine.backend_locked().is_none()
        {
            c.ocr.backend = b.clone();
        }
        if pinned.is_none() {
            if let Some(preset) = preset {
                let plan = presets::apply_preset(preset, &c.ocr.generations);
                c.ocr.generations = plan.rows;
            }
            c.ocr.preset = asked.to_string();
        }
        c.clone()
    };
    let core = d.core.clone();
    match blocking(move || core.save_config()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            *d.core.config.write() = before;
            return json_error(
                500,
                &format!("The OCR choice could not be saved ({e}): make the config file writable"),
            );
        }
        Err(r) => {
            *d.core.config.write() = before;
            return r;
        }
    }
    info!(
        "setup: OCR on this computer with the {} preset{}",
        snapshot.ocr.preset,
        pinned
            .map(|p| format!(" ({p} sets the layers)"))
            .unwrap_or_default()
    );
    let m2 = machine.clone();
    let started = match blocking(move || m2.setup_install(&snapshot)).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return json_error(409, &e),
        Err(r) => return r,
    };
    let status = match blocking(move || machine.install_status()).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    json_response(
        200,
        json!({
            "preset": d.core.config.read().ocr.preset,
            "layers_pinned": pinned,
            "started": started,
            "status": status,
        }),
    )
}

/// `GET /setup/api/ocr/install`.
async fn install_status(State(d): State<AccountsDeps>, client: Client, parts: Parts) -> Response {
    let machine = match allowed(&d, &client, &parts).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    match blocking(move || machine.install_status()).await {
        Ok(v) => json_response(200, v),
        Err(r) => r,
    }
}

/// `POST /setup/api/ocr/install`: retry (or start) the install.
async fn retry(
    State(d): State<AccountsDeps>,
    client: Client,
    parts: Parts,
    body: Body,
) -> Response {
    let machine = match allowed(&d, &client, &parts).await {
        Ok(m) => m,
        Err(r) => return r,
    };
    if let Err(r) = super::storage::json_body(&parts, body).await {
        return r;
    }
    let m2 = machine.clone();
    match blocking(move || m2.install(false)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return json_error(409, &e),
        Err(r) => return r,
    }
    match blocking(move || machine.install_status()).await {
        Ok(v) => json_response(200, v),
        Err(r) => r,
    }
}
