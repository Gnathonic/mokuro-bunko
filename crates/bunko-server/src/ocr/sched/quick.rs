//! The quick first estimate (part B of the benchmark work): where a machine would be
//! held for its first automatic benchmark of a row, it is asked for a short estimate
//! instead, released as soon as it answers, and runs the row's volumes with the
//! settings it has. The full search that was owed stays owed and is asked for as an
//! ordinary automatic benchmark once the machine has finished a volume since, or has
//! no work it could take.
//!
//! State per (machine, row), held in memory only ([`QuickState`]); after a restart the
//! profile still says the full search is owed, so one estimate is asked for again:
//!
//! | state       | here                                    | the row's volumes there |
//! |-------------|-----------------------------------------|-------------------------|
//! | nothing     | no entry, or one for another signature  | wait: an estimate is asked for |
//! | quick asked | entry, `ended` None                     | wait (the machine is held) |
//! | estimate    | entry, `ended` with an estimate         | run                     |
//! | no estimate | entry, `ended` without one              | run                     |
//! | full asked  | an ordinary automatic benchmark runs    | wait (part A's line)    |
//! | full done   | entry removed; the profile has the result | run as tuned          |
//! | full failed | entry kept; part A's backoff            | run; asked again after it |
//!
//! An estimate is never a result: it is not stored, applied, used as a pick or a rate,
//! and does not answer "benchmark before it runs there" ([`super::claim`] reads the
//! profile alone for that). It is shown beside the row as an estimate.

use serde_json::{Map, Value, json};

use bunko_core::generations::Generation;
use bunko_proto::BENCH_QUICK;

use super::Scheduler;
use super::bench::{BenchRequest, BenchRun};
use crate::ocr::profiles::profile_key;
use crate::ocr::types::LOCAL;

/// How long a quick estimate may run once its machine said it was ready (the window is
/// 20 s at most; the rest is feeds starting and the answer travelling). Past it the run
/// is stopped and the machine runs its volumes with no estimate.
pub const QUICK_MEASURE_LIMIT_SECONDS: f64 = 120.0;

/// One (machine, row)'s quick first estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickState {
    /// What it is about ([`Scheduler::quick_signature`]): another signature is another
    /// question, asked afresh.
    pub signature: String,
    /// None while it is asked for or runs.
    pub ended: Option<QuickEnd>,
}

/// How a quick estimate ended.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickEnd {
    /// The estimate as checked ([`super::bench_verify::verify_estimate`]); None: there
    /// is none, for `reason`.
    pub estimate: Option<Map<String, Value>>,
    pub reason: Option<String>,
    /// When it ended (ISO time, shown).
    pub at: String,
    /// The machine's finished volumes then: one more, and the full search is asked for.
    pub volumes_then: u64,
}

impl Scheduler {
    fn quick_key(machine: &str, gid: &str) -> (String, String) {
        (profile_key(machine).to_string(), gid.to_string())
    }

    /// What an estimate of `row` on `pid` is about: the row exactly as the machine
    /// runs it now (its recipe, pools, devices and pick there), the machine's catalog and
    /// its host. None: no such machine.
    pub fn quick_signature(&self, pid: &str, row: &Generation) -> Option<String> {
        use sha2::Digest;
        let m = self.machines.get(pid)?;
        let spec = serde_json::to_string(&self.row_spec(&m.name, row)).unwrap_or_default();
        let digest = hex::encode(sha2::Sha256::digest(
            format!("{spec}\0{}\0{}", m.catalog_value, m.host_value).as_bytes(),
        ));
        Some(digest[..16].to_string())
    }

    /// The machine runs the quick first estimate (it said so when it registered).
    pub fn quick_offered(&self, pid: &str) -> bool {
        self.machines
            .get(pid)
            .is_some_and(|m| m.host.bench_modes.iter().any(|b| b == BENCH_QUICK))
    }

    /// Whether the automatic benchmark `row` is owed on `pid` starts as a quick estimate:
    /// the machine runs one, and none was asked for this signature in this process. A
    /// retry after a failed full search is the full search again: the estimate's entry
    /// stays while the backoff runs ([`Self::quick_follow_up`]), and a change that
    /// would give it another signature (the settings, the machine back as another)
    /// clears the failure with it.
    pub fn quick_due(&self, pid: &str, row: &Generation) -> bool {
        let Some(m) = self.machines.get(pid) else {
            return false;
        };
        let key = Self::quick_key(&m.name, &row.id);
        if !self.quick_offered(pid) {
            return false;
        }
        let signature = self.quick_signature(pid, row);
        self.autobench
            .quick
            .get(&key)
            .is_none_or(|q| Some(&q.signature) != signature.as_ref())
    }

