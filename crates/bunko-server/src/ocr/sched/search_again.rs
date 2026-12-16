//! Searching again: when the automatic settings of a row on a machine can no longer be
//! relied on, the automatic full search is asked for again by itself.
//!
//! What the rules judge is the record of the automatic full search that last decided
//! the settings, kept with them in the profile (`pools_autobench`): the benchmark
//! evidence version it was checked against (`evidence`), the machine's lane count
//! (`lanes`) and when (`at`, epoch seconds). Only an automatic full search that stored,
//! replaced or cleared the automatic settings writes it, in the same profile write; a
//! benchmark by hand and a precision-only one leave it as it is. Settings marked
//! automatic with no record (written before it was kept) read as the oldest evidence.
//!
//! | reason     | when                                                          |
//! |------------|---------------------------------------------------------------|
//! | `lanes`    | the settings were searched under another lane count; their widths are left out meanwhile |
//! | `evidence` | the settings were checked against older benchmark evidence than this server asks for |
//! | `refresh`  | the settings are older than [`REFRESH_AFTER_SECONDS`] and the machine is idle |
//!
//! Each is the ordinary automatic full search, owed through
//! [`Scheduler::autobench_kind`]: same queue, same hold, same watchdog, same backoff.
//! Lanes and evidence are owed by a claim like a first search; a refresh is asked for
//! only by [`Scheduler::refresh_follow_up`], at most once a day. After a search asked
//! again ends unverified, nothing more is asked again of that processor version at that
//! evidence version (`evidence_asked`). `ocr.autobench` off switches all of it off.

use std::collections::HashSet;

use bunko_core::generations::Generation;
use serde_json::{Map, Value, json};

use super::Scheduler;
use crate::ocr::profiles::{RowProfile, profile_key};
use crate::ocr::types::LOCAL;

/// Automatic settings older than this are searched again when their machine is idle.
pub const REFRESH_AFTER_SECONDS: f64 = 30.0 * 86_400.0;

/// A refresh asked for is not asked for again before this (unless a verified result
/// was stored meanwhile).
pub const REFRESH_AGAIN_SECONDS: f64 = 86_400.0;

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

fn record_number(profile: &RowProfile, key: &str) -> Option<u64> {
    profile.auto_search.get(key)?.as_u64()
}

