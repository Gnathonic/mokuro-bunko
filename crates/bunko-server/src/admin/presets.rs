//! OCR presets in the admin panel (`bunko_core::presets`): what the picker shows, the
//! route that applies one, and the background step that keeps a preset's layers in
//! order of measured speed.
//!
//! * `GET /api/ocr/generations` (and every answer that carries the list) adds `preset`
//!   (the active one), `preset_catalog` (the presets and the Add-generation templates
//!   with each layer's licences, whether a machine of this library can run it, and its
//!   memory warnings) and `layer_rates` (each row's measured rate, labelled).
//! * `POST /api/ocr/generations/preset {preset, dry_run?, confirm_primary?}` applies
//!   one: `dry_run` answers the preview only; a preset that moves the primary to
//!   another row answers 409 `confirm_primary` with the preview until asked again with
//!   `confirm_primary: true`. `custom` keeps the list and stops following a preset.
//! * Every [`RESORT_SECONDS`], while a preset is active and the list is still its, the
//!   rows are put in order of measured speed ([`presets::reorder_rows`]); a change is
//!   saved and applied. Only the order changes.

use super::ocr::{MachineRates, OcrAdmin};
use super::settings::{default_outcome, merge};
use super::{AdminState, ApiRequest, blocking, json_response, ok, save_config};
use bunko_core::Config;
use bunko_core::engines::{self, MachineMemory};
use bunko_core::generations::Generation;
use bunko_core::presets::{self, Preset, PresetPlan};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// How often a preset's order is checked against the measurements.
pub const RESORT_SECONDS: u64 = 20;

/// What "volumes a day" assumes, said once beside the rates.
pub const VOLUME_NOTE: &str = "Volumes a day count a volume as 200 pages, read around the clock by every machine that measured it.";

/// Each row's measured speed added up over the machines that measured it: the
/// library's combined rate, in pages a second. A machine that has not measured a row
/// adds nothing to it.
pub fn combined_rates(list: &[MachineRates]) -> HashMap<String, f64> {
    let mut out: HashMap<String, f64> = HashMap::new();
    for m in list {
        for (id, r) in &m.rates {
            if r.is_finite() && *r > 0.0 {
                *out.entry(id.clone()).or_default() += r;
            }
        }
    }
    out
}

fn machine_label(m: &MachineRates) -> String {
    if m.local {
        "this computer".into()
    } else {
        m.machine.clone()
    }
}

/// One row's rate as the panel shows it: `text` (`1.5 pages/min · about 11 volumes a
/// day`, or `not measured yet`), `basis` (`on this computer`, `on <processor>`,
/// `combined over 2 machines`) and each machine's own rate.
pub fn rate_entry(id: &str, list: &[MachineRates]) -> Value {
    let measured: Vec<(&MachineRates, f64)> = list
        .iter()
        .filter_map(|m| {
            m.rates
                .get(id)
                .copied()
                .filter(|r| r.is_finite() && *r > 0.0)
                .map(|r| (m, r))
        })
        .collect();
    let total: f64 = measured.iter().map(|(_, r)| r).sum();
    let Some(label) = presets::rate_label(total) else {
        return json!({"measured": false, "text": "not measured yet", "basis": null, "machines": []});
    };
    let basis = match measured.as_slice() {
        [(m, _)] => format!("on {}", machine_label(m)),
        many => format!("combined over {} machines", many.len()),
    };
    let machines: Vec<Value> = measured
        .iter()
        .map(|(m, r)| json!({"machine": machine_label(m), "rate": presets::pages_per_minute_text(*r)}))
        .collect();
    json!({
        "measured": true,
        "text": label.text(),
        "rate": label.rate,
        "volumes": label.volumes,
        // Do not combine different machines when estimating a volume on this host.
        "local_pages_per_second": measured.iter().find(|(m, _)| m.local).map(|(_, r)| r),
        "pages_per_minute": label.pages_per_minute,
        "volumes_per_day": label.volumes_per_day,
        "basis": basis,
        "machines": machines,
    })
}

fn memory_warnings(engine: &str, machines: &[(String, MachineMemory)]) -> Vec<String> {
    machines
        .iter()
        .filter_map(|(who, m)| engines::memory_shortfall(engine, m, who))
        .map(|w| format!("{engine} {w}"))
        .collect()
}

/// `about 3.6 GB (1.8 GB on a card in bf16/fp16)`.
fn download_text(model: &str) -> String {
    let Some(f) = engines::footprint(model) else {
        return String::new();
    };
    let full = engines::gigabytes(u64::from(f.download_mb));
    match f.download_half_mb {
        Some(half) => format!(
            "about {full} ({} on a card in bf16/fp16)",
            engines::gigabytes(u64::from(half))
        ),
        None => format!("about {full}"),
    }
}

