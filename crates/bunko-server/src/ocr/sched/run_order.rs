//! The order generations run in, and the measured rates it is decided from.
//!
//! The configuration's order is what a volume's files, the reader and the admin editor
//! follow, always. What *runs* first is [`bunko_core::presets::effective_order`]'s: the
//! configured order, except for an active named preset whose every runnable layer has a
//! measured rate, which runs fastest first. The configuration is never rewritten.
//!
//! The rates are one snapshot ([`Scheduler::rate_snapshot_now`]), per machine and row.
//! A rate counts only when it positively describes how that machine runs the row now:
//! its recipe, its precision mode (where the engine has one), the machine's hardware
//! and the device placement it runs the row at ([`order_identity`]). A connected
//! machine is judged by what it registered now, one that is not by what it last
//! registered (its profile's host and catalog). Anything that cannot be identified,
//! an older release's result among them, is left out. In turn:
//! * a **confirmed benchmark** (stored by [`super::bench`] only when proven complete and
//!   not superseded): proven by this version's rules, outcome `complete`, measured as
//!   the machine runs the row now;
//! * on this server, the full result `.ocr-bench.json` keeps, judged the same way (a
//!   result stored before benchmarks carried what they measured);
//! * else the machine's recent volumes of the row, as they ran (`order_runs`, kept
//!   with what they ran as and started again when that changes; contended ones are
//!   left out).
//!
//! The queue's estimates and the pools read the profile's own `runs` as before: none of
//! this changes them.
//!
//! This server counts only while it runs OCR of its own. Every connected processor
//! counts, then every remembered one (marked so). A row's library rate is the sum over
//! machines, each once, added in name order so going offline never changes a sum.
//!
//! The snapshot is taken when something that can change it happens (settings, a stored
//! benchmark, a finished volume, a processor coming or going, a placement saved) and
//! once per message at most: [`Scheduler::settle_run_order`] runs at the end of a
//! message, before the lanes are filled. An order in force stays while no layer is more
//! than a tenth faster than the one ahead of it ([`presets::effective_order_from`]). A
//! changed order changes what is offered next; nothing running is stopped for it, and
//! claims, volume owners, series turns, attempts and backoffs stay.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bunko_core::generations::{Generation, parse_bench_spec};
use bunko_core::presets::{self, RunOrderReason};
use bunko_proto::{Catalog, HostInfo};
use bunko_sched::bench::evidence;
use serde_json::{Map, Value, json};

use super::Scheduler;
use super::bench_verify::VERIFIED_BY;
use super::registry::lenient_catalog;
use crate::admin::ocr::{MachineRates, RowRate};
use crate::ocr::profiles::{
    LOCAL_PROFILE, POOL_AUTO, holds_pools, machine_pools, profile_key, recipe_value, runner_pools,
};
use crate::ocr::types::LOCAL;

/// The run order in force and the snapshot it was decided from.
#[derive(Debug, Clone)]
pub struct RunOrder {
    pub rates: Arc<Vec<MachineRates>>,
    /// The runnable rows' ids, in the order they run.
    pub ids: Vec<String>,
    pub reason: RunOrderReason,
    /// Something it depends on changed: decide it again before the next claim.
    pub dirty: bool,
    /// No order is in force to keep (startup, a settings or preset change): the next
    /// decision is strictly fastest first.
    pub afresh: bool,
}

impl Default for RunOrder {
    fn default() -> Self {
        RunOrder {
            rates: Arc::new(Vec::new()),
            ids: Vec::new(),
            reason: RunOrderReason::Configured,
            dirty: true,
            afresh: true,
        }
    }
}

/// Each row's rate summed over the machines that measured it, in pages a second. A
/// machine that has not measured a row adds nothing to it. Machines are added in name
/// order, whatever order the list has, so a sum never moves by rounding alone.
pub fn combined_rates(list: &[MachineRates]) -> HashMap<String, f64> {
    let mut machines: Vec<&MachineRates> = list.iter().collect();
    machines.sort_by(|a, b| a.machine.cmp(&b.machine));
    let mut out: HashMap<String, f64> = HashMap::new();
    for m in machines {
        for (id, r) in &m.rates {
            if let Some(v) = r.usable() {
                *out.entry(id.clone()).or_default() += v;
            }
        }
    }
    out
}