/// The evidence version the automatic settings were checked against (none recorded: 0).
fn record_evidence(profile: &RowProfile) -> u64 {
    record_number(profile, "evidence").unwrap_or(0)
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

    /// The record an automatic full search finishing now on `machine` keeps with the
    /// settings it decided.
    pub(super) fn auto_search_record(&self, machine: &str) -> Map<String, Value> {
        let mut record = Map::new();
        record.insert("evidence".into(), json!(bunko_proto::BENCH_EVIDENCE));
        if let Some(lanes) = self.machine_lanes(machine) {
            record.insert("lanes".into(), json!(lanes));
        }
        record.insert("at".into(), json!(self.now()));
        record
    }

    /// The row's settings on `machine` are automatic: an automatic full search decided
    /// them (marked), and the row is not hand-set on this server.
    fn automatic_settings(machine: &str, row: &Generation, profile: &RowProfile) -> bool {
        let hand_set = machine == LOCAL && !row.pools.is_empty();
        !hand_set && profile.autobench
    }

    /// The automatic settings were searched under another lane count than the machine
    /// has.
    pub(super) fn lanes_changed(&self, machine: &str, profile: &RowProfile) -> bool {
        match (record_number(profile, "lanes"), self.machine_lanes(machine)) {
            (Some(then), Some(now)) => then != now,
            _ => false,
        }
    }

    /// The marked widths in `profile` are left out (rule 1): searched under another
    /// lane count, and automatic benchmarks are on.
    pub(super) fn widths_left_out(&self, machine: &str, profile: &RowProfile) -> bool {
        self.settings.autobench && profile.autobench && self.lanes_changed(machine, profile)
    }

    /// For the admin payload: the machines (profile keys) where the marked widths of
    /// `row` are left out now.
    pub fn widths_left_out_on(&self, row: &Generation) -> HashSet<String> {
        let recipe = row.output_affecting();
        self.machines
            .values()
            .filter(|m| {
                self.profiles
                    .row(profile_key(&m.name), &row.id, Some(&recipe))
                    .is_some_and(|p| self.widths_left_out(&m.name, &p))
            })
            .map(|m| profile_key(&m.name).to_string())
            .collect()
    }

    /// The processor version a search asked again answers to.
    pub(super) fn processor_version(&self, machine: &str) -> String {
        self.machine_by_name(machine)
            .map(|m| m.host.version.clone())
            .unwrap_or_default()
    }

    /// The machine's processor, at the version it runs now, answered a benchmark at
    /// older evidence than this server asks for: it cannot give a result this server
    /// keeps, for any row. No automatic search is asked of it (full, precision-only,
    /// refresh) until it registers with another version; OCR runs untuned meanwhile and
    /// a benchmark by hand still runs, its result shown and not kept.
    pub fn evidence_unavailable(&self, machine: &str) -> bool {
        self.autobench
            .old_evidence
            .get(profile_key(machine))
            .is_some_and(|v| *v == self.processor_version(machine))
    }

    /// A benchmark on `machine` was answered at evidence `answered`, below what this
    /// server asks for: remember that its processor version cannot give it.
    pub(super) fn note_old_evidence(&mut self, machine: &str, answered: u64) {
        let version = self.processor_version(machine);
        tracing::warn!(
            "{machine}: its processor ({version}) answers benchmarks at evidence {answered}, this server keeps only {}; no automatic benchmark is asked of it until it is updated",
            bunko_proto::BENCH_EVIDENCE
        );
        self.autobench
            .old_evidence
            .insert(profile_key(machine).to_string(), version);
    }

    /// A search asked again ended unverified under this server's evidence version and
    /// the machine's processor version now, or that version is known to answer at older
    /// evidence ([`Self::evidence_unavailable`]): nothing more is asked again there.
    pub(super) fn answered_unverified(&self, machine: &str, profile: &RowProfile) -> bool {
        if self.evidence_unavailable(machine) {
            return true;
        }
        let Some(asked) = profile.evidence_asked.as_ref() else {
            return false;
        };
        asked.get("evidence").and_then(Value::as_u64)
            == Some(u64::from(bunko_proto::BENCH_EVIDENCE))
            && asked.get("version").and_then(Value::as_str)
                == Some(self.processor_version(machine).as_str())
    }

    /// Why the automatic full search is owed again for the pair (None: its settings
    /// stand). Read by [`Self::autobench_kind`], so it is owed through the ordinary
    /// path.
    pub fn search_again_reason(
        &self,
        machine: &str,
        row: &Generation,
        profile: &RowProfile,
    ) -> Option<&'static str> {
        // The once-per-version answer is read before this, for the whole full-search
        // decision ([`Self::autobench_kind`]).
        if !Self::automatic_settings(machine, row, profile) {
            return None;
        }
        if self.lanes_changed(machine, profile) {
            return Some(REASON_LANES);
        }
        if record_evidence(profile) < u64::from(bunko_proto::BENCH_EVIDENCE) {
            return Some(REASON_EVIDENCE);
        }
        let key = (profile_key(machine).to_string(), row.id.clone());
        self.autobench
            .refresh
            .contains(&key)
            .then_some(REASON_REFRESH)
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

    /// An automatic full search asked again ended unverified: the processor cannot give
    /// this evidence. Nothing more is asked again there until the evidence version or
    /// the processor's version moves.
    pub(super) fn search_again_unverified(&mut self, machine: &str, row: &Generation) {
        let asked = json!({
            "evidence": bunko_proto::BENCH_EVIDENCE,
            "version": self.processor_version(machine),
        });
        self.profiles.set_marked_row_value(
            profile_key(machine),
            &row.id,
            &row.output_affecting(),
            "evidence_asked",
            asked,
        );
    }

    /// The automatic settings of `row` on `machine` are due a refresh: older than
    /// [`REFRESH_AFTER_SECONDS`], and no refresh asked for within the last day.
    fn refresh_due(&self, machine: &str, row: &Generation) -> bool {
        let Some(profile) =
            self.profiles
                .row(profile_key(machine), &row.id, Some(&row.output_affecting()))
        else {
            return false;
        };
        if !Self::automatic_settings(machine, row, &profile)
            || self.answered_unverified(machine, &profile)
        {
            return false;
        }
        let now = self.now();
        let at = profile.auto_search.get("at").and_then(Value::as_f64);
        at.is_some_and(|at| now - at > REFRESH_AFTER_SECONDS)
            && profile.refresh_not_before.is_none_or(|t| now >= t)
    }

    /// Ask for the refresh of one row on each idle machine that has one due (rows in
    /// their listed order). Idle as the quick estimate's follow-up search reads it
    /// ([`Self::quick_machine_idle`]), after the library's first walk, with no row
    /// there owing a search or backing off from one. From here it is the ordinary
    /// automatic full search.
    pub(super) fn refresh_follow_up(&mut self) {
        if !self.settings.autobench || self.stopping || self.walks == 0 {
            return;
        }
        let mono = self.mono();
        let machines: Vec<(String, String)> = self
            .machines
            .values()
            .filter(|m| m.connected() && !m.installing() && m.pause.is_none())
            .filter(|m| !m.local || self.settings.local_processing)
            .map(|m| (m.pid.clone(), m.name.clone()))
            .collect();
        for (pid, name) in machines {
            if !self.quick_machine_idle(&name, &pid) {
                continue;
            }
            let profile = profile_key(&name).to_string();
            // Its profile is read at most once a minute.
            if self
                .autobench
                .refresh_checked
                .get(&profile)
                .is_some_and(|t| mono - t < REFRESH_CHECK_SECONDS)
            {
                continue;
            }
            self.autobench.refresh_checked.insert(profile.clone(), mono);
            let backing_off = self
                .autobench
                .failed
                .iter()
                .any(|((p, _), r)| *p == profile && mono < r.not_before);
            if backing_off {
                continue;
            }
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
            let Some(row) = rows.into_iter().find(|r| self.refresh_due(&name, r)) else {
                continue;
            };
            self.profiles.set_marked_row_value(
                &profile,
                &row.id,
                &row.output_affecting(),
                "refresh_not_before",
                json!(self.now() + REFRESH_AGAIN_SECONDS),
            );
            self.autobench.refresh.insert((profile, row.id.clone()));
            self.want_autobench(&pid, &row);
        }
    }
}
