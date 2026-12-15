//! The order generations run in, and the measured rates it is decided from.
//!
//! The configuration's order is what a volume's files, the reader and the admin editor
//! follow, always. What *runs* first is [`bunko_core::presets::effective_order`]'s: the
//! configured order, except for an active named preset whose every runnable layer has a
//! measured rate, which runs fastest first. The configuration is never rewritten.
//!
//! The rates are one snapshot ([`Scheduler::rate_snapshot_now`]), per machine and row:
//! * a **confirmed benchmark** (stored by [`super::bench`] only when proven complete and
//!   not superseded): the rules it was proven by are this version's, its outcome is
//!   `complete`, its recipe and precision mode are the row's ([`Profiles::row_in`]),
//!   and a connected machine still has the hardware it was measured on. Each is a
//!   positive test, so any other outcome (an estimate, an older release's result) is no
//!   confirmed benchmark;
//! * else the machine's recent volumes of the row as they really ran (its profile's
//!   runs, kept per recipe, contended ones left out).
//!
//! This server counts only while it runs OCR of its own. Every connected processor
//! counts, then every remembered one (marked so). A row's library rate is the sum over
//! machines, each once.
//!
//! The snapshot is taken when something that can change it happens (settings, a stored
//! benchmark, a finished volume, a processor coming or going) and once per message at
//! most: [`Scheduler::settle_run_order`] runs at the end of a message, before the lanes
//! are filled. A changed order changes what is offered next; nothing running is
//! stopped for it, and claims, volume owners, series turns, attempts and backoffs stay.

use std::collections::HashMap;
use std::sync::Arc;

use bunko_core::generations::Generation;
use bunko_core::presets::{self, RunOrderReason};
use bunko_sched::bench::evidence;
use serde_json::{Map, Value};

use super::Scheduler;
use super::bench_verify::VERIFIED_BY;
use crate::admin::ocr::{MachineRates, RowRate};
use crate::ocr::profiles::{Formats, profile_key};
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
}

impl Default for RunOrder {
    fn default() -> Self {
        RunOrder {
            rates: Arc::new(Vec::new()),
            ids: Vec::new(),
            reason: RunOrderReason::Configured,
            dirty: true,
        }
    }
}

/// Each row's rate summed over the machines that measured it, in pages a second. A
/// machine that has not measured a row adds nothing to it.
pub fn combined_rates(list: &[MachineRates]) -> HashMap<String, f64> {
    let mut out: HashMap<String, f64> = HashMap::new();
    for m in list {
        for (id, r) in &m.rates {
            if let Some(v) = r.usable() {
                *out.entry(id.clone()).or_default() += v;
            }
        }
    }
    out
}

/// A stored benchmark's rate when it is a confirmed one: proven by this version's
/// rules, complete, a finite rate above 0, and (`hardware_now`: the machine is
/// connected) measured on the hardware the machine has now.
pub fn confirmed_bench_rate(
    bench: &Map<String, Value>,
    hardware_now: Option<&Value>,
) -> Option<f64> {
    if bench.get("verified_by").and_then(Value::as_u64) != Some(VERIFIED_BY) {
        return None;
    }
    if bench.get("outcome").and_then(Value::as_str) != Some(evidence::COMPLETE) {
        return None;
    }
    if let Some(now) = hardware_now
        && bench.get("hardware") != Some(now)
    {
        return None;
    }
    bench
        .get("pages_per_second")
        .and_then(Value::as_f64)
        .filter(|r| r.is_finite() && *r > 0.0)
}

impl Scheduler {
    /// The rates snapshot as it is now (reads each machine's profile once).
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
            out.push(self.machine_rates(LOCAL, &rows));
        }
        let mut names: Vec<String> = self
            .machines
            .values()
            .filter(|m| !m.local && m.connected())
            .map(|m| m.name.clone())
            .collect();
        names.sort();
        let mut remembered: Vec<String> = self
            .profiles
            .names()
            .into_iter()
            .filter(|n| !names.contains(n))
            .collect();
        remembered.sort();
        names.extend(remembered);
        for name in names {
            out.push(self.machine_rates(&name, &rows));
        }
        out
    }

    fn machine_rates(&self, name: &str, rows: &[&Generation]) -> MachineRates {
        let connected = self.machine_by_name(name).is_some_and(|m| m.connected());
        let key = profile_key(name);
        let profile = self.profiles.load(key);
        let hardware = connected.then(|| self.bench_hardware(name));
        let mut rates = HashMap::new();
        for row in rows {
            let formats = if connected {
                self.machine_formats(name, row)
            } else {
                None
            };
            let Some(entry) = self.profiles.row_in(
                &profile,
                key,
                &row.id,
                Some(&row.output_affecting()),
                &row.precision,
                if connected {
                    Formats::Known(formats.as_ref())
                } else {
                    Formats::Recorded
                },
            ) else {
                continue;
            };
            let bench = entry
                .bench
                .as_ref()
                .and_then(|b| confirmed_bench_rate(b, hardware.as_ref()))
                .map(RowRate::benchmark);
            let rate = bench.or_else(|| {
                let runs = Value::Object(entry.runs);
                bunko_sched::throughput::profile_throughput(Some(&runs))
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
            self.run_order_changed();
        }
    }

    /// Something the run order depends on changed: it is decided again at the end of
    /// this message, before any lane takes work.
    pub fn run_order_changed(&mut self) {
        self.run_order.dirty = true;
    }

    /// Decide the run order again if anything it depends on changed. A new order is
    /// published (the queue's caches are bumped) and logged; nothing running stops.
    pub fn settle_run_order(&mut self) {
        if !self.run_order.dirty {
            return;
        }
        self.run_order.dirty = false;
        let rates = self.rate_snapshot_now();
        let (ids, reason) = presets::effective_order(
            &self.settings.preset,
            &self.settings.rows,
            &combined_rates(&rates),
        );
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