/// What a machine is, as a result is tied to: its devices and the host's processor,
/// card, backend, system and cores (not which release runs on it).
pub fn hardware_of(host: &HostInfo, catalog: &Catalog) -> Value {
    json!({
        "devices": catalog.devices,
        "host": {
            "cpu": host.cpu,
            "gpu": host.gpu,
            "backend": host.backend,
            "os": host.os,
            "cores": host.cores,
        },
    })
}

/// [`hardware_of`] the machine as it last registered (its profile's host and catalog);
/// `null` when the profile does not say.
pub fn recorded_hardware(profile: &Map<String, Value>) -> Value {
    let (Some(host @ Value::Object(_)), Some(catalog @ Value::Object(_))) =
        (profile.get("host"), profile.get("catalog"))
    else {
        return Value::Null;
    };
    match serde_json::from_value::<HostInfo>(host.clone()) {
        Ok(host) => hardware_of(&host, &lenient_catalog(catalog)),
        Err(_) => Value::Null,
    }
}

/// A device placement as compared: the stages pinned to a device (`auto` and unset are
/// the same thing: the runner decides).
fn placement_of(table: Option<&Value>) -> Option<Value> {
    let table = table?.as_object()?;
    let pins: BTreeMap<&str, &str> = table
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|v| (k.as_str(), v)))
        .filter(|(_, v)| !v.is_empty() && *v != POOL_AUTO)
        .collect();
    Some(json!(pins))
}

/// [`placement_of`] a session's placement as sent ([`bunko_proto::PoolsSpec`]).
pub fn placement_value(stage_device: &BTreeMap<String, String>) -> Value {
    let pins: BTreeMap<&str, &str> = stage_device
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .filter(|(_, v)| !v.is_empty() && *v != POOL_AUTO)
        .collect();
    json!(pins)
}

/// The precision mode a row runs at, where its engine has one.
fn row_mode(row: &Generation) -> Value {
    if !row.precision_applies() {
        return Value::Null;
    }
    json!(
        bunko_sched::precision::normalize_mode(Some(&row.precision))
            .unwrap_or(bunko_sched::precision::DEFAULT_MODE)
    )
}

/// What a rate is measured as, compared whole: the row's recipe and precision mode, the
/// machine's hardware ([`hardware_of`]) and the device placement it ran at. None when
/// the hardware is not known: such a rate cannot be identified.
pub fn order_identity(row: &Generation, hardware: &Value, placement: Value) -> Option<Value> {
    if !hardware.is_object() {
        return None;
    }
    Some(json!({
        "recipe": recipe_value(&row.output_affecting()),
        "mode": row_mode(row),
        "hardware": hardware,
        "placement": placement,
    }))
}

/// [`order_identity`] of a finished benchmark (`data` as the run holds it, and as
/// `.ocr-bench.json` keeps it): `row` as measured, the hardware it was measured on and
/// the placement its winning trial ran at.
pub fn bench_identity(row: &Generation, data: &Map<String, Value>) -> Option<Value> {
    let placement = placement_of(data.get("best")?.get("stage_device"))?;
    order_identity(row, data.get("hardware")?, placement)
}

/// A stored benchmark's rate when it is a confirmed one: proven by this version's
/// rules, complete, a finite rate above 0, and measured as the machine runs the row now
/// (`identity`).
pub fn confirmed_bench_rate(bench: &Map<String, Value>, identity: &Value) -> Option<f64> {
    if bench.get("verified_by").and_then(Value::as_u64) != Some(VERIFIED_BY) {
        return None;
    }
    if bench.get("outcome").and_then(Value::as_str) != Some(evidence::COMPLETE) {
        return None;
    }
    if bench.get("identity") != Some(identity) {
        return None;
    }
    bench
        .get("pages_per_second")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
}

