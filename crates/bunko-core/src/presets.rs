//! OCR presets (`ocr.preset`): named sets of layers the admin picks instead of building
//! the generations list by hand.
//!
//! A preset is a set of layers. A layer is one recipe (an engine and the detector it
//! reads with); applying a preset makes the generations list hold exactly its layers,
//! enabled, keeping what is already there:
//! * a row whose recipe is a layer's keeps its id and name (a name is a file-name
//!   postfix, so a renamed layer would be read again) and is enabled;
//! * a row that is no layer of the preset is disabled, never removed: its files stay;
//! * hayai-nova is the primary in every preset.
//!
//! The order of a preset's layers is queue priority, and it follows measured speed,
//! fastest first ([`speed_order`]); before anything is measured it is
//! [`STARTING_ORDER`]. Reordering never renames a row or moves the primary, so it never
//! makes anything be read again.
//!
//! `custom` is the list as the admin edited it; nothing here touches it.

use crate::engines::{self, LicenseClass};
use crate::generations::{self, Generation};
use std::collections::{BTreeSet, HashMap};

/// `ocr.preset` of a list the admin edits by hand.
pub const CUSTOM: &str = "custom";
/// `ocr.preset` of a fresh install.
pub const DEFAULT_PRESET: &str = "default";

/// The block detector nar-small reads with in presets and templates. One place, so it
/// can follow the measurements: on JMangaBench_Read nar-small reads 96.73 with it,
/// 95.84 with `ppocr-manga`.
pub const NAR_SMALL_DETECTOR: &str = "animetext-blocks";
/// The detector charspot-small reads with in presets and templates: with a block
/// detector it builds real lines from the characters it finds.
pub const CHARSPOT_SMALL_DETECTOR: &str = "animetext-blocks";

/// The layer every preset's primary is: today's default row.
pub const PRIMARY_LAYER: &str = engines::DEFAULT_ENGINE;

/// The queue order of a preset's layers before any of them is measured: roughly
/// fastest first on a card.
pub const STARTING_ORDER: &[&str] = &[
    "hayai-nova",
    "ppocr-manga",
    "charspot-small",
    "nar-small",
    "paddle-manga",
];

/// Whether the primary layer stays first in the queue whatever is measured. Every
/// volume then gets its main `<Volume>.mokuro` (the file readers open) before any
/// extra layer; false would let a faster extra layer run before it.
pub const PRIMARY_FIRST: bool = true;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    /// One plain line: what it is for.
    pub blurb: &'static str,
    /// Its layers (engine ids), in [`STARTING_ORDER`].
    pub layers: &'static [&'static str],
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "default",
        label: "Default",
        blurb: "hayai-nova alone: good text on a card or a CPU, Apache-licensed. What a new install runs.",
        layers: &["hayai-nova"],
    },
    Preset {
        id: "default-then-accurate",
        label: "Default, then accurate",
        blurb: "Adds nar-small, the most accurate reader of ordinary manga text, as a second OCR file for every volume.",
        layers: &["hayai-nova", "nar-small"],
    },
    Preset {
        id: "everything",
        label: "Everything",
        blurb: "Every engine Bunko has, each writing its own OCR file per volume, to compare in the reader. The slowest run last.",
        layers: &[
            "hayai-nova",
            "ppocr-manga",
            "charspot-small",
            "nar-small",
            "paddle-manga",
        ],
    },
    Preset {
        id: "open-licences",
        label: "Open licences only",
        blurb: "Only Apache-licensed models: hayai-nova, PP-OCR's line reader, and paddle-manga for display text and sound effects.",
        layers: &["hayai-nova", "ppocr-manga", "paddle-manga"],
    },
];

/// What "Custom" says beside the presets.
pub const CUSTOM_LABEL: &str = "Custom";
pub const CUSTOM_BLURB: &str = "Your own list of generations, edited by hand below.";

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// A value of `ocr.preset`: a preset's id or `custom`.
pub fn parse_preset_id(value: &str) -> Result<&'static str, String> {
    let v = value.trim();
    if v == CUSTOM {
        return Ok(CUSTOM);
    }
    preset(v).map(|p| p.id).ok_or_else(|| {
        let mut known: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        known.push(CUSTOM);
        format!(
            "Invalid ocr.preset: {v} (expected one of {})",
            known.join(", ")
        )
    })
}

/// The detector a layer reads with: None for an engine that brings its own.
pub fn layer_detector(layer: &str) -> Option<&'static str> {
    match layer {
        "nar-small" => Some(NAR_SMALL_DETECTOR),
        "charspot-small" => Some(CHARSPOT_SMALL_DETECTOR),
        _ if engines::engine(layer).is_some_and(|e| e.detector.is_some()) => None,
        _ => Some(engines::DEFAULT_DETECTOR),
    }
}

/// The detector a layer's pages are found with (its engine's own, for ppocr-manga).
pub fn layer_effective_detector(layer: &str) -> &'static str {
    layer_detector(layer)
        .or_else(|| engines::engine(layer).and_then(|e| e.detector))
        .unwrap_or(engines::DEFAULT_DETECTOR)
}