fn layer_value(
    layer: &str,
    offered: &[engines::LicenseClass],
    machines: &[(String, MachineMemory)],
) -> Value {
    let refusal = presets::class_refusal(layer, offered);
    json!({
        "layer": layer,
        "engine": presets::layer_engine(layer),
        "detector": presets::layer_effective_detector(layer),
        "licences": presets::layer_licences(layer),
        "offered": refusal.is_none(),
        "why_not": refusal.map(|w| format!("{w}; no machine of this library runs one")),
        "memory": memory_warnings(presets::layer_engine(layer), machines),
        "downloads": presets::layer_models(layer)
            .iter()
            .map(|m| json!({"model": m, "size": download_text(m)}))
            .collect::<Vec<_>>(),
    })
}

/// `preset`, `preset_catalog` and `layer_rates`, added to a generations answer.
pub fn merge_payload(body: &mut Map<String, Value>, ocr: &dyn OcrAdmin, config: &Config) {
    let offered = ocr.license_classes(config);
    let machines = ocr.machine_memory(config);
    let rates = ocr.layer_rates(config);
    let mut list: Vec<Value> = presets::PRESETS
        .iter()
        .map(|p| {
            let layers: Vec<Value> = p
                .layers
                .iter()
                .map(|l| layer_value(l, &offered, &machines))
                .collect();
            let why_not = p
                .layers
                .iter()
                .find_map(|l| presets::class_refusal(l, &offered));
            json!({
                "id": p.id,
                "label": p.label,
                "blurb": p.blurb,
                "layers": layers,
                "offered": why_not.is_none(),
                "why_not": why_not.map(|w| format!("{w}; no machine of this library runs one")),
            })
        })
        .collect();
    list.push(json!({
        "id": presets::CUSTOM,
        "label": presets::CUSTOM_LABEL,
        "blurb": presets::CUSTOM_BLURB,
        "layers": [],
        "offered": true,
        "why_not": null,
    }));
    let templates: Vec<Value> = presets::TEMPLATES
        .iter()
        .map(|t| {
            let mut v = layer_value(t.layer, &offered, &machines);
            if let Value::Object(m) = &mut v {
                m.insert("id".into(), json!(t.id));
                m.insert("label".into(), json!(t.label));
                m.insert("blurb".into(), json!(t.blurb));
                m.insert("detector".into(), json!(presets::layer_detector(t.layer)));
            }
            v
        })
        .collect();
    let layer_rates: Map<String, Value> = config
        .ocr
        .generations
        .iter()
        .map(|g| (g.id.clone(), rate_entry(&g.id, &rates)))
        .collect();
    let memory: Map<String, Value> = engines::ENGINES
        .iter()
        .map(|e| (e.id.to_string(), json!(memory_warnings(e.id, &machines))))
        .collect();
    body.insert("preset".into(), json!(config.ocr.preset));
    body.insert(
        "preset_catalog".into(),
        json!({
            "presets": list,
            "templates": templates,
            "memory": memory,
            "volume_note": VOLUME_NOTE,
            "volume_pages": presets::VOLUME_PAGES,
            "primary_first": presets::PRIMARY_FIRST,
        }),
    );
    body.insert("layer_rates".into(), Value::Object(layer_rates));
}

fn row_brief(
    row: &Generation,
    rates: &[MachineRates],
    machines: &[(String, MachineMemory)],
) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "engine": row.engine,
        "detector": row.effective_detector(),
        "layer": presets::row_layer(row),
        "licences": presets::row_layer(row).map(presets::layer_licences).unwrap_or_default(),
        "rate": rate_entry(&row.id, rates),
        "memory": memory_warnings(&row.engine, machines),
    })
}