    /// The row's volumes may run on `pid` while its full search is still owed: an
    /// estimate of the row as the machine runs it now has ended (with or without a
    /// number).
    pub fn quick_lets_run(&self, pid: &str, row: &Generation) -> bool {
        let Some(m) = self.machines.get(pid) else {
            return false;
        };
        let Some(q) = self.autobench.quick.get(&Self::quick_key(&m.name, &row.id)) else {
            return false;
        };
        q.ended.is_some() && self.quick_signature(pid, row).as_ref() == Some(&q.signature)
    }

    /// Ask `machine` (`pid`) for a quick first estimate of `row`, where its first
    /// automatic benchmark would have been asked for. A request the line refuses is no
    /// failure: the row's volumes run there without an estimate.
    pub(super) fn quick_request(&mut self, machine: &str, pid: &str, row: &Generation) {
        let Some(signature) = self.quick_signature(pid, row) else {
            self.quick_settled(machine, &row.id);
            return;
        };
        let label = self
            .machines
            .get(pid)
            .map(|m| m.label())
            .unwrap_or_default();
        self.log(format!(
            "Measuring a first estimate of {} on {label}; its volumes start right after it, and full tuning follows after the first one",
            row.name
        ));
        self.quick_asked(machine, &row.id, signature);
        let req = BenchRequest {
            key: row.id.clone(),
            processor: machine.to_string(),
            autobench: true,
            quick: true,
            ..BenchRequest::default()
        };
        if let Err((_, body)) = self.bench_enqueue(req) {
            let why = body["error"]
                .as_str()
                .unwrap_or("it could not start")
                .to_string();
            self.quick_ended(machine, &row.id, None, Some(why));
        }
    }

