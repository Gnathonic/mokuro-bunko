//! Searching again: when a stored automatic benchmark result can no longer be relied
//! on, the automatic full search is asked for again by itself.
//!
//! What a result stored in the profile records beside its numbers: the benchmark
//! evidence version it was checked against (`evidence`) and the machine's lane count
//! when it was searched (`lanes`). A result is "automatic" when the full search governs
//! the pair: the row is not hand-set on this server, and the stored pools are none or
//! the ones an automatic benchmark wrote (`pools_autobench`).
//!
//! | reason     | when                                         | how it is asked |
//! |------------|----------------------------------------------|-----------------|
//! | `lanes`    | the result was searched under another lane count | owed: the claim path ([`Scheduler::autobench_kind`]); its searched widths are left out meanwhile |
//! | `evidence` | the result is older evidence than this server checks, once per (evidence, processor version) | owed: the claim path; its pools stay meanwhile |
//! | `refresh`  | a current result older than [`REFRESH_AFTER_SECONDS`] | only on an idle machine, last, and it never holds the queue: work there cancels it |
//!
//! `ocr.autobench` off switches all three off, as it does the automatic search.

use bunko_core::generations::Generation;
use serde_json::{Value, json};

use super::Scheduler;
use super::bench::BenchRequest;
use crate::ocr::profiles::{RowProfile, profile_key};
use crate::ocr::types::LOCAL;

/// A current automatic result older than this is searched again when its machine is
/// idle.
pub const REFRESH_AFTER_SECONDS: f64 = 30.0 * 86_400.0;

/// How often an idle machine is looked at for a refresh (its profile is read then).
pub const REFRESH_CHECK_SECONDS: f64 = 60.0;

/// `search_reason` of a run that searches again.
pub const REASON_LANES: &str = "lanes";
pub const REASON_EVIDENCE: &str = "evidence";
pub const REASON_REFRESH: &str = "refresh";

/// What the admin page and the log say for a reason.
pub fn reason_text(reason: &str) -> &'static str {
    match reason {
        REASON_LANES => "its lanes changed since its last search",
        REASON_EVIDENCE => "its last search was made by an older benchmark",
        REASON_REFRESH => "its last search is more than 30 days old",
        _ => "",
    }
}

fn bench_number(profile: &RowProfile, key: &str) -> Option<u64> {
    profile.bench.as_ref()?.get(key)?.as_u64()
}

/// The evidence version a stored result was checked against (none recorded: 0).
fn bench_evidence(profile: &RowProfile) -> u64 {
    bench_number(profile, "evidence").unwrap_or(0)
}

impl Scheduler {
    /// How many lanes `machine` works with (as [`Self::rebuild_lanes`] counts them):
    /// this server's `ocr.concurrency`, a processor's `max_sessions`. None: unknown.
    pub fn machine_lanes(&self, machine: &str) -> Option<u64> {
        let m = self.machine_by_name(machine)?;
        Some(if m.local {
            u64::from(self.settings.concurrency.max(1))
        } else {
            u64::from(m.max_sessions.max(1))
        })
    }

    /// The pair's stored result is automatic: the full search governs it there.
    fn automatic_result(&self, machine: &str, row: &Generation, profile: &RowProfile) -> bool {
        let hand_set = machine == LOCAL && !row.pools.is_empty();
        !hand_set && profile.bench.is_some() && (profile.pools.is_empty() || profile.autobench)
    }

    /// The stored result was searched under another lane count than the machine has.
    pub(super) fn lanes_changed(&self, machine: &str, profile: &RowProfile) -> bool {
        match (bench_number(profile, "lanes"), self.machine_lanes(machine)) {
            (Some(then), Some(now)) => then != now,
            _ => false,
        }
    }

    /// The processor version a search asked for evidence answers to.
    fn processor_version(&self, machine: &str) -> String {
        self.machine_by_name(machine)
            .map(|m| m.host.version.clone())
            .unwrap_or_default()
    }