/// A full result from `.ocr-bench.json` (this server's) as a rate: done, proven by this
/// version's rules, complete, kept (not superseded), a whole benchmark, and measured as
/// this server runs the row now.
fn saved_result_rate(data: &Map<String, Value>, identity: &Value) -> Option<f64> {
    if data.get("state").and_then(Value::as_str) != Some("done")
        || data.get("verified_by").and_then(Value::as_u64) != Some(VERIFIED_BY)
        || data.get("outcome").and_then(Value::as_str) != Some(evidence::COMPLETE)
        || data.get("superseded").is_some_and(|v| !v.is_null())
        || data.get("precision_only").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let measured = parse_bench_spec(data.get("spec")?).ok()?;
    if bench_identity(&measured, data).as_ref() != Some(identity) {
        return None;
    }
    data.get("best")?
        .get("pages_per_second")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
}

/// A profile's entry for `row` (None when absent or kept for another recipe).
fn row_entry<'a>(
    profile: &'a Map<String, Value>,
    row: &Generation,
) -> Option<&'a Map<String, Value>> {
    let entry = profile.get("rows")?.get(&row.id)?.as_object()?;
    match entry.get("recipe") {
        Some(stored) if !stored.is_null() && *stored != recipe_value(&row.output_affecting()) => {
            None
        }
        _ => Some(entry),
    }
}