    /// A quick run left its machine's line in `state`: its estimate (when it said one
    /// that passed the check) or why there is none. One retired before it started (the
    /// row or the machine changed meanwhile) asked nothing: the next claim asks afresh.
    pub(super) fn quick_finished(
        &mut self,
        machine: &str,
        run: &BenchRun,
        state: &str,
        error: Option<String>,
    ) {
        let gid = run.row.id.clone();
        let key = Self::quick_key(machine, &gid);
        // An answer about a row disabled, removed or run otherwise since, or one a
        // benchmark by hand replaced, is of nothing the library runs now.
        let current = self
            .autobench
            .quick
            .get(&key)
            .is_some_and(|q| q.ended.is_none() && self.quick_current(&key, &q.signature));
        if run.data.contains_key("superseded") || !current {
            self.quick_forget(machine, &gid);
            return;
        }
        let estimate = (state == "done")
            .then(|| run.data.get("estimate").and_then(Value::as_object).cloned())
            .flatten();
        let reason = if estimate.is_some() {
            None
        } else {
            Some(
                error
                    .or_else(|| {
                        run.data
                            .get("reason")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| match state {
                        "cancelled" => "it was cancelled".to_string(),
                        _ => "no estimate was measured".to_string(),
                    }),
            )
        };
        self.quick_ended(machine, &gid, estimate, reason);
    }

    /// An estimate is asked for (the line holds it from here).
    pub(super) fn quick_asked(&mut self, machine: &str, gid: &str, signature: String) {
        self.autobench.quick.insert(
            Self::quick_key(machine, gid),
            QuickState {
                signature,
                ended: None,
            },
        );
    }

    /// The estimate ended: the row's volumes run there now, and the full search
    /// follows ([`Self::quick_follow_up`]). Nothing failed, whatever ended it: no
    /// backoff delays the full search.
    pub(super) fn quick_ended(
        &mut self,
        machine: &str,
        gid: &str,
        estimate: Option<Map<String, Value>>,
        reason: Option<String>,
    ) {
        let key = Self::quick_key(machine, gid);
        let volumes_then = self.quick_volumes(machine);
        let at = self.now_iso_quick();
        let name = self
            .row(gid)
            .map(|r| r.name.clone())
            .unwrap_or_else(|| gid.to_string());
        let on = if machine == LOCAL {
            "this server".to_string()
        } else {
            machine.to_string()
        };
        match (&estimate, &reason) {
            (Some(e), _) => {
                let n = |k: &str| e.get(k).and_then(Value::as_f64).unwrap_or(0.0);
                // The same check as the full search's state ([`Self::quick_full_state`]).
                let next = if self.evidence_unavailable(machine) {
                    "full tuning waits for a processor update"
                } else {
                    "full tuning follows after its first volume"
                };
                self.log(format!(
                    "First estimate of {name} on {on}: about {:.0} pages a minute ({} pages over {:.1} s, {} feed boundary(ies) left out); {next}",
                    n("pages_per_second") * 60.0,
                    n("pages_measured"),
                    n("window_seconds"),
                    n("boundaries"),
                ))
            }
            (None, why) => self.log(format!(
                "No first estimate of {name} on {on} ({}); OCR starts, and its speed is known after the first volume",
                why.as_deref().unwrap_or("not measured")
            )),
        }
        if let Some(q) = self.autobench.quick.get_mut(&key) {
            q.ended = Some(QuickEnd {
                estimate,
                reason,
                at,
                volumes_then,
            });
        }
        self.quick_settled(machine, gid);
    }

    /// The estimate `key` with `signature` is about the row as its machine runs it now
    /// (the row enabled, the machine here).
    fn quick_current(&self, key: &(String, String), signature: &str) -> bool {
        let Some(pid) = self
            .machine_by_name(&quick_machine(&key.0))
            .map(|m| m.pid.clone())
        else {
            return false;
        };
        let Some(row) = self.row(&key.1) else {
            return false;
        };
        self.quick_signature(&pid, row).as_deref() == Some(signature)
    }

    /// The settings changed: an estimate of a row now disabled or removed, or run
    /// otherwise on a machine here, is of nothing the library runs; it goes (one still
    /// running is read as nothing when it answers, [`Self::quick_finished`]).
    pub(super) fn quick_settings_changed(&mut self) {
        let stale: Vec<(String, String)> = self
            .autobench
            .quick
            .iter()
            .filter(|(k, q)| {
                self.row(&k.1).is_none()
                    || (self.machine_by_name(&quick_machine(&k.0)).is_some()
                        && !self.quick_current(k, &q.signature))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            self.autobench.quick.remove(&key);
        }
    }

    /// A benchmark by hand of the same row took the place of the estimate at `pos` in
    /// `machine`'s line: it is stopped and read as never asked, with no moment between
    /// in which the row's volumes may start there (the line still holds the machine).
    pub(super) fn quick_replaced(&mut self, machine: &str, pos: usize) {
        let Some(run) = self
            .bench
            .lines
            .get_mut(machine)
            .and_then(|l| l.get_mut(pos))
        else {
            return;
        };
        run.data.insert(
            "superseded".into(),
            json!("a benchmark by hand took its place"),
        );
        if pos == 0 && run.sent {
            let bid = run.wire_bid();
            if let Some(m) = self.machine_by_name(machine) {
                m.send(bunko_proto::Op::Cancel {
                    sid: None,
                    claim: None,
                    bid: Some(bid),
                });
            }
        }
        self.bench_finish(machine, pos, "cancelled", None);
    }

    /// The estimate was not asked for after all (its machine left, or the row or the
    /// machine changed before it ran): the next claim asks afresh.
    pub(super) fn quick_forget(&mut self, machine: &str, gid: &str) {
        self.autobench.quick.remove(&Self::quick_key(machine, gid));
        self.quick_settled(machine, gid);
    }

    /// The pair is free again, with no failure recorded; the lanes look again.
    fn quick_settled(&mut self, machine: &str, gid: &str) {
        let key = Self::quick_key(machine, gid);
        self.autobench.inflight.remove(&key);
        self.autobench.asked.remove(&key);
        self.bump();
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
    }

    fn now_iso_quick(&self) -> String {
        bunko_sched::py::iso_utc(self.now())
    }

    /// The machine's finished volumes in this process.
    fn quick_volumes(&self, machine: &str) -> u64 {
        self.autobench
            .volumes_done
            .get(profile_key(machine))
            .copied()
            .unwrap_or(0)
    }

    /// A volume finished on `machine`.
    pub(super) fn quick_volume_done(&mut self, machine: &str) {
        *self
            .autobench
            .volumes_done
            .entry(profile_key(machine).to_string())
            .or_default() += 1;
    }

    /// Ask for the full search of every row whose estimate ended, once its machine has
    /// finished a volume since, or has no work it could take (nothing held, paused or
    /// benchmarking there, no claim of its own, and every lane of it found nothing). It
    /// is an ordinary automatic benchmark from here: it waits for the volumes out there
    /// and holds new work. A row measured meanwhile (a benchmark by hand) needs none.
    ///
    /// Called on every message: until one of those two things happened it reads
    /// nothing but memory (the profile is read once one did).
    pub(super) fn quick_follow_up(&mut self) {
        // Off: the estimates wait, unshown, for it to be on again.
        if self.autobench.quick.is_empty() || !self.settings.autobench {
            return;
        }
        let ended: Vec<((String, String), u64)> = self
            .autobench
            .quick
            .iter()
            .filter_map(|(k, q)| q.ended.as_ref().map(|e| (k.clone(), e.volumes_then)))
            .collect();
        let rows: Vec<&str> = self.settings.rows.iter().map(|r| r.id.as_str()).collect();
        let order = follow_up_order(&rows, ended);
        for ((profile, gid), then) in order {
            let key = (profile.clone(), gid.clone());
            let machine = quick_machine(&profile);
            // A machine that is not connected is asked nothing: a run parked for it
            // comes back with it ([`Self::bench_machine_back`]).
            let Some(pid) = self
                .machine_by_name(&machine)
                .filter(|m| m.connected())
                .map(|m| m.pid.clone())
            else {
                continue;
            };
            if self.autobench_asked(&machine, &gid) || self.machine_paused(&pid) {
                continue;
            }
            // Backing off after a failed full search: asked again after it.
            if self
                .autobench
                .failed
                .get(&key)
                .is_some_and(|r| self.mono() < r.not_before)
            {
                continue;
            }
            let finished_one = self.quick_volumes(&machine) > then;
            if !finished_one && !self.quick_machine_idle(&machine, &pid) {
                continue;
            }
            let Some(row) = self.row(&gid).cloned() else {
                self.autobench.quick.remove(&key);
                continue;
            };
            // Its processor version answers at older evidence: the estimate stays, and
            // no full search follows until it registers with another version.
            if self.evidence_unavailable(&machine) {
                continue;
            }
            if self.autobench_kind(&pid, &row).is_none() || !self.quick_lets_run(&pid, &row) {
                // Measured meanwhile, nothing owed any more, or the row is run otherwise
                // there now (the next claim asks for a fresh estimate).
                self.autobench.quick.remove(&key);
                continue;
            }
            self.want_autobench(&pid, &row);
        }
    }

    /// `machine` has no work it could take now: not held, no benchmark in its line, no
    /// claim of its own, and every lane of it looked and found nothing (or nothing is
    /// queued at all).
    pub(super) fn quick_machine_idle(&self, machine: &str, pid: &str) -> bool {
        if self.held(machine)
            || self.bench.lines.get(machine).is_some_and(|l| !l.is_empty())
            || self.claims.values().any(|c| c.machine == machine)
        {
            return false;
        }
        let g = self.queue_generation;
        let mut lanes = self.lanes.iter().filter(|l| l.pid == pid).peekable();
        lanes.peek().is_some()
            && lanes.all(|l| l.session.is_none() && (!self.scan_active || l.idle_at == Some(g)))
    }

    /// The estimate of row `gid` on `machine` as the panel shows it, when there is one
    /// for the row as the machine runs it now: `state` `estimate` (with its rate) or
    /// `none` (with the reason), and that the full search follows.
    pub fn quick_view(&self, gid: &str, machine: &str) -> Option<Value> {
        if !self.settings.autobench {
            return None;
        }
        let q = self.autobench.quick.get(&Self::quick_key(machine, gid))?;
        let pid = self.machine_by_name(machine)?.pid.clone();
        let row = self.row(gid)?;
        if self.quick_signature(&pid, row).as_ref() != Some(&q.signature) {
            return None;
        }
        let Some(end) = &q.ended else {
            return Some(json!({"state": "measuring"}));
        };
        let mut out = Map::new();
        match &end.estimate {
            Some(e) => {
                out.insert("state".into(), json!("estimate"));
                let rate = e
                    .get("pages_per_second")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                out.insert("pages_per_second".into(), json!(rate));
                out.insert("pages_per_minute".into(), json!((rate * 60.0).round()));
                for k in [
                    "window_seconds",
                    "pages_measured",
                    "boundaries",
                    "boundary_seconds",
                    "feeds",
                    "precision",
                ] {
                    out.insert(k.into(), e.get(k).cloned().unwrap_or(Value::Null));
                }
            }
            None => {
                out.insert("state".into(), json!("none"));
                out.insert("reason".into(), json!(end.reason));
            }
        }
        out.insert("measured_at".into(), json!(end.at));
        out.insert(
            "full_search".into(),
            json!(self.quick_full_state(gid, machine)),
        );
        Some(Value::Object(out))
    }

    /// Whether an automatic benchmark of `gid` on `machine` now is the full search that
    /// follows its first estimate (an ended one is kept until that search is stored),
    /// not a benchmark before the row runs there.
    pub(super) fn quick_follows(&self, machine: &str, gid: &str) -> bool {
        self.autobench
            .quick
            .get(&Self::quick_key(machine, gid))
            .is_some_and(|q| q.ended.is_some())
    }

    /// Where the full search after an estimate is: `queued` or `running` in the line
    /// (the automatic one, or one started by hand), else `update_needed` while its
    /// processor version answers at older evidence (ahead of an earlier failure),
    /// `waiting` for a backoff after it failed, else `after_first_volume`.
    fn quick_full_state(&self, gid: &str, machine: &str) -> &'static str {
        if let Some(line) = self.bench.lines.get(machine)
            && let Some(run) = line.iter().find(|r| r.key == gid && !r.quick)
        {
            return if run.sent { "running" } else { "queued" };
        }
        // Nothing is asked of this processor version any more: an earlier failure's
        // retry included.
        if self.evidence_unavailable(machine) {
            return "update_needed";
        }
        if self
            .autobench
            .failed
            .contains_key(&Self::quick_key(machine, gid))
        {
            return "waiting";
        }
        "after_first_volume"
    }

    /// Every estimate shown on the queue page: one per (machine, row) that has one for
    /// the row as the machine runs it now.
    pub fn quick_views(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for (profile, gid) in self.autobench.quick.keys() {
            let machine = quick_machine(profile);
            if let Some(Value::Object(mut v)) = self.quick_view(gid, &machine) {
                v.insert("generation".into(), json!(gid));
                v.insert("name".into(), json!(self.row(gid).map(|r| r.name.clone())));
                v.insert("processor".into(), json!(machine));
                out.push(Value::Object(v));
            }
        }
        out.sort_by(|a, b| {
            (a["processor"].as_str(), a["generation"].as_str())
                .cmp(&(b["processor"].as_str(), b["generation"].as_str()))
        });
        out
    }
}

/// The machine a profile key names.
fn quick_machine(profile: &str) -> String {
    if profile == crate::ocr::profiles::LOCAL_PROFILE {
        LOCAL.to_string()
    } else {
        profile.to_string()
    }
}

/// The ended estimates in the order their full searches are asked: machine by machine
/// (by name), and on each as the rows are listed in the settings, so a preset's full
/// searches queue as its rows are. Made from the two lists alone: the order the
/// estimates are held in plays no part. An estimate of a row no longer listed is left
/// out.
pub(super) fn follow_up_order(
    rows: &[&str],
    ended: Vec<((String, String), u64)>,
) -> Vec<((String, String), u64)> {
    let by_key: std::collections::BTreeMap<(String, String), u64> = ended.into_iter().collect();
    let machines: std::collections::BTreeSet<&String> = by_key.keys().map(|(p, _)| p).collect();
    let mut out = Vec::new();
    for profile in machines {
        for gid in rows {
            let key = (profile.clone(), gid.to_string());
            if let Some(then) = by_key.get(&key) {
                out.push((key, *then));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::follow_up_order;

    fn key(p: &str, g: &str, n: u64) -> ((String, String), u64) {
        ((p.to_string(), g.to_string()), n)
    }

    /// The rows' listed order on each machine, whatever order the estimates come in
    /// and whatever their ids sort as.
    #[test]
    fn full_searches_follow_the_listed_rows_on_each_machine() {
        let rows = ["zeta", "alpha", "mid"];
        let want = vec![
            key("a-box", "zeta", 1),
            key("a-box", "alpha", 2),
            key("a-box", "mid", 3),
            key("b-box", "zeta", 4),
            key("b-box", "mid", 5),
        ];
        let mut given = want.clone();
        given.reverse();
        assert_eq!(follow_up_order(&rows, given.clone()), want);
        given.swap(0, 3);
        given.push(key("a-box", "gone", 9));
        assert_eq!(follow_up_order(&rows, given), want);
    }
}
