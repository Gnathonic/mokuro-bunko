//! The order generations run in, and the measured rates it is decided from.
//!
//! The configuration's order is what a volume's files, the reader and the admin editor
//! follow, always. What *runs* first is [`bunko_core::presets::effective_order`]'s: the
//! configured order, except for an active named preset whose every runnable layer has a
//! measured rate, which runs fastest first. The configuration is never rewritten.
//!
//! The rates are the speeds the admin panel already shows for each model on each
//! machine ([`Scheduler::preset_speeds`], read unrounded through
//! [`Scheduler::machine_speeds`]): a machine's benchmark where its profile accepts one
//! for the row, else its measured real throughput. One rate per machine and row; a
//! row's library rate is the sum over machines, added in name order so going offline
//! never changes a sum. This server counts only while it runs OCR of its own; every
//! connected processor counts, then every remembered one (marked so).
//!
//! The snapshot is taken when something that can change it happens (settings, a stored
//! benchmark, a finished volume, a processor coming or going, a placement saved) and
//! once per message at most: [`Scheduler::settle_run_order`] runs at the end of a
//! message, before the lanes are filled. An order in force stays while no layer is more
//! than a tenth faster than the one just ahead of it
//! ([`presets::effective_order_from`]); startup, a settings change and a preset change
//! decide it afresh. A changed order changes what is offered next; nothing running is
//! stopped for it, and claims, volume owners, series turns, attempts and backoffs stay.

use std::collections::HashMap;
use std::sync::Arc;

use bunko_core::generations::Generation;
use bunko_core::presets::{self, RunOrderReason};

use super::Scheduler;
use crate::admin::ocr::{MachineRates, RowRate};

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

impl Scheduler {
    /// The rates snapshot as it is now: [`Scheduler::machine_speeds`], every row not
    /// retired (the preset picker shows what a layer turned on again ran at).
    pub fn rate_snapshot_now(&self) -> Vec<MachineRates> {
        self.machine_speeds(true)
            .into_iter()
            .map(|m| MachineRates {
                remembered: !m.connected && !m.local,
                rates: m
                    .rows
                    .iter()
                    .filter_map(|(row, speed)| {
                        let (rate, bench) = speed.rate()?;
                        let rate = if bench {
                            RowRate::benchmark(rate)
                        } else {
                            RowRate::processing(rate)
                        };
                        Some((row.id.clone(), rate))
                    })
                    .collect::<HashMap<_, _>>(),
                machine: m.name,
                local: m.local,
            })
            .collect()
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

    /// The decision in force, whole: the rates, the ids in the order they run and why
    /// (one read, so an admin answer never mixes two decisions).
    pub fn run_order_view(&mut self) -> RunOrderView {
        self.settle_run_order();
        RunOrderView {
            rates: self.run_order.rates.clone(),
            ids: self.run_order.ids.clone(),
            reason: self.run_order.reason,
        }
    }
}

/// [`Scheduler::run_order_view`]: one decision of the run order.
#[derive(Debug, Clone)]
pub struct RunOrderView {
    pub rates: Arc<Vec<MachineRates>>,
    /// The runnable rows' ids, in the order they run.
    pub ids: Vec<String>,
    pub reason: RunOrderReason,
}

/// How the log and the queue page say why the order is what it is.
pub fn run_order_words(reason: RunOrderReason) -> &'static str {
    match reason {
        RunOrderReason::Configured => "the configured order",
        RunOrderReason::Waiting => "the configured order until every generation is measured",
        RunOrderReason::Measured => "fastest first, by measured speed",
    }
}