/// The models a layer runs (engine, then detector), each once.
pub fn layer_models(layer: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if let Some(e) = engines::engine(layer) {
        out.push(e.id);
    }
    let d = layer_effective_detector(layer);
    if !out.contains(&d) {
        out.push(d);
    }
    out
}

/// The licence classes a layer's models need (permissive ones left out).
pub fn layer_classes(layer: &str) -> Vec<LicenseClass> {
    let mut out = Vec::new();
    let classes = engines::engine(layer)
        .map(|e| e.class)
        .into_iter()
        .chain(engines::detector(layer_effective_detector(layer)).map(|d| d.class));
    for c in classes {
        if c != LicenseClass::Permissive && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// The licences of a layer's models that are not permissive, as the generations editor
/// labels them (`CC-BY-NC-SA-4.0`, `GPL-3.0`).
pub fn layer_licences(layer: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    if let Some(e) = engines::engine(layer).filter(|e| e.class != LicenseClass::Permissive) {
        out.push(e.license);
    }
    if let Some(d) = engines::detector(layer_effective_detector(layer))
        .filter(|d| d.class != LicenseClass::Permissive)
        && !out.contains(&d.license)
    {
        out.push(d.license);
    }
    out
}

/// Every licence class a preset's layers need.
pub fn preset_classes(p: &Preset) -> Vec<LicenseClass> {
    let mut out = Vec::new();
    for layer in p.layers {
        for c in layer_classes(layer) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

/// Why a layer cannot be offered when only `offered` classes run anywhere (the
/// permissive class always does), or None.
pub fn class_refusal(layer: &str, offered: &[LicenseClass]) -> Option<String> {
    let missing: Vec<&str> = layer_classes(layer)
        .into_iter()
        .filter(|c| !offered.contains(c))
        .filter_map(LicenseClass::feature)
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "{layer} needs a build with the {} feature{}",
            missing.join(" and "),
            if missing.len() > 1 { "s" } else { "" }
        )
    })
}

/// Does `row` read as `layer` does: the same engine, effective detector and (where the
/// engine reads at one) the default patch budget. Its name, precision and pools are its
/// own business.
pub fn layer_matches(layer: &str, row: &Generation) -> bool {
    row.retired.is_none()
        && row.engine == layer
        && row.effective_detector() == layer_effective_detector(layer)
        && (!row.patch_budget_applies() || row.patch_budget == engines::DEFAULT_PATCH_BUDGET)
}

/// The layer `row` is, if any.
pub fn row_layer(row: &Generation) -> Option<&'static str> {
    STARTING_ORDER
        .iter()
        .copied()
        .find(|l| layer_matches(l, row))
}

/// A new row for `layer` (default precision, no pools).
pub fn layer_row(layer: &str, id: &str, name: &str, primary: bool) -> Generation {
    let mut row = generations::default_generation(id);
    row.name = name.to_string();
    row.engine = layer.to_string();
    row.detector = layer_detector(layer).map(str::to_string);
    row.primary = primary;
    row
}

/// The list holds exactly `p`'s layers, enabled, with hayai-nova the primary (order
/// aside).
pub fn list_matches(p: &Preset, rows: &[Generation]) -> bool {
    let enabled: Vec<&Generation> = generations::enabled_generations(rows).collect();
    if enabled.len() != p.layers.len() {
        return false;
    }
    let mut used: BTreeSet<&str> = BTreeSet::new();
    for layer in p.layers {
        let Some(row) = enabled
            .iter()
            .find(|r| !used.contains(r.id.as_str()) && layer_matches(layer, r))
        else {
            return false;
        };
        if (*layer == PRIMARY_LAYER) != row.primary {
            return false;
        }
        used.insert(&row.id);
    }
    true
}

/// `ocr.preset` of a config that does not say: `default` for exactly today's default
/// row (one row: hayai-nova on ppocr-manga at the default patch budget and precision,
/// primary, enabled, no pools), else `custom`.
pub fn infer_preset(rows: &[Generation]) -> &'static str {
    let is_default = match rows {
        [row] => {
            layer_matches(PRIMARY_LAYER, row)
                && row.primary
                && row.enabled
                && row.precision == engines::DEFAULT_PRECISION_MODE
                && row.pools.is_empty()
        }
        _ => false,
    };
    if is_default { DEFAULT_PRESET } else { CUSTOM }
}

/// `ocr.preset` as stored: a named preset whose layers the list no longer holds (it was
/// edited outside the admin panel) is `custom`.
pub fn effective_preset(stored: &str, rows: &[Generation]) -> &'static str {
    match preset(stored) {
        Some(p) if list_matches(p, rows) => p.id,
        Some(_) => CUSTOM,
        None => CUSTOM,
    }
}