impl Scheduler {
    /// The rates snapshot as it is now (each machine's profile read once).
    pub fn rate_snapshot_now(&self) -> Vec<MachineRates> {
        // Disabled rows too: the preset picker shows what a layer turned on again ran at.
        let rows: Vec<&Generation> = self
            .settings
            .rows
            .iter()
            .filter(|r| r.retired.is_none())
            .collect();
        let mut out = Vec::new();
        if rows.is_empty() {
            return out;
        }
        if self.settings.local_processing {
            let profile = self.profiles.load(LOCAL_PROFILE);
            out.push(self.machine_rates(LOCAL, &profile, &rows));
        }
        let mut named = self.profiles.named();
        let mut connected: Vec<String> = self
            .machines
            .values()
            .filter(|m| !m.local && m.connected())
            .map(|m| m.name.clone())
            .collect();
        connected.sort();
        for name in &connected {
            let profile = named
                .iter()
                .position(|(n, _)| n == name)
                .map(|i| named.swap_remove(i).1)
                .unwrap_or_default();
            out.push(self.machine_rates(name, &profile, &rows));
        }
        named.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, profile) in &named {
            out.push(self.machine_rates(name, profile, &rows));
        }
        out
    }

    /// How `machine` runs `row` now, as [`order_identity`] says it: None when it cannot
    /// be told (the machine has never registered its hardware).
    pub fn order_identity_of(&self, machine: &str, row: &Generation) -> Option<Value> {
        let key = profile_key(machine);
        let profile = self.profiles.load(key);
        self.identity_in(machine, &profile, row)
    }

    fn identity_in(
        &self,
        machine: &str,
        profile: &Map<String, Value>,
        row: &Generation,
    ) -> Option<Value> {
        let hardware = if self.machine_by_name(machine).is_some_and(|m| m.connected()) {
            self.bench_hardware(machine)
        } else {
            recorded_hardware(profile)
        };
        // Its placement as a session there is opened with ([`Scheduler::row_spec`]).
        let stored = row_entry(profile, row)
            .and_then(|e| e.get("pools"))
            .filter(|p| holds_pools(Some(p)))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let pools = runner_pools(&machine_pools(&stored, &row.pools.to_value()));
        let placement = placement_of(pools.get("stage_device")).unwrap_or_else(|| json!({}));
        order_identity(row, &hardware, placement)
    }

    fn machine_rates(
        &self,
        name: &str,
        profile: &Map<String, Value>,
        rows: &[&Generation],
    ) -> MachineRates {
        let connected = self.machine_by_name(name).is_some_and(|m| m.connected());
        // `.ocr-bench.json`, read at most once, and only if a row needs it.
        let mut saved: Option<Map<String, Value>> = None;
        let mut rates = HashMap::new();
        for row in rows {
            let Some(identity) = self.identity_in(name, profile, row) else {
                continue;
            };
            let entry = row_entry(profile, row);
            let bench = entry
                .and_then(|e| e.get("bench"))
                .and_then(Value::as_object)
                .and_then(|b| confirmed_bench_rate(b, &identity));
            let bench = bench.or_else(|| {
                if name != LOCAL {
                    return None;
                }
                let saved = saved.get_or_insert_with(|| {
                    bunko_sched::bench_file::BenchFile::new(&self.storage()).load()
                });
                saved
                    .get(&row.id)
                    .and_then(Value::as_object)
                    .and_then(|d| saved_result_rate(d, &identity))
            });
            let rate = bench.map(RowRate::benchmark).or_else(|| {
                let runs = entry?
                    .get("order_runs")
                    .filter(|r| r.get("identity") == Some(&identity))?;
                bunko_sched::throughput::profile_throughput(Some(runs))
                    .map(|t| t.pages_per_second())
                    .filter(|r| r.is_finite() && *r > 0.0)
                    .map(RowRate::processing)
            });
            if let Some(r) = rate {
                rates.insert(row.id.clone(), r);
            }
        }
        MachineRates {
            machine: name.to_string(),
            local: name == LOCAL,
            remembered: !connected && name != LOCAL,
            rates,
        }
    }

    /// `ocr.preset` changed and the rows did not (Custom chosen for the same list, or
    /// the preset the list already holds): only the run order is decided again. No
    /// rescan, no cancelled work.
    pub fn set_preset(&mut self, preset: String) {
        if self.settings.preset != preset {
            self.settings.preset = preset;
            self.decide_run_order_afresh();
        }
    }

    /// Something the run order depends on changed: it is decided again at the end of
    /// this message, before any lane takes work.
    pub fn run_order_changed(&mut self) {
        self.run_order.dirty = true;
    }

    /// [`Self::run_order_changed`] with no order in force to keep (settings or the
    /// preset changed): the next decision is strictly fastest first.
    pub fn decide_run_order_afresh(&mut self) {
        self.run_order.dirty = true;
        self.run_order.afresh = true;
    }

    /// Decide the run order again if anything it depends on changed. A new order is
    /// published (the queue's caches are bumped) and logged; nothing running stops.
    pub fn settle_run_order(&mut self) {
        if !self.run_order.dirty {
            return;
        }
        self.run_order.dirty = false;
        let rates = self.rate_snapshot_now();
        let current = (!self.run_order.afresh).then_some(self.run_order.ids.as_slice());
        let (ids, reason) = presets::effective_order_from(
            &self.settings.preset,
            &self.settings.rows,
            &combined_rates(&rates),
            current,
        );
        self.run_order.afresh = false;
        self.run_order.rates = Arc::new(rates);
        if ids == self.run_order.ids && reason == self.run_order.reason {
            return;
        }
        let was_measured = self.run_order.reason == RunOrderReason::Measured;
        self.run_order.ids = ids;
        self.run_order.reason = reason;
        self.bump();
        self.bump_page();
        if reason == RunOrderReason::Measured || was_measured {
            let names: Vec<String> = self.run_rows().iter().map(|r| r.name.clone()).collect();
            self.log(format!(
                "OCR run order is now {} ({})",
                names.join(", "),
                run_order_words(reason)
            ));
        }
    }

    /// The runnable rows in the order they run (the configured order unless every
    /// layer of the active preset is measured). Files, manifests and the reader follow
    /// [`Scheduler::enabled_rows`] instead.
    pub fn run_rows(&self) -> Vec<Generation> {
        let mut rows = self.enabled_rows();
        let at = |id: &str| {
            self.run_order
                .ids
                .iter()
                .position(|x| x == id)
                .unwrap_or(usize::MAX)
        };
        // Stable: a row the order does not know yet keeps its configured place at the end.
        rows.sort_by_key(|r| at(&r.id));
        rows
    }

    /// Why the rows run in [`Scheduler::run_rows`] order.
    pub fn run_order_reason(&self) -> RunOrderReason {
        self.run_order.reason
    }

    /// The rates snapshot the run order was last decided from.
    pub fn rate_snapshot(&self) -> Arc<Vec<MachineRates>> {
        self.run_order.rates.clone()
    }
}

/// How the log and the queue page say why the order is what it is.
pub fn run_order_words(reason: RunOrderReason) -> &'static str {
    match reason {
        RunOrderReason::Configured => "the configured order",
        RunOrderReason::Waiting => "the configured order until every generation is measured",
        RunOrderReason::Measured => "fastest first, by measured speed",
    }
}
