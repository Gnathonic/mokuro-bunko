//! OCR presets in the admin panel (`bunko_core::presets`): what the picker shows and the
//! route that applies one.
//!
//! * `GET /api/ocr/generations` (and every answer that carries the list) adds `preset`
//!   (the active one), `preset_catalog` (the presets and the Add-generation templates
//!   with each layer's licences, whether a machine of this library can run it, and its
//!   memory warnings), `layer_rates` (each row's measured rate, labelled) and
//!   `run_order` (the order the rows run in, and why: [`run_order_value`]).
//! * `POST /api/ocr/generations/preset {preset, dry_run?, confirm_primary?}` applies
//!   one: `dry_run` answers the preview only; a preset that moves the primary to
//!   another row answers 409 `confirm_primary` with the preview until asked again with
//!   `confirm_primary: true`. `custom` keeps the list and stops following a preset.
//!
//! Measured speed never rewrites the list: the scheduler runs an active preset's layers
//! fastest first once every one is measured (`ocr::sched::run_order`), from the same
//! rates the panel shows.

use super::ocr::{MachineRates, OcrAdmin, RateBasis};
use super::settings::{default_outcome, merge};
use super::{AdminState, ApiRequest, blocking, json_response, ok, save_config};
use bunko_core::Config;
use bunko_core::engines::{self, MachineMemory};
use bunko_core::generations::Generation;
use bunko_core::presets::{self, Preset, PresetPlan, RunOrderReason};
use serde_json::{Map, Value, json};

pub use crate::ocr::sched::run_order::combined_rates;

/// What "volumes a day" assumes, said once beside the rates.
pub const VOLUME_NOTE: &str = "Volumes a day count a volume as 200 pages, read around the clock by every machine that measured it.";

fn machine_label(m: &MachineRates) -> String {
    if m.local {
        "this computer".into()
    } else if m.remembered {
        format!("{} (not connected)", m.machine)
    } else {
        m.machine.clone()
    }
}

/// `run_order`: the rows' ids and names in the order they run, the configured order's,
/// and why (`configured`, `waiting` for every layer of the preset to be measured, or
/// `measured`: fastest first).
///
/// `decided` is the scheduler's own decision ([`OcrAdmin::run_order`]): taken as it is
/// when it orders exactly these rows. Otherwise (a preview of other rows, a scheduler
/// that has not taken a saved change yet, none at all) the order is decided afresh from
/// `rates`.
pub fn run_order_value(
    stored: &str,
    rows: &[Generation],
    rates: &[MachineRates],
    decided: Option<&(Vec<String>, RunOrderReason)>,
) -> Value {
    let fresh = presets::effective_order_from(stored, rows, &combined_rates(rates), None);
    let (ids, reason) = match decided {
        Some((ids, reason))
            if ids.len() == fresh.0.len() && fresh.0.iter().all(|id| ids.contains(id)) =>
        {
            (ids.clone(), *reason)
        }
        _ => fresh,
    };
    let name = |id: &String| {
        rows.iter()
            .find(|r| &r.id == id)
            .map_or_else(String::new, |r| r.name.clone())
    };
    let configured: Vec<&Generation> = bunko_core::generations::enabled_generations(rows).collect();
    json!({
        "ids": ids,
        "names": ids.iter().map(name).collect::<Vec<_>>(),
        "configured_ids": configured.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        "reason": reason.as_str(),
    })
}