/// Whether `after` is `before` edited by hand in a way that leaves a preset: a row
/// added, removed, renamed, moved, turned on or off, made primary, or reading another
/// recipe or precision. Pools (tuning) are not such an edit.
pub fn hand_edited(before: &[Generation], after: &[Generation]) -> bool {
    type Shape = (
        String,
        String,
        bool,
        bool,
        (String, String, Option<u32>),
        String,
    );
    let shape = |rows: &[Generation]| -> Vec<Shape> {
        rows.iter()
            .map(|r| {
                (
                    r.id.clone(),
                    r.name.clone(),
                    r.enabled,
                    r.primary,
                    r.output_affecting(),
                    r.precision.clone(),
                )
            })
            .collect()
    };
    shape(before) != shape(after)
}

// --- order -----------------------------------------------------------------------------

/// The queue order of a preset's layers. `ids` are the rows in [`STARTING_ORDER`];
/// `rates` each row's measured pages a second (absent or 0: not measured).
///
/// Measured rows come first, fastest first; a tie keeps the starting order. Rows not
/// measured yet follow, in the starting order. With `primary_first` the primary leads
/// whatever is measured ([`PRIMARY_FIRST`]).
pub fn speed_order(
    ids: &[String],
    primary: Option<&str>,
    rates: &HashMap<String, f64>,
    primary_first: bool,
) -> Vec<String> {
    let rate = |id: &str| rates.get(id).copied().filter(|r| r.is_finite() && *r > 0.0);
    let mut measured: Vec<(usize, &String, f64)> = ids
        .iter()
        .enumerate()
        .filter_map(|(i, id)| rate(id).map(|r| (i, id, r)))
        .collect();
    measured.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)));
    let mut out: Vec<String> = measured.into_iter().map(|(_, id, _)| id.clone()).collect();
    out.extend(ids.iter().filter(|id| rate(id).is_none()).cloned());
    if primary_first
        && let Some(p) = primary
        && let Some(pos) = out.iter().position(|id| id == p)
    {
        let id = out.remove(pos);
        out.insert(0, id);
    }
    out
}

/// `rows` with the enabled rows of `p`'s layers in [`speed_order`], ahead of every other
/// row (those keep their order). Only the order changes.
pub fn reorder_rows(
    p: &Preset,
    rows: &[Generation],
    rates: &HashMap<String, f64>,
) -> Vec<Generation> {
    let mut layered: Vec<(usize, &Generation)> = rows
        .iter()
        .filter(|r| r.runnable())
        .filter_map(|r| {
            let layer = p.layers.iter().find(|l| layer_matches(l, r))?;
            let at = STARTING_ORDER.iter().position(|s| s == layer)?;
            Some((at, r))
        })
        .collect();
    layered.sort_by_key(|(at, _)| *at);
    let ids: Vec<String> = layered.iter().map(|(_, r)| r.id.clone()).collect();
    let primary = layered
        .iter()
        .find(|(_, r)| r.primary)
        .map(|(_, r)| r.id.as_str());
    let order = speed_order(&ids, primary, rates, PRIMARY_FIRST);
    let mut out: Vec<Generation> = order
        .iter()
        .filter_map(|id| rows.iter().find(|r| &r.id == id).cloned())
        .collect();
    out.extend(rows.iter().filter(|r| !ids.contains(&r.id)).cloned());
    out
}

// --- applying ------------------------------------------------------------------------------

/// The primary moving from one row to another as a preset is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryChange {
    /// The row that was the primary (None: no enabled primary).
    pub from: Option<String>,
    /// The hayai-nova row that becomes it.
    pub to: String,
    /// The old primary stays as a layer of the preset: it writes
    /// `<Volume>.<name>.mokuro` from now on, so every volume is read by it again.
    pub from_reads_again: bool,
}

/// What applying a preset does to the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetPlan {
    pub rows: Vec<Generation>,
    /// Ids of the rows made for layers the list did not have.
    pub added: Vec<String>,
    /// Ids of the layers already there and enabled.
    pub kept: Vec<String>,
    /// Ids of the layers already there but disabled, enabled again.
    pub turned_on: Vec<String>,
    /// Ids of the enabled rows that are no layer of the preset, now disabled.
    pub turned_off: Vec<String>,
    pub primary_change: Option<PrimaryChange>,
}

impl PresetPlan {
    /// The models the added and re-enabled layers run that no row enabled before the
    /// change runs: what a machine may have to download.
    pub fn new_models(&self, before: &[Generation]) -> Vec<&'static str> {
        let had: BTreeSet<&str> = generations::enabled_generations(before)
            .flat_map(|r| [r.engine.clone(), r.effective_detector().to_string()])
            .filter_map(|m| {
                engines::engine(&m)
                    .map(|e| e.id)
                    .or_else(|| engines::detector(&m).map(|d| d.id))
            })
            .collect();
        let mut out = Vec::new();
        for id in self.added.iter().chain(&self.turned_on) {
            let Some(layer) = self.rows.iter().find(|r| &r.id == id).and_then(row_layer) else {
                continue;
            };
            for m in layer_models(layer) {
                if !had.contains(m) && !out.contains(&m) {
                    out.push(m);
                }
            }
        }
        out
    }
}