    /// Why the automatic full search is owed again for a stored result (None: it is
    /// current). Read by [`Self::autobench_kind`], so it is owed through the ordinary
    /// path.
    pub fn search_again_reason(
        &self,
        machine: &str,
        row: &Generation,
        profile: &RowProfile,
    ) -> Option<&'static str> {
        if !self.automatic_result(machine, row, profile) {
            return None;
        }
        if self.lanes_changed(machine, profile) {
            return Some(REASON_LANES);
        }
        let current = u64::from(bunko_proto::BENCH_EVIDENCE);
        if bench_evidence(profile) < current {
            let asked = profile.evidence_asked.as_ref();
            let answered = asked
                .and_then(|a| a.get("evidence"))
                .and_then(Value::as_u64)
                == Some(current)
                && asked.and_then(|a| a.get("version")).and_then(Value::as_str)
                    == Some(self.processor_version(machine).as_str());
            if !answered {
                return Some(REASON_EVIDENCE);
            }
        }
        None
    }

    /// Why the automatic benchmark of `row` on `machine` searches again now, for the
    /// log and the panel (None: a first benchmark, or another reason of the existing
    /// rules).
    pub(super) fn owed_reason(&self, machine: &str, row: &Generation) -> Option<&'static str> {
        let profile =
            self.profiles
                .row(profile_key(machine), &row.id, Some(&row.output_affecting()))?;
        self.search_again_reason(machine, row, &profile)
    }

    /// The search asked again for an older result's evidence ended unverified: the
    /// processor cannot give this evidence. Not asked again until the evidence version
    /// or the processor's version moves.
    pub(super) fn evidence_search_unverified(&mut self, machine: &str, row: &Generation) {
        if self.owed_reason(machine, row) != Some(REASON_EVIDENCE) {
            return;
        }
        let asked = json!({
            "evidence": bunko_proto::BENCH_EVIDENCE,
            "version": self.processor_version(machine),
        });
        self.profiles.set_row_value(
            profile_key(machine),
            &row.id,
            Some(&row.output_affecting()),
            "evidence_asked",
            asked,
        );
    }

    /// A refresh of `row` on the machine `pid` is due: automatic benchmarks on, nothing
    /// owed for it (nor backing off), its stored automatic result current evidence and
    /// older than [`REFRESH_AFTER_SECONDS`]. `asked`: also not asked for within the
    /// first step of the failure backoff (a restart does not ask again at once).
    pub(super) fn refresh_due(&self, pid: &str, row: &Generation, asked: bool) -> bool {
        if !self.settings.autobench {
            return false;
        }
        let Some(machine) = self.machines.get(pid) else {
            return false;
        };
        let name = machine.name.clone();
        if machine.local && !self.settings.local_processing {
            return false;
        }
        let key = (profile_key(&name).to_string(), row.id.clone());
        if self
            .autobench
            .failed
            .get(&key)
            .is_some_and(|r| self.mono() < r.not_before)
        {
            return false;
        }
        if self.autobench_kind(pid, row).is_some() {
            return false;
        }
        let Some(profile) =
            self.profiles
                .row(profile_key(&name), &row.id, Some(&row.output_affecting()))
        else {
            return false;
        };
        if !self.automatic_result(&name, row, &profile)
            || bench_evidence(&profile) < u64::from(bunko_proto::BENCH_EVIDENCE)
        {
            return false;
        }
        let now = self.now();
        let at = profile
            .bench
            .as_ref()
            .and_then(|b| b.get("at"))
            .and_then(Value::as_str)
            .and_then(bunko_sched::py::parse_iso_timestamp);
        if at.is_none_or(|at| now - at < REFRESH_AFTER_SECONDS) {
            return false;
        }
        !asked
            || profile
                .refresh_asked_at
                .is_none_or(|t| now - t >= super::AUTOBENCH_RETRY_SECONDS)
    }

    /// Ask for one refresh on each idle machine that has one due (rows in their listed
    /// order). Behind everything else: only on a machine with no benchmark in its line,
    /// no claim, no lane that found work, and no runnable row owed there.
    pub(super) fn refresh_follow_up(&mut self) {
        // Not before the library's work is known: an idle-looking machine during the
        // first walk may have plenty to do.
        if !self.settings.autobench || self.stopping || self.walking || self.waiting_for_library {
            return;
        }
        let now = self.mono();
        let machines: Vec<(String, String)> = self
            .machines
            .values()
            .filter(|m| m.connected() && !m.installing() && m.pause.is_none())
            .map(|m| (m.pid.clone(), m.name.clone()))
            .collect();
        for (pid, name) in machines {
            if !self.quick_machine_idle(&name, &pid) {
                continue;
            }
            let key = profile_key(&name).to_string();
            if self
                .autobench
                .refresh_checked
                .get(&key)
                .is_some_and(|t| now - t < REFRESH_CHECK_SECONDS)
            {
                continue;
            }
            self.autobench.refresh_checked.insert(key.clone(), now);
            let rows: Vec<Generation> = self
                .enabled_rows()
                .into_iter()
                .filter(|r| self.refusal(&pid, r).is_none())
                .collect();
            if rows.iter().any(|r| {
                self.autobench_asked(&name, &r.id) || self.autobench_kind(&pid, r).is_some()
            }) {
                continue;
            }
            let Some(row) = rows.into_iter().find(|r| self.refresh_due(&pid, r, true)) else {
                continue;
            };
            self.refresh_request(&name, &row);
        }
    }

    fn refresh_request(&mut self, machine: &str, row: &Generation) {
        let key = (profile_key(machine).to_string(), row.id.clone());
        self.profiles.set_row_value(
            profile_key(machine),
            &row.id,
            Some(&row.output_affecting()),
            "refresh_asked_at",
            json!(self.now()),
        );
        let label = self
            .machine_by_name(machine)
            .map(|m| m.label())
            .unwrap_or_default();
        self.log(format!(
            "Benchmarking {} on {label} again while it is idle: {}",
            row.name,
            reason_text(REASON_REFRESH)
        ));
        self.autobench.asked.insert(key.clone());
        self.autobench.inflight.insert(key);
        let req = BenchRequest {
            key: row.id.clone(),
            processor: machine.to_string(),
            autobench: true,
            reason: Some(REASON_REFRESH),
            ..Default::default()
        };
        if let Err((_, body)) = self.bench_enqueue(req) {
            self.log(format!(
                "Could not benchmark {} on {label}: {}",
                row.name,
                body["error"].as_str().unwrap_or_default()
            ));
            self.autobench_settled(machine, &row.id, "refused");
        }
    }

    /// Work comes first: a refresh queued or running on `machine` is cancelled (an
    /// unfinished refresh changes nothing and is asked again after the backoff).
    pub(super) fn refresh_yield(&mut self, machine: &str) {
        let keys: Vec<String> = self
            .bench
            .lines
            .get(machine)
            .into_iter()
            .flatten()
            .filter(|r| super::bench::is_refresh(r))
            .map(|r| r.key.clone())
            .collect();
        for key in keys {
            self.log(format!(
                "Benchmark of {} on {machine}: the idle-time search gives way to work",
                self.row(&key).map_or(key.clone(), |r| r.name.clone())
            ));
            let _ = self.bench_cancel(&key, machine);
        }
    }
}
