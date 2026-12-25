//! A processor's own pause (GUI.md §3, protocol v3 `availability` / `released`).
//!
//! A paused machine contributes no lanes, its open sessions drain (finish what they
//! hold, then close), it is offered no session, volume or benchmark, and nothing that
//! ends on it while paused is anybody's failure. `released` claims go back to the
//! queue at once, unrecorded, and are offered again this scan. An admin sees the pause
//! (`/api/processors` → `pause`) but cannot lift it.
//!
//! A machine that replaces its OCR worker says so the same way (reason `replacing`), this
//! server's own too, and drains the same way. But nobody asked for it, and a worker that
//! fails meanwhile fails as at any other time ([`Scheduler::machine_excused`]).

use bunko_proto::Availability;
use serde_json::{Value, json};

use super::Scheduler;
use crate::ocr::types::Job;

impl Scheduler {
    /// The machine `pid` takes no work now, for whatever reason of its own.
    pub fn machine_paused(&self, pid: &str) -> bool {
        self.machines.get(pid).is_some_and(|m| m.pause.is_some())
    }

    /// The machine `pid` is replacing its OCR worker.
    pub fn machine_replacing(&self, pid: &str) -> bool {
        let pause = self.machines.get(pid).and_then(|m| m.pause.as_ref());
        pause.is_some_and(|a| a.is_replacing())
    }

    /// What ends on the machine `pid` now is nobody's failure: it paused itself, which
    /// ends its sessions on purpose. Not one replacing its OCR worker: its sessions end
    /// by a close, and one that ends otherwise did fail.
    pub fn machine_excused(&self, pid: &str) -> bool {
        self.machine_paused(pid) && !self.machine_replacing(pid)
    }

    /// The machine named `name` (its hardware key) paused itself.
    pub fn name_paused(&self, name: &str) -> bool {
        self.machines
            .values()
            .any(|m| m.name == name && m.pause.is_some())
    }

    /// An `availability` event.
    pub fn set_availability(&mut self, pid: &str, availability: Availability) {
        let Some(m) = self.machines.get_mut(pid) else {
            return;
        };
        let was = m.pause.is_some();
        let before_installing = m.pause.as_ref().is_some_and(|a| a.is_installing());
        let before_replacing = m.pause.as_ref().is_some_and(|a| a.is_replacing());
        let (name, label) = (m.name.clone(), m.label());
        let now_paused = availability.paused;
        // Only the install's progress moved: nothing to rebuild, nothing to log.
        let same = |a: &Availability, b: &Availability| {
            a.paused == b.paused
                && a.reason == b.reason
                && a.until.as_ref().filter(|u| !u.is_empty())
                    == b.until.as_ref().filter(|u| !u.is_empty())
        };
        if now_paused
            && let Some(before) = m.pause.as_mut()
            && same(before, &availability)
        {
            if before.install != availability.install {
                before.install = availability.install;
                self.bump();
            }
            return;
        }
        m.pause = now_paused.then(|| {
            let mut a = availability.clone();
            a.until = a.until.filter(|u| !u.is_empty());
            a
        });
        if now_paused {
            let until = m
                .pause
                .as_ref()
                .and_then(|a| a.until.clone())
                .map(|u| format!(" until {u}"))
                .unwrap_or_default();
            let installing = m.pause.as_ref().is_some_and(|a| a.is_installing());
            if installing {
                if !was {
                    self.log(format!(
                        "{label} is installing its OCR backend; it takes no work until that is done"
                    ));
                }
            } else if let Some(why) = m.pause.as_ref().and_then(|a| a.no_ocr_reason()) {
                let why = why.to_string();
                self.log(format!(
                    "{label} cannot start its OCR ({why}); it takes no work until it can"
                ));
            } else if m.pause.as_ref().is_some_and(|a| a.is_replacing()) {
                self.log(format!(
                    "{label} is replacing its OCR worker; it finishes what it reads and takes new work in a moment"
                ));
            } else if !was || before_installing || before_replacing {
                self.log(format!(
                    "{label} paused itself{until}; it takes no new work (what it runs finishes)"
                ));
            }
        } else if was {
            self.log(if before_replacing {
                format!("{label} is available (its OCR worker was replaced)")
            } else if before_installing {
                format!("{label} is available (its OCR backend install ended)")
            } else {
                format!("{label} resumed")
            });
        }
        self.rebuild_lanes();
        for lane in &mut self.lanes {
            lane.idle_at = None;
        }
        self.bump();
        self.bump_page();
        if !now_paused {
            self.bench_machine_back(pid);
            // One that waited for the new OCR worker.
            self.bench_advance(&name);
            self.maybe_start_scan();
        }
    }

    /// A `released` event: claims a pausing processor gives back. Each goes back to the
    /// queue now, nothing recorded; a session left with nothing drains and closes.
    pub fn released(&mut self, pid: &str, claims: &[String]) {
        let label = self
            .machines
            .get(pid)
            .map(|m| m.label())
            .unwrap_or_default();
        let paused = if self.machine_replacing(pid) {
            format!("{label} is replacing its OCR worker")
        } else {
            format!("{label} paused")
        };
        let mut back = 0;
        for claim in claims {
            let sid = self
                .sessions
                .iter()
                .find(|(_, s)| s.pid == pid && s.jobs.contains_key(claim))
                .map(|(sid, _)| sid.clone());
            let Some(sid) = sid else { continue };
            let Some(entry) = self.pop_job(&sid, claim) else {
                continue;
            };
            self.drop_result(&sid, claim);
            let failed = self.sessions.get(&sid).and_then(|s| s.fatal_error.clone());
            let why = failed.unwrap_or_else(|| paused.clone());
            self.release_job(&entry.job, &why);
            back += 1;
        }
        if back > 0 {
            self.bump();
            self.bump_page();
        }
    }

    fn release_job(&mut self, job: &Job, reason: &str) {
        self.release(job, reason, true);
    }

    /// `pause` for the admin's processor list: `{until, reason}` or null.
    pub fn pause_value(&self, pid: &str) -> Value {
        match self.machines.get(pid).and_then(|m| m.pause.as_ref()) {
            Some(a) => pause_json(a),
            None => Value::Null,
        }
    }
}

/// A pause for the admin's processor list: `{paused, until, reason}`, plus `install`
/// (how far its OCR backend install is) while it installs.
pub fn pause_json(a: &Availability) -> Value {
    let mut v = json!({"paused": true, "until": a.until, "reason": a.reason});
    if let Some(i) = &a.install {
        v["install"] = serde_json::to_value(i).unwrap_or(Value::Null);
    }
    v
}

/// The `availability` a registration body carries (lenient: anything malformed reads
/// as not paused).
pub fn availability_of(body: &serde_json::Map<String, Value>) -> Option<Availability> {
    let value = body.get("availability")?;
    serde_json::from_value::<Availability>(value.clone())
        .ok()
        .filter(|a| a.paused)
}