/// The list `rows` becomes under preset `p`, in queue order for `rates`
/// ([`reorder_rows`]). Never fails: whether to go ahead (a primary change, licences)
/// is the caller's to decide from the plan.
pub fn apply_preset(p: &Preset, rows: &[Generation], rates: &HashMap<String, f64>) -> PresetPlan {
    let mut out: Vec<Generation> = rows.to_vec();
    let mut claimed: Vec<String> = Vec::new();
    let mut plan = PresetPlan {
        rows: Vec::new(),
        added: Vec::new(),
        kept: Vec::new(),
        turned_on: Vec::new(),
        turned_off: Vec::new(),
        primary_change: None,
    };
    let old_primary = generations::primary_generation(rows).map(|g| g.id.clone());
    for layer in p.layers {
        // A row that already reads as the layer: the old primary first (so a hayai-nova
        // primary stays the primary), then an enabled one, then any, in list order.
        let pick = |want: &dyn Fn(&Generation) -> bool| {
            out.iter()
                .position(|r| !claimed.contains(&r.id) && layer_matches(layer, r) && want(r))
        };
        let found = pick(&|r| r.primary && r.runnable())
            .or_else(|| pick(&|r| r.runnable()))
            .or_else(|| pick(&|_| true));
        match found {
            Some(at) => {
                let row = &mut out[at];
                if row.enabled {
                    plan.kept.push(row.id.clone());
                } else {
                    plan.turned_on.push(row.id.clone());
                    row.enabled = true;
                }
                claimed.push(row.id.clone());
            }
            None => {
                let id = generations::mint_generation_id(out.iter().map(|r| r.id.as_str()));
                let name = generations::seed_generation_name(
                    layer,
                    None,
                    out.iter().map(|r| r.name.as_str()),
                );
                out.push(layer_row(layer, &id, &name, false));
                plan.added.push(id.clone());
                claimed.push(id);
            }
        }
    }
    let primary_id = out
        .iter()
        .find(|r| claimed.contains(&r.id) && layer_matches(PRIMARY_LAYER, r))
        .map(|r| r.id.clone());
    for row in &mut out {
        let in_preset = claimed.contains(&row.id);
        if !in_preset && row.runnable() {
            row.enabled = false;
            plan.turned_off.push(row.id.clone());
        }
        if row.retired.is_none() {
            row.primary = primary_id.as_deref() == Some(row.id.as_str());
        }
    }
    if let Some(to) = &primary_id
        && old_primary.as_deref() != Some(to.as_str())
    {
        plan.primary_change = Some(PrimaryChange {
            from_reads_again: old_primary.as_ref().is_some_and(|f| claimed.contains(f)),
            from: old_primary,
            to: to.clone(),
        });
    }
    plan.rows = reorder_rows(p, &out, rates);
    plan
}

// --- templates ---------------------------------------------------------------------------

/// A ready recipe for "Add generation" in the Custom editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Template {
    pub id: &'static str,
    pub label: &'static str,
    pub blurb: &'static str,
    /// The layer it is (engine id; its detector is [`layer_detector`]'s).
    pub layer: &'static str,
}

pub const TEMPLATES: &[Template] = &[
    Template {
        id: "balanced",
        label: "Balanced",
        blurb: "hayai-nova on the ppocr-manga detector: today's default recipe, good text on a card or a CPU.",
        layer: "hayai-nova",
    },
    Template {
        id: "accurate",
        label: "Highest accuracy",
        blurb: "nar-small reading whole text blocks: the most accurate on ordinary manga text. Japanese only.",
        layer: "nar-small",
    },
    Template {
        id: "fast-cpu",
        label: "Fast on CPU",
        blurb: "charspot-small finds each character of a block: quick without a card, and it leaves furigana out. Japanese only.",
        layer: "charspot-small",
    },
    Template {
        id: "lightest",
        label: "Lightest",
        blurb: "ppocr-manga alone: the smallest model, reads line by line on the CPU; also reads novels.",
        layer: "ppocr-manga",
    },
    Template {
        id: "display-text",
        label: "Display text and sound effects",
        blurb: "paddle-manga on the ppocr-manga detector: the best on display lettering and sound effects, and the largest download.",
        layer: "paddle-manga",
    },
];

// --- rates -------------------------------------------------------------------------------

/// The pages a volume is counted as in "volumes a day" (the benchmark's "what a
/// 200-page volume would take" uses the same).
pub const VOLUME_PAGES: f64 = 200.0;

/// A rate as a person reads it: always pages a minute, with as many decimals as keep a
/// slow rate from showing as 0, and roughly how many volumes a day that is.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLabel {
    pub pages_per_minute: f64,
    pub volumes_per_day: f64,
    /// `12 pages/min`.
    pub rate: String,
    /// `about 86 volumes a day`.
    pub volumes: String,
}