/// What applying the preset would do: layers added, kept (and turned on again), turned
/// off, the downloads the new ones need, the primary change, the queue order.
fn preview(
    p: &Preset,
    before: &[Generation],
    plan: &PresetPlan,
    rates: &[MachineRates],
    machines: &[(String, MachineMemory)],
) -> Value {
    let brief = |ids: &[String], rows: &[Generation]| -> Vec<Value> {
        ids.iter()
            .filter_map(|id| rows.iter().find(|r| &r.id == id))
            .map(|r| row_brief(r, rates, machines))
            .collect()
    };
    let downloads: Vec<Value> = plan
        .new_models(before)
        .iter()
        .map(|m| json!({"model": m, "size": download_text(m)}))
        .collect();
    let primary = plan.primary_change.as_ref().map(|c| {
        let from = c
            .from
            .as_deref()
            .and_then(|f| before.iter().find(|r| r.id == f));
        let to = plan.rows.iter().find(|r| r.id == c.to);
        let from_name = from.map_or_else(|| "no model".to_string(), |r| format!("'{}'", r.name));
        let to_name = to.map_or_else(String::new, |r| r.name.clone());
        let engine = to.map_or("", |r| r.engine.as_str());
        let mut text = format!(
            "{engine} ('{to_name}') will write <Volume>.mokuro for new volumes. Existing files stay in place unless you enable Upgrade old OCR."
        );
        if c.from_reads_again {
            text.push_str(&format!(
                " {from_name} will run again for every volume to write <Volume>.{}.mokuro.",
                from.map_or("", |r| r.name.as_str())
            ));
        } else if from.is_some() {
            text.push_str(&format!(" {from_name} will stop running. Its files stay available."));
        }
        json!({
            "from": from.map(|r| row_brief(r, rates, machines)),
            "to": to.map(|r| row_brief(r, rates, machines)),
            "from_reads_again": c.from_reads_again,
            "text": text,
        })
    });
    let order: Vec<&str> = bunko_core::generations::enabled_generations(&plan.rows)
        .map(|r| r.name.as_str())
        .collect();
    json!({
        "preset": p.id,
        "label": p.label,
        "added": brief(&plan.added, &plan.rows),
        "kept": brief(&plan.kept, &plan.rows),
        "turned_on": brief(&plan.turned_on, &plan.rows),
        "turned_off": brief(&plan.turned_off, &plan.rows),
        "downloads": downloads,
        "primary_change": primary,
        "order": order,
        "changes": !plan.added.is_empty() || !plan.turned_on.is_empty() || !plan.turned_off.is_empty()
            || plan.primary_change.is_some(),
    })
}

fn bad(status: u16, message: impl Into<String>) -> axum::response::Response {
    json_response(status, &json!({"error": message.into(), "field": "preset"}))
}

/// `POST /api/ocr/generations/preset`.
pub async fn apply(s: &AdminState, req: &ApiRequest) -> axum::response::Response {
    let data = match req.json() {
        Ok(d) => d.clone(),
        Err(r) => return r,
    };
    let Some(asked) = data
        .get("preset")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return bad(400, "preset is required (a preset's id, or custom)");
    };
    let id = match presets::parse_preset_id(&asked) {
        Ok(id) => id,
        Err(e) => return bad(400, e),
    };
    let flag = |k: &str| data.get(k).and_then(Value::as_bool).unwrap_or(false);
    let (dry_run, confirm) = (flag("dry_run"), flag("confirm_primary"));
    let s2 = s.clone();
    blocking(move || {
        let ocr = s2.ocr();
        let _guard = s2.config_lock.lock();
        let current = s2.core().config.read().clone();
        let respond = |saved: &Config, extra: Map<String, Value>| {
            let mut body = Map::new();
            body.insert("success".into(), json!(true));
            merge(&mut body, ocr.generations_payload(saved));
            body.extend(extra);
            body.insert("ocr_runtime".into(), ocr.runtime_status(saved));
            merge_payload(&mut body, ocr.as_ref(), saved);
            ok(Value::Object(body))
        };
        let Some(p) = presets::preset(id) else {
            // Custom: the list stays as it is and stops following a preset.
            if !dry_run && current.ocr.preset != presets::CUSTOM {
                s2.core().config.write().ocr.preset = presets::CUSTOM.to_string();
                if let Err(r) = save_config(&s2) {
                    return r;
                }
            }
            let saved = s2.core().config.read().clone();
            let mut extra = Map::new();
            extra.insert("dry_run".into(), json!(dry_run));
            merge(&mut extra, default_outcome(false));
            return respond(&saved, extra);
        };
        let offered = ocr.license_classes(&current);
        if let Some(why) = p.layers.iter().find_map(|l| presets::class_refusal(l, &offered)) {
            return bad(
                400,
                format!(
                    "{} cannot be used here: {why}, and no machine of this library runs one",
                    p.label
                ),
            );
        }
        let rates = ocr.layer_rates(&current);
        let machines = ocr.machine_memory(&current);
        let plan = presets::apply_preset(p, &current.ocr.generations, &combined_rates(&rates));
        let shown = preview(p, &current.ocr.generations, &plan, &rates, &machines);
        if dry_run {
            return ok(json!({"success": true, "dry_run": true, "preview": shown}));
        }
        if plan.primary_change.is_some() && !confirm {
            return json_response(
                409,
                &json!({
                    "error": "this preset changes the primary generation; confirm it (confirm_primary: true) to go ahead",
                    "code": "confirm_primary",
                    "field": "preset",
                    "preview": shown,
                }),
            );
        }
        let rows = Value::Array(plan.rows.iter().map(Generation::to_value).collect());
        let parsed = match ocr.parse_generations(&current, &rows) {
            Ok(p) => p,
            Err(e) => {
                let e = super::ocr::OcrError::from(e);
                return json_response(e.status, &e.body);
            }
        };
        let as_values = |g: &[Generation]| g.iter().map(Generation::to_value).collect::<Vec<_>>();
        let changed = as_values(&parsed.rows) != as_values(&current.ocr.generations);
        {
            let mut cfg = s2.core().config.write();
            cfg.ocr.generations = parsed.rows;
            cfg.ocr.preset = p.id.to_string();
        }
        if let Err(r) = save_config(&s2) {
            return r;
        }
        let saved = s2.core().config.read().clone();
        let outcome = if changed {
            ocr.apply(&saved).unwrap_or_else(|| default_outcome(true))
        } else {
            default_outcome(false)
        };
        tracing::info!("OCR preset {} applied", p.id);
        let mut extra = Map::new();
        merge(&mut extra, outcome);
        extra.insert("preview".into(), shown);
        respond(&saved, extra)
    })
    .await
    .unwrap_or_else(|r| r)
}