/// One row's rate as the panel shows it: `text` (`1.5 pages/min · about 11 volumes a
/// day`, or `not measured yet`), `basis` (`on this computer`, `on <processor>`,
/// `combined over 2 machines`) and each machine's own rate.
pub fn rate_entry(id: &str, list: &[MachineRates]) -> Value {
    let measured: Vec<(&MachineRates, f64, RateBasis)> = list
        .iter()
        .filter_map(|m| {
            m.rates
                .get(id)
                .and_then(|r| r.usable().map(|v| (m, v, r.basis)))
        })
        .collect();
    let total: f64 = measured.iter().map(|(_, r, _)| r).sum();
    let Some(label) = presets::rate_label(total) else {
        return json!({"measured": false, "text": "not measured yet", "basis": null, "machines": []});
    };
    let basis = match measured.as_slice() {
        [(m, _, _)] => format!("on {}", machine_label(m)),
        many => {
            // A machine that is not connected still counts: say so.
            let away = many.iter().filter(|(m, _, _)| m.remembered).count();
            if away == 0 {
                format!("combined over {} machines", many.len())
            } else {
                format!(
                    "combined over {} machines, {away} not connected",
                    many.len()
                )
            }
        }
    };
    let machines: Vec<Value> = measured
        .iter()
        .map(|(m, r, b)| {
            json!({
                "machine": machine_label(m),
                "rate": presets::pages_per_minute_text(*r),
                "measured_by": match b {
                    RateBasis::Benchmark => "benchmark",
                    RateBasis::Processing => "processing",
                },
                "remembered": m.remembered,
            })
        })
        .collect();
    json!({
        "measured": true,
        "text": label.text(),
        "rate": label.rate,
        "volumes": label.volumes,
        // Do not combine different machines when estimating a volume on this host.
        "local_pages_per_second": measured.iter().find(|(m, _, _)| m.local).map(|(_, r, _)| r),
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
    let facts = ocr.run_order(config);
    let rates = facts.rates;
    let card = |p: &presets::Preset, label: String, blurb: &str| {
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
            "label": label,
            "blurb": blurb,
            "layers": layers,
            "offered": why_not.is_none(),
            "why_not": why_not.map(|w| format!("{w}; no machine of this library runs one")),
        })
    };
    let mut list: Vec<Value> = presets::PRESETS
        .iter()
        .map(|p| card(p, p.label.to_string(), p.blurb))
        .collect();
    // A legacy preset of several layers the list still holds is still that preset (its
    // layers run fastest first once measured): shown as itself, marked as an older one,
    // beside Custom, judged like any other card. A one-layer one (a fresh install's
    // `default`) has no order to decide and is shown as Custom, as always.
    if let Some(p) = presets::active_legacy(&config.ocr.preset, &config.ocr.generations) {
        let mut legacy = card(
            p,
            format!("{} (older preset)", p.label),
            presets::LEGACY_BLURB,
        );
        legacy["legacy"] = json!(true);
        list.push(legacy);
    }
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
        }),
    );
    body.insert("layer_rates".into(), Value::Object(layer_rates));
    body.insert(
        "run_order".into(),
        run_order_value(
            &config.ocr.preset,
            &config.ocr.generations,
            &rates,
            facts.decided.as_ref(),
        ),
    );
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
    decided: Option<&(Vec<String>, RunOrderReason)>,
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
    // The list as it will be saved, and the order it will run in with what is measured
    // now.
    let configured: Vec<&str> = bunko_core::generations::enabled_generations(&plan.rows)
        .map(|r| r.name.as_str())
        .collect();
    let run = run_order_value(p.id, &plan.rows, rates, decided);
    let primary_id = plan
        .rows
        .iter()
        .find(|r| r.primary && r.runnable())
        .map(|r| r.id.clone());
    json!({
        "preset": p.id,
        "label": p.label,
        "added": brief(&plan.added, &plan.rows),
        "kept": brief(&plan.kept, &plan.rows),
        "turned_on": brief(&plan.turned_on, &plan.rows),
        "turned_off": brief(&plan.turned_off, &plan.rows),
        "downloads": downloads,
        "primary_change": primary,
        "order": run["names"],
        "order_ids": run["ids"],
        "primary": primary_id,
        "order_reason": run["reason"],
        "configured_order": configured,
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
                // The same rows, now in the order the owner wrote them.
                ocr.preset_changed(&s2.core().config.read().clone());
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
        let facts = ocr.run_order(&current);
        let machines = ocr.machine_memory(&current);
        let plan = presets::apply_preset(p, &current.ocr.generations);
        let as_values = |g: &[Generation]| g.iter().map(Generation::to_value).collect::<Vec<_>>();
        // The preset the list already holds, unchanged: it keeps the order in force, so
        // the preview shows that one. Any real change is decided afresh.
        let unchanged = current.ocr.preset == p.id
            && as_values(&plan.rows) == as_values(&current.ocr.generations);
        let decided = facts.decided.as_ref().filter(|_| unchanged);
        let shown = preview(
            p,
            &current.ocr.generations,
            &plan,
            &facts.rates,
            decided,
            &machines,
        );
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
            if current.ocr.preset != saved.ocr.preset {
                // The rows are the same; the run order may not be.
                ocr.preset_changed(&saved);
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, local: bool, rates: &[(&str, f64)]) -> MachineRates {
        MachineRates {
            machine: name.into(),
            local,
            remembered: false,
            rates: rates
                .iter()
                .map(|(k, v)| (k.to_string(), super::super::ocr::RowRate::benchmark(*v)))
                .collect(),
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