impl RateLabel {
    /// `12 pages/min · about 86 volumes a day`.
    pub fn text(&self) -> String {
        format!("{} · {}", self.rate, self.volumes)
    }
}

/// `12`, `1.5`, `0.43`, `0.0071`: whole from 10 up, one decimal from 1 up, two
/// significant digits below (never 0 for a rate above 0).
pub fn number_text(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "0".into();
    }
    let text = if value >= 10.0 {
        format!("{}", value.round() as u64)
    } else if value >= 1.0 {
        format!("{:.1}", (value * 10.0).round() / 10.0)
    } else {
        let digits = (1 - value.log10().floor() as i32).max(1) as usize;
        format!("{value:.digits$}")
    };
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        text
    }
}

/// `12 pages/min` for a rate in pages a second; None for no rate.
pub fn pages_per_minute_text(pages_per_second: f64) -> Option<String> {
    (pages_per_second.is_finite() && pages_per_second > 0.0)
        .then(|| format!("{} pages/min", number_text(pages_per_second * 60.0)))
}

/// The label of a rate in pages a second, None for no rate.
pub fn rate_label(pages_per_second: f64) -> Option<RateLabel> {
    let rate = pages_per_minute_text(pages_per_second)?;
    let ppm = pages_per_second * 60.0;
    let per_day = ppm * 60.0 * 24.0 / VOLUME_PAGES;
    let volumes = if per_day >= 1.0 {
        let n = number_text(per_day);
        format!("about {n} volume{} a day", if n == "1" { "" } else { "s" })
    } else {
        let days = (1.0 / per_day).round().max(2.0) as u64;
        format!("about one volume every {days} days")
    };
    Some(RateLabel {
        pages_per_minute: ppm,
        volumes_per_day: per_day,
        rate,
        volumes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parsed(v: serde_json::Value) -> Vec<Generation> {
        generations::parse_generation_list(&v).unwrap().rows
    }

    fn ids(rows: &[Generation]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    fn enabled_engines(rows: &[Generation]) -> Vec<&str> {
        generations::enabled_generations(rows)
            .map(|r| r.engine.as_str())
            .collect()
    }

    #[test]
    fn every_preset_has_hayai_nova_and_starting_order_layers() {
        for p in PRESETS {
            assert!(p.layers.contains(&PRIMARY_LAYER), "{}", p.id);
            let order: Vec<&str> = STARTING_ORDER
                .iter()
                .copied()
                .filter(|l| p.layers.contains(l))
                .collect();
            assert_eq!(order, p.layers, "{} is not in the starting order", p.id);
            for l in p.layers {
                assert!(engines::engine(l).is_some(), "{l}");
                let d = layer_effective_detector(l);
                assert!(engines::detector(d).is_some(), "{l}: {d}");
                assert!(
                    engines::mismatch(engines::engine(l).unwrap(), engines::detector(d).unwrap())
                        .is_none()
                );
            }
        }
        assert!(preset_classes(preset("open-licences").unwrap()).is_empty());
        assert_eq!(
            preset_classes(preset("everything").unwrap()),
            [LicenseClass::NonCommercial, LicenseClass::Gpl]
        );
    }

    #[test]
    fn block_readers_take_their_paired_detector() {
        assert_eq!(layer_detector("nar-small"), Some(NAR_SMALL_DETECTOR));
        assert_eq!(
            layer_detector("charspot-small"),
            Some(CHARSPOT_SMALL_DETECTOR)
        );
        assert_eq!(layer_detector("ppocr-manga"), None);
        assert_eq!(layer_effective_detector("ppocr-manga"), "ppocr-manga");
        assert_eq!(layer_detector("paddle-manga"), Some("ppocr-manga"));
        assert_eq!(layer_licences("nar-small"), ["CC-BY-NC-SA-4.0", "GPL-3.0"]);
        assert!(layer_licences("hayai-nova").is_empty());
        assert_eq!(layer_models("nar-small"), ["nar-small", "animetext-blocks"]);
        assert_eq!(layer_models("ppocr-manga"), ["ppocr-manga"]);
    }

    #[test]
    fn the_default_row_is_the_default_preset_anything_else_custom() {
        let fresh = generations::default_generations();
        assert_eq!(infer_preset(&fresh), DEFAULT_PRESET);
        assert!(list_matches(preset("default").unwrap(), &fresh));
        let two = parsed(json!([
            {"name": "hayai-nova", "engine": "hayai-nova", "primary": true},
            {"name": "nar-small", "engine": "nar-small", "detector": "animetext-blocks"}
        ]));
        assert_eq!(infer_preset(&two), CUSTOM);
        assert_eq!(
            effective_preset("default-then-accurate", &two),
            "default-then-accurate"
        );
        assert_eq!(effective_preset("everything", &two), CUSTOM);
        let tuned = parsed(json!([{"engine": "hayai-nova", "primary": true, "patch_budget": 256}]));
        assert_eq!(infer_preset(&tuned), CUSTOM);
        let fp16 = parsed(json!([{"engine": "hayai-nova", "primary": true, "precision": "fp16"}]));
        assert_eq!(infer_preset(&fp16), CUSTOM);
        assert_eq!(parse_preset_id(" everything ").unwrap(), "everything");
        assert_eq!(parse_preset_id("custom").unwrap(), CUSTOM);
        assert!(
            parse_preset_id("fastest")
                .unwrap_err()
                .contains("open-licences")
        );
    }

    #[test]
    fn each_preset_from_a_fresh_install() {
        let fresh = generations::default_generations();
        for p in PRESETS {
            let plan = apply_preset(p, &fresh, &HashMap::new());
            assert_eq!(enabled_engines(&plan.rows), p.layers, "{}", p.id);
            assert_eq!(plan.kept, ["g-1"], "{}", p.id);
            assert_eq!(plan.added.len(), p.layers.len() - 1);
            assert!(plan.turned_off.is_empty() && plan.primary_change.is_none());
            assert!(list_matches(p, &plan.rows), "{}", p.id);
            // The parse accepts it as a list, and it saves and loads the same.
            let saved: Vec<_> = plan.rows.iter().map(Generation::to_value).collect();
            assert_eq!(parsed(json!(saved)), plan.rows, "{}", p.id);
        }
        let plan = apply_preset(preset("everything").unwrap(), &fresh, &HashMap::new());
        let names: Vec<&str> = plan.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "hayai-nova",
                "ppocr-manga",
                "charspot-small",
                "nar-small",
                "paddle-manga"
            ]
        );
        assert_eq!(ids(&plan.rows), ["g-1", "g-2", "g-3", "g-4", "g-5"]);
        assert_eq!(plan.rows[3].detector.as_deref(), Some("animetext-blocks"));
        assert_eq!(plan.rows[1].detector, None);
        assert_eq!(
            plan.new_models(&fresh),
            [
                "charspot-small",
                "animetext-blocks",
                "nar-small",
                "paddle-manga"
            ]
        );
        // Nothing to fetch for the Default preset.
        assert!(
            apply_preset(preset("default").unwrap(), &fresh, &HashMap::new())
                .new_models(&fresh)
                .is_empty()
        );
    }

    /// Switching presets back and forth keeps every row's id and name; a row no preset
    /// holds is turned off, never removed, and comes back with its name.
    #[test]
    fn switching_presets_keeps_ids_and_names() {
        let none = HashMap::new();
        let fresh = generations::default_generations();
        let all = apply_preset(preset("everything").unwrap(), &fresh, &none).rows;
        let named = |rows: &[Generation]| -> Vec<(String, String, bool)> {
            let mut v: Vec<_> = rows
                .iter()
                .map(|r| (r.id.clone(), r.name.clone(), r.enabled))
                .collect();
            v.sort();
            v
        };
        let open = apply_preset(preset("open-licences").unwrap(), &all, &none);
        assert_eq!(open.rows.len(), 5, "nothing is removed");
        assert_eq!(open.turned_off.len(), 2);
        assert_eq!(
            enabled_engines(&open.rows),
            ["hayai-nova", "ppocr-manga", "paddle-manga"]
        );
        let back = apply_preset(preset("everything").unwrap(), &open.rows, &none);
        assert!(back.added.is_empty());
        assert_eq!(back.turned_on.len(), 2);
        assert_eq!(named(&back.rows), named(&all));
        let default = apply_preset(preset("default").unwrap(), &back.rows, &none);
        assert_eq!(enabled_engines(&default.rows), ["hayai-nova"]);
        assert_eq!(default.rows.len(), 5);
        assert!(default.primary_change.is_none());
        // Applying the preset that is already active changes nothing.
        let again = apply_preset(preset("default").unwrap(), &default.rows, &none);
        assert_eq!(again.rows, default.rows);
        assert!(
            again.added.is_empty() && again.turned_on.is_empty() && again.turned_off.is_empty()
        );
    }

    /// A hand-made row with a matching recipe is kept under its own name; one that
    /// differs (another detector) is turned off and the layer added beside it.
    #[test]
    fn hand_made_rows_are_kept_or_turned_off() {
        let rows = parsed(json!([
            {"id": "g-1", "name": "main", "engine": "hayai-nova", "primary": true, "precision": "bf16"},
            {"id": "g-7", "name": "nar", "engine": "nar-small", "detector": "animetext-blocks"},
            {"id": "g-8", "name": "nar-small", "engine": "nar-small", "detector": "ppocr-manga"},
        ]));
        let plan = apply_preset(
            preset("default-then-accurate").unwrap(),
            &rows,
            &HashMap::new(),
        );
        assert_eq!(plan.kept, ["g-1", "g-7"]);
        assert!(plan.added.is_empty());
        assert_eq!(plan.turned_off, ["g-8"]);
        let main = plan.rows.iter().find(|r| r.id == "g-1").unwrap();
        assert_eq!(
            (main.name.as_str(), main.precision.as_str()),
            ("main", "bf16")
        );
        let plan = apply_preset(preset("everything").unwrap(), &rows, &HashMap::new());
        let added: Vec<&str> = plan
            .added
            .iter()
            .map(|id| {
                plan.rows
                    .iter()
                    .find(|r| &r.id == id)
                    .unwrap()
                    .name
                    .as_str()
            })
            .collect();
        // `nar-small` is taken by the turned-off row, whose files keep that name.
        assert_eq!(added, ["ppocr-manga", "charspot-small", "paddle-manga"]);
        assert!(
            plan.rows
                .iter()
                .any(|r| r.id == "g-8" && !r.enabled && r.name == "nar-small")
        );
    }

    /// A primary that is not hayai-nova: the plan says so, and whether the old primary
    /// stays as a layer (and so is read again under its own name).
    #[test]
    fn a_primary_change_is_reported() {
        let rows = parsed(json!([
            {"id": "g-1", "name": "vl", "engine": "paddle-manga", "primary": true},
        ]));
        let plan = apply_preset(preset("default").unwrap(), &rows, &HashMap::new());
        let change = plan.primary_change.clone().unwrap();
        assert_eq!(change.from.as_deref(), Some("g-1"));
        assert!(!change.from_reads_again);
        assert_eq!(plan.turned_off, ["g-1"]);
        let new = plan.rows.iter().find(|r| r.id == change.to).unwrap();
        assert!(new.primary && new.engine == "hayai-nova");
        assert!(!plan.rows.iter().find(|r| r.id == "g-1").unwrap().primary);
        let plan = apply_preset(preset("open-licences").unwrap(), &rows, &HashMap::new());
        assert!(plan.primary_change.unwrap().from_reads_again);
        assert!(
            plan.rows
                .iter()
                .any(|r| r.id == "g-1" && r.enabled && !r.primary)
        );
        // A retired 0.5 primary keeps its row as loaded.
        let old = parsed(json!([{"name": "mokuro", "engine": "mokuro", "primary": true}]));
        let plan = apply_preset(preset("everything").unwrap(), &old, &HashMap::new());
        assert!(plan.primary_change.is_none());
        assert!(plan.rows.iter().any(|r| r.retired.is_some()));
    }

    fn rates(pairs: &[(&str, f64)]) -> HashMap<String, f64> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn order(r: &HashMap<String, f64>, primary_first: bool) -> Vec<String> {
        let ids: Vec<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        speed_order(&ids, Some("a"), r, primary_first)
    }

    #[test]
    fn speed_order_with_no_results_is_the_starting_order() {
        assert_eq!(order(&rates(&[]), true), ["a", "b", "c", "d", "e"]);
        assert_eq!(order(&rates(&[]), false), ["a", "b", "c", "d", "e"]);
        // A zero or broken rate is no result.
        assert_eq!(
            order(&rates(&[("e", 0.0), ("d", f64::NAN)]), false),
            ["a", "b", "c", "d", "e"]
        );
    }

    #[test]
    fn speed_order_puts_measured_rows_first_fastest_first() {
        // Partial results: the measured rows lead, the rest keep the starting order.
        let r = rates(&[("d", 2.0), ("b", 0.5)]);
        assert_eq!(order(&r, false), ["d", "b", "a", "c", "e"]);
        assert_eq!(order(&r, true), ["a", "d", "b", "c", "e"]);
        // Everything measured: a slow row sorts last.
        let r = rates(&[("a", 1.0), ("b", 3.0), ("c", 2.5), ("d", 0.9), ("e", 0.025)]);
        assert_eq!(order(&r, false), ["b", "c", "a", "d", "e"]);
        assert_eq!(order(&r, true), ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn speed_order_ties_keep_the_starting_order() {
        let r = rates(&[("c", 1.0), ("b", 1.0), ("e", 1.0)]);
        assert_eq!(order(&r, false), ["b", "c", "e", "a", "d"]);
    }

    /// Several machines: the caller adds up each machine's rate of a row (the
    /// library's combined rate) before ordering; a machine that has not measured a row
    /// adds nothing to it.
    #[test]
    fn speed_order_of_several_machines_uses_the_combined_rate() {
        let combine = |machines: &[&[(&str, f64)]]| {
            let mut out: HashMap<String, f64> = HashMap::new();
            for m in machines {
                for (id, r) in m.iter() {
                    *out.entry(id.to_string()).or_default() += r;
                }
            }
            out
        };
        // A card: b fast; a CPU box: c fast. Combined, b leads.
        let r = combine(&[&[("b", 3.0), ("c", 0.5)], &[("b", 0.2), ("c", 1.0)]]);
        assert_eq!(order(&r, true), ["a", "b", "c", "d", "e"]);
        let r = combine(&[
            &[("b", 0.1), ("c", 0.5)],
            &[("b", 0.2), ("c", 1.0), ("e", 0.01)],
        ]);
        assert_eq!(order(&r, true), ["a", "c", "b", "e", "d"]);
    }

    /// Reordering a preset's rows changes the order only: ids, names, the primary and
    /// the disabled rows (kept last) stay.
    #[test]
    fn reorder_rows_changes_only_the_order() {
        let fresh = generations::default_generations();
        let mut rows = apply_preset(preset("everything").unwrap(), &fresh, &HashMap::new()).rows;
        rows.push(layer_row("hayai-nova", "g-9", "old", false));
        rows.last_mut().unwrap().enabled = false;
        let p = preset("everything").unwrap();
        // On a CPU: ppocr-manga and charspot fastest, paddle-manga at 40 s a page.
        let r = rates(&[
            ("g-1", 0.5),
            ("g-2", 4.0),
            ("g-3", 2.0),
            ("g-4", 0.4),
            ("g-5", 0.025),
        ]);
        let sorted = reorder_rows(p, &rows, &r);
        assert_eq!(ids(&sorted), ["g-1", "g-2", "g-3", "g-4", "g-5", "g-9"]);
        let r = rates(&[
            ("g-1", 0.5),
            ("g-2", 4.0),
            ("g-3", 2.0),
            ("g-4", 0.6),
            ("g-5", 0.025),
        ]);
        let sorted = reorder_rows(p, &rows, &r);
        assert_eq!(ids(&sorted), ["g-1", "g-2", "g-3", "g-4", "g-5", "g-9"]);
        let r = rates(&[("g-5", 9.0)]);
        let sorted = reorder_rows(p, &rows, &r);
        assert_eq!(ids(&sorted), ["g-1", "g-5", "g-2", "g-3", "g-4", "g-9"]);
        let mut a = sorted.clone();
        let mut b = rows.clone();
        a.sort_by(|x, y| x.id.cmp(&y.id));
        b.sort_by(|x, y| x.id.cmp(&y.id));
        assert_eq!(a, b);
    }

    #[test]
    fn rate_labels_are_pages_a_minute_and_volumes_a_day() {
        // 40 s a page: 1.5 pages/min, about 10.8 volumes a day of 200 pages.
        let l = rate_label(1.0 / 40.0).unwrap();
        assert_eq!(l.rate, "1.5 pages/min");
        assert_eq!(l.volumes, "about 11 volumes a day");
        assert!((l.volumes_per_day - 10.8).abs() < 1e-9);
        assert_eq!(l.text(), "1.5 pages/min · about 11 volumes a day");
        // Fast: whole pages a minute.
        let l = rate_label(2.0).unwrap();
        assert_eq!(l.text(), "120 pages/min · about 864 volumes a day");
        // Slow: still pages a minute, never 0.
        let l = rate_label(1.0 / 150.0).unwrap();
        assert_eq!(l.rate, "0.4 pages/min");
        assert_eq!(l.volumes, "about 2.9 volumes a day");
        let l = rate_label(0.0007).unwrap();
        assert_eq!(l.rate, "0.042 pages/min");
        assert_eq!(l.volumes, "about one volume every 3 days");
        assert_eq!(number_text(3.0), "3");
        assert_eq!(number_text(0.43), "0.43");
        assert_eq!(number_text(9.96), "10");
        assert_eq!(
            rate_label(1.04 * 200.0 / 1440.0 / 60.0).unwrap().volumes,
            "about 1 volume a day"
        );
        assert!(rate_label(0.0).is_none() && rate_label(f64::NAN).is_none());
        assert_eq!(pages_per_minute_text(0.05).as_deref(), Some("3 pages/min"));
    }

    #[test]
    fn a_pools_edit_is_no_hand_edit_a_move_is() {
        let rows = apply_preset(
            preset("default-then-accurate").unwrap(),
            &generations::default_generations(),
            &HashMap::new(),
        )
        .rows;
        let mut tuned = rows.clone();
        tuned[1].pools.stage_workers.insert("engine".into(), 4);
        assert!(!hand_edited(&rows, &tuned));
        let mut moved = rows.clone();
        moved.swap(0, 1);
        assert!(hand_edited(&rows, &moved));
        let mut off = rows.clone();
        off[1].enabled = false;
        assert!(hand_edited(&rows, &off));
        let mut fp32 = rows.clone();
        fp32[1].precision = "fp32".into();
        assert!(hand_edited(&rows, &fp32));
    }

    #[test]
    fn templates_name_offered_layers() {
        assert_eq!(TEMPLATES.len(), 5);
        for t in TEMPLATES {
            assert!(STARTING_ORDER.contains(&t.layer), "{}", t.id);
        }
        assert_eq!(
            class_refusal("nar-small", &[LicenseClass::Gpl]).unwrap(),
            "nar-small needs a build with the nc-models feature"
        );
        assert!(
            class_refusal(
                "nar-small",
                &[LicenseClass::Gpl, LicenseClass::NonCommercial]
            )
            .is_none()
        );
        assert!(class_refusal("paddle-manga", &[]).is_none());
        assert!(
            class_refusal("charspot-small", &[])
                .unwrap()
                .contains("nc-models and gpl-models features")
        );
    }
}