/// Put an active preset's layers in order of measured speed now; true when the order
/// changed (and was saved and applied).
pub(crate) fn resort_now(s: &AdminState) -> bool {
    let ocr = s.ocr();
    let _guard = s.config_lock.lock();
    let current = s.core().config.read().clone();
    let Some(p) = presets::preset(&current.ocr.preset) else {
        return false;
    };
    if !presets::list_matches(p, &current.ocr.generations) {
        return false;
    }
    let rates = combined_rates(&ocr.layer_rates(&current));
    let rows = presets::reorder_rows(p, &current.ocr.generations, &rates);
    let ids = |r: &[Generation]| r.iter().map(|g| g.id.clone()).collect::<Vec<_>>();
    if ids(&rows) == ids(&current.ocr.generations) {
        return false;
    }
    let order: Vec<String> = bunko_core::generations::enabled_generations(&rows)
        .map(|g| g.name.clone())
        .collect();
    s.core().config.write().ocr.generations = rows;
    if save_config(s).is_err() {
        // Logged by save_config; the order is live until the next start either way.
        tracing::warn!("OCR preset {}: the new queue order was not saved", p.id);
    }
    let saved = s.core().config.read().clone();
    let _ = ocr.apply(&saved);
    tracing::info!(
        "OCR preset {}: queue order by measured speed is now {}",
        p.id,
        order.join(", ")
    );
    true
}

/// Check the order every [`RESORT_SECONDS`] for as long as the admin module lives.
pub(crate) fn spawn_resort(s: &AdminState) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(&s.0);
    handle.spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(RESORT_SECONDS)).await;
            let Some(inner) = weak.upgrade() else {
                break;
            };
            let state = AdminState(inner);
            if blocking(move || resort_now(&state)).await.is_err() {
                break;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, local: bool, rates: &[(&str, f64)]) -> MachineRates {
        MachineRates {
            machine: name.into(),
            local,
            rates: rates.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn a_rate_says_whose_it_is() {
        let none = rate_entry("g-1", &[]);
        assert_eq!(none["text"], "not measured yet");
        assert_eq!(none["measured"], false);
        let one = rate_entry("g-1", &[machine("local", true, &[("g-1", 1.0 / 40.0)])]);
        assert_eq!(one["text"], "1.5 pages/min · about 11 volumes a day");
        assert_eq!(one["basis"], "on this computer");
        let two = rate_entry(
            "g-1",
            &[
                machine("local", true, &[("g-1", 0.5)]),
                machine("attic", false, &[("g-1", 0.5), ("g-2", 1.0)]),
                machine("cellar", false, &[("g-2", 1.0)]),
            ],
        );
        assert_eq!(two["text"], "60 pages/min · about 432 volumes a day");
        assert_eq!(two["basis"], "combined over 2 machines");
        assert_eq!(two["machines"][1]["machine"], "attic");
        assert_eq!(two["machines"][1]["rate"], "30 pages/min");
        let solo = rate_entry("g-2", &[machine("attic", false, &[("g-2", 0.1)])]);
        assert_eq!(solo["basis"], "on attic");
        let combined = combined_rates(&[
            machine("local", true, &[("g-1", 0.5), ("g-2", f64::NAN)]),
            machine("attic", false, &[("g-1", 0.25)]),
        ]);
        assert_eq!(combined.get("g-1"), Some(&0.75));
        assert_eq!(combined.get("g-2"), None);
        assert_eq!(
            download_text("paddle-manga"),
            "about 3.6 GB (1.8 GB on a card in bf16/fp16)"
        );
        assert_eq!(download_text("nar-small"), "about 218 MB");
    }
}
