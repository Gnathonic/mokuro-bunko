//! What the scheduler tells people: running cards, the pending list, the queue plan,
//! connected machines, holds, the raw queue-page status, the reader queue file's
//! content and one volume's outlook (spec ocr-scheduling §15.3, §19–§20, §23–§25).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bunko_core::generations::Generation;
use bunko_sched::outlook::{OwedRow, pending_entries};
use bunko_sched::plan::{PlanInputs, QueuePlan, job_identity, plan_queue_refs};
use bunko_sched::speed::{RowRef, SPEED_WINDOW_SECONDS, speed_report};
use serde_json::{Map, Value, json};

use super::Scheduler;
use crate::ocr::types::{Job, LOCAL};

/// The raw (unshaped) queue status, as `QueueAPI.raw_status` assembles it.
pub type RawStatus = Map<String, Value>;

/// `QUEUE_REPORT_LIMIT`: waiting jobs the queue file lists, those that finish soonest
/// (running jobs and jobs about to start are listed on top).
pub const QUEUE_REPORT_LIMIT: usize = 100;

/// What a reader is told of a volume whose OCR the cloud library refused.
const REFUSED_PUBLIC_TEXT: &str = "OCR ran, but its result could not be saved.";

/// A row's precision hold: `"No connected machine can run <mode>"`.
pub fn hold_reason(mode: &str) -> String {
    format!("No connected machine can run {mode}")
}

impl Scheduler {
    // --- holds ----------------------------------------------------------------------------

    /// `processing_hold()`: nothing can run OCR (no local processing, no processor).
    pub fn processing_hold(&self) -> Option<Value> {
        if self.settings.local_processing && self.machines.get(LOCAL).is_some_and(|m| m.connected())
        {
            return None;
        }
        if !self.remote_connected().is_empty() {
            return None;
        }
        let mut hold = Map::new();
        hold.insert("reason".into(), json!("no-processor"));
        hold.insert(
            "since".into(),
            json!(
                self.last_disconnect
                    .as_ref()
                    .map_or(self.started_at, |l| l.1)
            ),
        );
        if let Some((name, at)) = &self.last_disconnect {
            hold.insert("last".into(), json!({"name": name, "disconnected_at": at}));
        }
        Some(Value::Object(hold))
    }

    /// The line the log gets once when OCR starts waiting for hardware, or None while
    /// this server's own OCR is still starting: with `local_processing` on, the scheduler
    /// runs (and walks the library) a moment before the local processor is up, and that
    /// is no wait worth a line (a local processor that cannot start says why itself).
    pub fn hold_notice(&self) -> Option<&'static str> {
        if !self.settings.local_processing {
            Some(
                "OCR is waiting for hardware: local processing is off and no processor is connected",
            )
        } else if self.local_was_up {
            Some(
                "OCR is waiting for hardware: this server's OCR stopped and no processor is connected",
            )
        } else {
            None
        }
    }

    /// `_every_machine_held()`: held = a hold, or (remote) an open breaker.
    pub fn every_machine_held(&self) -> bool {
        let mut seen = false;
        for m in self.machines.values() {
            if !m.connected() || (m.local && !self.settings.local_processing) {
                continue;
            }
            seen = true;
            let held =
                self.held(&m.name) || m.pause.is_some() || (!m.local && self.breaker_open(&m.pid));
            if !held {
                return false;
            }
        }
        seen
    }

    /// `queue_hold()`: why the WHOLE queue is not moving, or None.
    pub fn queue_hold(&self) -> Option<&'static str> {
        if let Some(reason) = self.storage_hold() {
            return Some(reason);
        }
        if self.processing_hold().is_some() {
            return Some("no-processor");
        }
        if self.every_machine_held() {
            return Some(if self.paused_for_benchmark().is_some() {
                "benchmarking"
            } else {
                "paused"
            });
        }
        None
    }

    /// `precision_holds()`: forced-precision rows every current machine refuses.
    pub fn precision_holds(&self) -> Vec<(String, String)> {
        let machines: Vec<&super::Machine> = self
            .machines
            .values()
            .filter(|m| m.connected() && (!m.local || self.settings.local_processing))
            .collect();
        if machines.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for row in self.enabled_rows() {
            if !row.precision_applies() || !bunko_core::engines::is_forced_precision(&row.precision)
            {
                continue;
            }
            let all_refuse = machines.iter().all(|m| {
                let pools = self.machine_row_pools(&m.name, &row);
                let sd = pools
                    .get("stage_device")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                super::claim::precision_refusal(&row, &m.catalog, &sd).is_some()
            });
            if all_refuse {
                out.push((row.id.clone(), hold_reason(&row.precision)));
            }
        }
        out
    }

    pub fn held_rows(&self) -> Vec<Value> {
        self.precision_holds()
            .into_iter()
            .map(|(id, reason)| {
                let name = self
                    .settings
                    .rows
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| r.name.clone())
                    .unwrap_or(id);
                json!({"generation": name, "reason": reason})
            })
            .collect()
    }

    // --- cards and lists -----------------------------------------------------------------------

    /// Volumes whose primary row has a live failure record (not made void by a replaced
    /// archive) → the public text of its kind, keyed by the casefolded library-relative
    /// archive path. What the catalog's "OCR failed" badge says; never the error itself.
    pub fn failing_volumes(&self) -> std::collections::HashMap<String, String> {
        let Some(primary) = self.settings.rows.iter().find(|r| r.primary) else {
            return Default::default();
        };
        let library = self.library();
        let mut out = std::collections::HashMap::new();
        for (key, record) in &self.failures {
            let Some(record) = record.as_object() else {
                continue;
            };
            let row = record.get("generation").and_then(Value::as_str);
            if row != Some(primary.name.as_str()) || key.ends_with("@upgrade") {
                continue;
            }
            let mtime = bunko_store::fs::metadata(library.join(key))
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64());
            if bunko_sched::failures::replaced_since_failure(mtime, record) {
                continue;
            }
            let error = record.get("error").and_then(Value::as_str).unwrap_or("");
            let kind = bunko_sched::failures::FailureKind::of(error);
            out.insert(
                bunko_library::pyunicode::casefold(key),
                kind.public_text().to_string(),
            );
        }
        for (job, row, _) in self.blocked_jobs() {
            if row.primary && !job.upgrade {
                out.insert(
                    bunko_library::pyunicode::casefold(&job.rel),
                    REFUSED_PUBLIC_TEXT.to_string(),
                );
            }
        }
        out
    }

    /// The running jobs in `_progress_entry` shape, with page totals filled in.
    pub fn running_jobs(&self) -> Vec<Map<String, Value>> {
        let mut out = Vec::new();
        for (job, data) in &self.cards {
            let g = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
            let mut e = Map::new();
            for k in ["series", "volume", "generation", "engine", "detector"] {
                e.insert(k.into(), g(k));
            }
            e.insert(
                "percent".into(),
                data.get("percent").cloned().unwrap_or(json!(0)),
            );
            e.insert("eta_seconds".into(), g("eta_seconds"));
            e.insert(
                "done_pages".into(),
                data.get("done_pages").cloned().unwrap_or(json!(0)),
            );
            let total = data
                .get("total_pages")
                .filter(|v| v.as_i64().is_some())
                .cloned();
            e.insert(
                "total_pages".into(),
                total.unwrap_or_else(|| json!(self.known_pages(&job.rel))),
            );
            e.insert(
                "status".into(),
                data.get("status").cloned().unwrap_or(json!("running")),
            );
            for k in [
                "generation_id",
                "slot",
                "first_page_at",
                "session_started_at",
                "started_at",
                "session_ready",
                "delivered",
            ] {
                e.insert(k.into(), g(k));
            }
            e.insert("eta_at".into(), Value::Null);
            for k in [
                "rate_pages_per_second",
                "latency_seconds",
                "rate_source",
                "processor",
                "machine",
            ] {
                e.insert(k.into(), g(k));
            }
            if data
                .get("pipeline")
                .and_then(|p| p.get("stages"))
                .is_some_and(|s| s.as_array().is_some_and(|a| !a.is_empty()))
            {
                e.insert("pipeline".into(), g("pipeline"));
            }
            if let Some(b) = data.get("host_busy") {
                e.insert("host_busy".into(), b.clone());
            }
            out.push(e);
        }
        out
    }

    /// `_pending_entry`.
    fn pending_entry(&self, job: &Job) -> Option<Map<String, Value>> {
        let row = self.row(&job.gid)?;
        let mut e = Map::new();
        e.insert("series".into(), json!(job.series()));
        e.insert("volume".into(), json!(job.volume()));
        e.insert("generation".into(), json!(row.name));
        e.insert("generation_id".into(), json!(row.id));
        e.insert("engine".into(), json!(row.engine));
        e.insert("detector".into(), json!(row.effective_detector()));
        e.insert("pages".into(), json!(self.known_pages(&job.rel)));
        if job.upgrade {
            e.insert("kind".into(), json!("upgrade"));
        }
        // Held: the plan leaves it out of the lanes and shows why.
        if let Some(reason) = &self.upgrade_held
            && self.replaces_in_place(job)
        {
            e.insert("held".into(), json!(true));
            e.insert("reason".into(), json!(reason));
        }
        let key = self.failure_key_of(job, row);
        let mtime = self.owed.volumes.get(&*job.rel).map(|v| v.mtime);
        if let Some(attempts) = bunko_sched::failures::pending_attempts(
            self.failures.get(&key).and_then(Value::as_object),
            mtime,
        ) {
            e.insert("attempts".into(), json!(attempts));
        }
        if let Some(r) = self.download_returns.get(job) {
            e.insert("returned".into(), r.as_entry());
        }
        Some(e)
    }

    /// `pending_jobs()`: the queue page's list, in processing order (cached per queue
    /// generation; never resets a failure record).
    pub fn pending_jobs(&mut self) -> Arc<Vec<Map<String, Value>>> {
        if let Some((g, list)) = &self.pending_cache
            && *g == self.queue_generation
        {
            return list.clone();
        }
        let exclude: HashSet<Job> = self
            .claims
            .keys()
            .cloned()
            .chain(self.attempted.iter().cloned())
            .collect();
        let jobs = self.candidates(&exclude, false);
        let list: Vec<Map<String, Value>> =
            jobs.iter().filter_map(|j| self.pending_entry(j)).collect();
        let list = Arc::new(list);
        let changed = self
            .pending_cache
            .as_ref()
            .is_none_or(|(_, old)| **old != *list);
        self.pending_cache = Some((self.queue_generation, list.clone()));
        if changed {
            self.bump_page();
        }
        list
    }

    /// Borrowed non-running pending entries, preserving exact `job_identity` and
    /// `Value::Null` equality without cloning the queue maps.
    pub fn plan_item_refs<'a>(
        pending: &'a [Map<String, Value>],
        running: &[Map<String, Value>],
    ) -> Vec<&'a Map<String, Value>> {
        // A few volumes per lane run: they are compared as values, not by a text key
        // made for each of a large queue's thousands of entries.
        static NULL: Value = Value::Null;
        let running_keys: Vec<(Value, Value, Value)> = running.iter().map(job_identity).collect();
        let runs = |e: &Map<String, Value>| {
            running_keys.iter().any(|(s, v, g)| {
                e.get("series").unwrap_or(&NULL) == s
                    && e.get("volume").unwrap_or(&NULL) == v
                    && e.get("generation_id").unwrap_or(&NULL) == g
            })
        };
        pending.iter().filter(|e| !runs(e)).collect()
    }

    /// `plan_items`: the pending list without what runs.
    pub fn plan_items(
        pending: &[Map<String, Value>],
        running: &[Map<String, Value>],
    ) -> Vec<Map<String, Value>> {
        Self::plan_item_refs(pending, running)
            .into_iter()
            .cloned()
            .collect()
    }

    /// `_lane_machines()`: one entry per lane, by hardware name.
    pub fn lane_machines(&self) -> Vec<String> {
        self.lanes
            .iter()
            .filter_map(|l| self.machines.get(&l.pid).map(|m| m.name.clone()))
            .collect()
    }

    /// `queue_plan(running, pending, through)`.
    pub fn queue_plan(
        &self,
        running: &[Map<String, Value>],
        pending: &[Map<String, Value>],
        through: Option<i64>,
    ) -> QueuePlan {
        let refs: Vec<&Map<String, Value>> = pending.iter().collect();
        self.queue_plan_refs(running, &refs, through)
    }

    /// [`Self::queue_plan`] over borrowed pending entries, computing the median across
    /// the whole filtered slice while cloning only emitted items through `through`.
    pub fn queue_plan_refs(
        &self,
        running: &[Map<String, Value>],
        pending: &[&Map<String, Value>],
        through: Option<i64>,
    ) -> QueuePlan {
        let pricing = self.pricing();
        let lane_machines = self.lane_machines();
        // A machine held on its own (its benchmark, a pause) or whose downloads are
        // held takes no new work: its idle lanes would price waiting jobs at "now + run
        // time", which moves with the clock while the others' finishing times stay put.
        // Its lanes take no waiting job in the plan (its running cards stay priced).
        // When every machine is held the whole queue is (`queue_hold`): all keep
        // planning, and the queue file follows plan order.
        let stalled: HashSet<&str> = {
            let stalled: HashSet<&str> = lane_machines
                .iter()
                .map(String::as_str)
                .filter(|name| {
                    self.machine_by_name(name).is_some_and(|m| {
                        self.held(&m.name)
                            || m.pause.is_some()
                            || (!m.local && self.breaker_open(&m.pid))
                    })
                })
                .collect();
            if lane_machines.iter().all(|m| stalled.contains(m.as_str())) {
                HashSet::new()
            } else {
                stalled
            }
        };
        // Asked per item and lane, answered per row and machine: a refusal reads the
        // machine's profile from disk, and a large queue is tens of thousands of asks.
        let refusals: RefCell<HashMap<String, HashMap<String, Option<String>>>> =
            RefCell::default();
        let refusal = |g: &str, machine: &str| -> Option<String> {
            if stalled.contains(machine) {
                return Some(format!("{machine} takes no new work now"));
            }
            if let Some(known) = refusals.borrow().get(g).and_then(|m| m.get(machine)) {
                return known.clone();
            }
            let found = self
                .settings
                .rows
                .iter()
                .find(|r| r.id == g)
                .and_then(|row| {
                    let m = self.machine_by_name(machine)?;
                    self.refusal(&m.pid, row)
                });
            refusals
                .borrow_mut()
                .entry(g.to_string())
                .or_default()
                .insert(machine.to_string(), found.clone());
            found
        };
        let hold = |g: &str| -> Option<String> {
            let row = self.settings.rows.iter().find(|r| r.id == g)?;
            if row.precision_applies() && bunko_core::engines::is_forced_precision(&row.precision) {
                return Some(hold_reason(&row.precision));
            }
            // Only machines that take no new work now could run it.
            let mut waiting_for: Vec<&str> = stalled
                .iter()
                .copied()
                .filter(|name| {
                    self.machine_by_name(name)
                        .is_some_and(|m| self.refusal(&m.pid, row).is_none())
                })
                .collect();
            waiting_for.sort_unstable();
            (!waiting_for.is_empty()).then(|| {
                format!(
                    "Waiting for {}, which takes no new work now",
                    waiting_for.join(", ")
                )
            })
        };
        let inputs = PlanInputs {
            lane_count: lane_machines.len().max(1),
            lane_machines: Some(&lane_machines),
            pricing: &pricing,
            now: self.now(),
            through,
            refusal_for: Some(&refusal),
            hold_for: Some(&hold),
            by_volume: self.settings.by_volume,
        };
        plan_queue_refs(running, pending, &inputs)
    }

    /// `connected_machines()` (§25.2), in lane order.
    pub fn connected_machines(&self) -> Vec<Value> {
        let mut order: Vec<(String, String, usize)> = Vec::new();
        for lane in &self.lanes {
            let Some(m) = self.machines.get(&lane.pid) else {
                continue;
            };
            match order.iter_mut().find(|(n, _, _)| *n == m.name) {
                Some(e) => e.2 += 1,
                None => order.push((m.name.clone(), m.pid.clone(), 1)),
            }
        }
        let configuring = self.configuring();
        let now = self.now();
        order
            .into_iter()
            .map(|(name, pid, slots)| {
                let mut row = Map::new();
                row.insert("machine".into(), json!(name));
                row.insert("slots".into(), json!(slots));
                let standby = !self.held(&name)
                    && self
                        .lanes
                        .iter()
                        .any(|l| l.pid == pid && l.waiting_for_faster && l.session.is_none());
                if standby {
                    row.insert("standby".into(), json!(true));
                }
                if let Some(b) = self.breakers.get(&pid).filter(|b| b.is_open(now)) {
                    row.insert("held".into(), json!("downloads"));
                    row.insert("held_until".into(), json!(b.open_until));
                    row.insert("held_error".into(), json!(b.last_error));
                }
                let backoffs = self.start_backoffs(&name);
                if !backoffs.is_empty() {
                    row.insert("cannot_start".into(), Value::Array(backoffs));
                }
                if let Some(line) = configuring.get(&name) {
                    row.insert("configuring".into(), line.clone());
                }
                Value::Object(row)
            })
            .collect()
    }

    pub fn speed(&self, running: &[Map<String, Value>]) -> Vec<Value> {
        let rows: Vec<RowRef> = self
            .run_rows()
            .iter()
            .map(|r| RowRef {
                id: r.id.clone(),
                name: r.name.clone(),
            })
            .collect();
        speed_report(&rows, running, &self.rates, SPEED_WINDOW_SECONDS)
    }

    /// `skipped_missing_pages()`.
    pub fn skipped_missing_pages(&self) -> Vec<Value> {
        let library = self.library();
        self.owed
            .volumes
            .iter()
            .filter(|(_, v)| !v.skipped.is_empty())
            .map(|(rel, v)| {
                let job = Job::new(rel, "");
                let names: Vec<String> = v
                    .skipped
                    .iter()
                    .filter_map(|g| {
                        self.settings
                            .rows
                            .iter()
                            .find(|r| *r.id == **g)
                            .map(|r| r.name.clone())
                    })
                    .collect();
                json!({
                    "series": job.series(),
                    "volume": job.volume(),
                    "missing_pages": v.missing_pages,
                    "page_count": self.deps.facts.page_count(&library.join(rel)),
                    "generations": names,
                })
            })
            .collect()
    }

    /// What the cloud library refused for good, as jobs with the provider's answer; without
    /// those that have a failure record of their own.
    fn blocked_jobs(&self) -> impl Iterator<Item = (Job, &Generation, &str)> {
        self.owed.volumes.iter().flat_map(move |(rel, v)| {
            v.blocked.iter().filter_map(move |b| {
                let row = self.settings.rows.iter().find(|r| *r.id == *b.row)?;
                let job = if b.upgrade {
                    Job::upgrade(rel, &b.row)
                } else {
                    Job::new(rel, &b.row)
                };
                (!self.failures.contains_key(&self.failure_key_of(&job, row))).then_some((
                    job,
                    row,
                    b.error.as_str(),
                ))
            })
        })
    }

    /// The failure records as the queue page lists them, and what the cloud library refused
    /// (`refused`: it waits for a retry), sorted by (series, volume).
    pub fn failed_list(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .failures
            .values()
            .filter_map(Value::as_object)
            .map(|e| {
                let g = |k: &str| e.get(k).cloned().unwrap_or(Value::Null);
                json!({
                    "series": g("series"), "volume": g("volume"), "generation": g("generation"),
                    "engine": g("engine"), "detector": g("detector"), "error": g("error"),
                    "attempts": e.get("attempts").cloned().unwrap_or(json!(1)),
                    "last_attempt_at": g("last_attempt_at"), "log_file": g("log_file"),
                })
            })
            .collect();
        out.extend(self.blocked_jobs().map(|(job, row, error)| {
            json!({
                "series": job.series(), "volume": job.volume(), "generation": row.name,
                "engine": row.engine, "detector": row.effective_detector(), "error": error,
                "attempts": 1, "last_attempt_at": null, "log_file": null, "refused": true,
            })
        }));
        out.sort_by(|a, b| {
            let k = |v: &Value| {
                (
                    v["series"].as_str().unwrap_or("").to_string(),
                    v["volume"].as_str().unwrap_or("").to_string(),
                )
            };
            k(a).cmp(&k(b))
        });
        out
    }

    /// The enabled rows in run order ([`Self::run_rows`]): `[{id, name, engine,
    /// detector}]`.
    pub fn generation_order(&self) -> Vec<Value> {
        self.run_rows().iter().map(|r| json!({"id": r.id, "name": r.name, "engine": r.engine, "detector": r.effective_detector()})).collect()
    }

    /// `QueueAPI.raw_status` (the input of the queue page's shaping).
    pub fn raw_status(&mut self) -> RawStatus {
        let running = self.running_jobs();
        let pending = self.pending_jobs();
        let items = Self::plan_item_refs(&pending, &running);
        let plan = self.queue_plan_refs(&running, &items, None);
        let mut raw = Map::new();
        raw.insert(
            "current".into(),
            plan.running
                .first()
                .cloned()
                .map_or(Value::Null, Value::Object),
        );
        raw.insert(
            "current_jobs".into(),
            Value::Array(plan.running.iter().cloned().map(Value::Object).collect()),
        );
        raw.insert(
            "pending_ocr".into(),
            // Moved, not copied: a large queue's list is thousands of entries.
            Value::Array(plan.pending.into_iter().map(Value::Object).collect()),
        );
        raw.insert("queue_done_at".into(), json!(plan.done_at));
        raw.insert(
            "pending_thumbnails".into(),
            json!(self.deps.facts.pending_thumbnails()),
        );
        raw.insert("failed".into(), Value::Array(self.failed_list()));
        raw.insert("backend".into(), json!(self.backend_label()));
        raw.insert("generations".into(), Value::Array(self.generation_order()));
        // Why `generations` are in the order they are: configured, waiting (for every
        // layer of the preset to be measured) or measured (fastest first).
        raw.insert("run_order".into(), json!(self.run_order_reason().as_str()));
        raw.insert(
            "queue_order".into(),
            json!(if self.settings.by_volume {
                "volume"
            } else {
                "generation"
            }),
        );
        raw.insert(
            "skipped_missing_pages".into(),
            Value::Array(self.skipped_missing_pages()),
        );
        raw.insert(
            "paused_for_benchmark".into(),
            self.paused_for_benchmark().unwrap_or(Value::Null),
        );
        raw.insert("first_estimates".into(), Value::Array(self.quick_views()));
        raw.insert(
            "processing_hold".into(),
            self.processing_hold().unwrap_or(Value::Null),
        );
        raw.insert("held_rows".into(), Value::Array(self.held_rows()));
        raw.insert(
            "connected_machines".into(),
            Value::Array(self.connected_machines()),
        );
        raw.insert("speed".into(), Value::Array(self.speed(&plan.running)));
        raw.insert("orphans_unproven".into(), json!(self.orphans_unproven));
        raw.insert("walks".into(), json!(self.walks));
        if self.waiting_for_library {
            raw.insert("initial_scan".into(), json!({"stage":"listing"}));
        } else if self.walks == 0 && self.remote_library() {
            raw.insert(
                "initial_scan".into(),
                json!({
                    "stage":"checking", "done":self.owed.checked, "total":self.owed.total
                }),
            );
        }
        raw
    }

    fn backend_label(&self) -> String {
        if self.settings.local_processing {
            self.machines
                .get(LOCAL)
                .map(|m| m.host.backend.clone())
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "onnxruntime".into())
        } else {
            "remote processors".into()
        }
    }

    /// The rows one volume is still owed: primary first, then list order.
    pub fn owed_rows(&self, rel: &str) -> Vec<OwedRow> {
        let Some(v) = self.owed.volumes.get(rel) else {
            return Vec::new();
        };
        let mut rows: Vec<OwedRow> = self
            .enabled_rows()
            .into_iter()
            .filter(|r| v.rows.iter().any(|g| **g == *r.id) || (v.upgrade && r.primary))
            .map(|r| OwedRow {
                id: r.id,
                name: r.name,
                primary: r.primary,
            })
            .collect();
        rows.sort_by_key(|r| !r.primary);
        rows
    }

    /// [`crate::ocr::actor::OwedBoard`]: what [`Self::owed_rows`] gives for every
    /// owed volume, in one pass.
    pub fn owed_board(&self) -> crate::ocr::actor::OwedBoard {
        let mut rows: Vec<OwedRow> = self
            .enabled_rows()
            .into_iter()
            .map(|r| OwedRow {
                id: r.id,
                name: r.name,
                primary: r.primary,
            })
            .collect();
        rows.sort_by_key(|r| !r.primary);
        let volumes = self
            .owed
            .volumes
            .iter()
            .filter_map(|(rel, v)| {
                let owed: Vec<u16> = rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        v.rows.iter().any(|g| **g == *r.id) || (v.upgrade && r.primary)
                    })
                    .filter_map(|(i, _)| u16::try_from(i).ok())
                    .collect();
                (!owed.is_empty()).then(|| (rel.clone(), owed))
            })
            .collect();
        crate::ocr::actor::OwedBoard { rows, volumes }
    }

    /// `OcrControl.volume_pending`: `[{kind, id, eta}]`, None when this process schedules
    /// nothing, `[]` when nothing is owed.
    pub fn volume_pending(&mut self, rel: &str, max_items: Option<usize>) -> Vec<Value> {
        let job = Job::new(rel, "");
        let (series, volume) = (job.series().to_string(), job.volume().to_string());
        let owed = self.owed_rows(rel);
        if owed.is_empty() {
            return Vec::new();
        }
        let mut planned: Vec<Map<String, Value>> = Vec::new();
        if self.queue_hold().is_none() {
            let running = self.running_jobs();
            let pending = self.pending_jobs();
            let items = Self::plan_item_refs(&pending, &running);
            let last = items
                .iter()
                .enumerate()
                .rev()
                .find(|(_, e)| {
                    e.get("series").and_then(Value::as_str) == Some(series.as_str())
                        && e.get("volume").and_then(Value::as_str) == Some(volume.as_str())
                })
                .map(|(i, _)| i)
                .filter(|l| max_items.is_none_or(|m| *l < m));
            let plan = match last {
                Some(l) => self.queue_plan_refs(&running, &items, Some(l as i64)),
                None => self.queue_plan_refs(&running, &[], None),
            };
            planned.extend(plan.running);
            planned.extend(plan.pending);
        }
        pending_entries(&owed, &series, &volume, &planned)
    }

    /// `OcrControl.queue_document`: `(held, volumes, pending_volumes)` for the reader's
    /// queue file ([`bunko_sched::queue_window`]): every running job, the jobs claimed
    /// but not started, then the next [`QUEUE_REPORT_LIMIT`] waiting jobs that finish
    /// soonest, grouped by volume. A volume carries only its listed jobs (plus those a
    /// row hold keeps, shown held); a job left out is still owed, and the volume's
    /// manifest ([`Self::volume_pending`]) names every one.
    pub fn queue_document(&mut self) -> (Option<&'static str>, Vec<Value>, usize) {
        use bunko_sched::queue_window::{Listed, queue_window};
        let held = self.queue_hold();
        let running = self.running_jobs();
        let pending = self.pending_jobs();
        let items = Self::plan_item_refs(&pending, &running);
        let plan = self.queue_plan_refs(&running, &items, None);
        // Claimed, no card yet: the session is opening or the archive is being spooled.
        // Sorted so the file (and its ETag) does not follow the map's order.
        let mut waiting_claims: Vec<&Job> = self
            .claims
            .keys()
            .filter(|j| !self.cards.contains_key(*j))
            .collect();
        waiting_claims.sort();
        let claimed: Vec<Map<String, Value>> = waiting_claims
            .into_iter()
            .filter_map(|job| {
                let row = self.row(&job.gid)?;
                let mut e = Map::new();
                e.insert("series".into(), json!(job.series()));
                e.insert("volume".into(), json!(job.volume()));
                e.insert("generation_id".into(), json!(row.id));
                e.insert("generation".into(), json!(row.name));
                Some(e)
            })
            .collect();
        // Held, the plan still prices jobs on idle lanes at "now + run time": order by
        // plan position, or the window would reorder itself as the clock moves.
        let window = queue_window(&plan, &claimed, QUEUE_REPORT_LIMIT, held.is_none());
        let mut volumes = Vec::new();
        for listed in &window.volumes {
            let mut out = Vec::new();
            for job in &listed.jobs {
                let gid = job
                    .entry
                    .get("generation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(row) = self.settings.rows.iter().find(|r| r.id == gid) else {
                    continue;
                };
                let state = match job.state {
                    Listed::Running => "running",
                    Listed::Claimed => "queued",
                    Listed::Waiting
                        if held.is_some() || bunko_sched::py::truthy(job.entry.get("held")) =>
                    {
                        "held"
                    }
                    Listed::Waiting => "queued",
                };
                let eta = match (job.state, state) {
                    (Listed::Claimed, _) | (_, "held") => None,
                    _ => job
                        .entry
                        .get("eta_at")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                };
                let mut progress = Value::Null;
                if job.state == Listed::Running {
                    let done = job.entry.get("done_pages").and_then(Value::as_f64);
                    let total = job.entry.get("total_pages").and_then(Value::as_f64);
                    if let (Some(d), Some(t)) = (done, total)
                        && t > 0.0
                    {
                        progress = json!(bunko_sched::py::round_to((d / t).clamp(0.0, 1.0), 3));
                    }
                }
                let parts = row_parts(row);
                out.push(json!({"kind": if row.primary { "ocr" } else { "layer" }, "id": row.name, "parts": parts, "state": state, "eta": eta, "progress": progress}));
            }
            if !out.is_empty() {
                volumes
                    .push(json!({"series": listed.series, "volume": listed.volume, "jobs": out}));
            }
        }
        (held, volumes, window.pending_volumes)
    }

    /// The whole queue for the queue file v2 (`docs/design/queue-file-v2.md` §5): every
    /// owed (volume, row) of the owed board, grouped by series fold key, each as the
    /// plan sees it now (running with its start and predicted finish, claimed, or
    /// waiting with its predicted finish, untimed when the plan cannot time it or does
    /// not hold it: failure backoff). Volumes at the library root, or deeper than one
    /// folder, have no series file and are left out. Prices the plan once.
    pub fn series_queue_snapshot(&mut self) -> bunko_sched::series_queue::Snapshot {
        use std::collections::{BTreeSet, HashMap};

        use bunko_sched::series_queue::{LiveJob, LiveState, RowDesc, SeriesLive, Snapshot};

        let now = self.now();
        let held = self.queue_hold().map(str::to_string);
        let running = self.running_jobs();
        let pending = self.pending_jobs();
        let items = Self::plan_items(&pending, &running);
        let plan = self.queue_plan(&running, &items, None);
        let mut rows = self.enabled_rows();
        rows.sort_by_key(|r| !r.primary);
        let name_of: HashMap<&str, &str> = rows
            .iter()
            .map(|r| (r.id.as_str(), r.name.as_str()))
            .collect();
        let descs: Vec<RowDesc> = rows
            .iter()
            .map(|r| RowDesc {
                kind: if r.primary { "ocr" } else { "layer" }.into(),
                id: r.name.clone(),
                parts: row_parts(r),
            })
            .collect();
        let text = |e: &Map<String, Value>, k: &str| {
            e.get(k).and_then(Value::as_str).unwrap_or("").to_string()
        };
        let id = |e: &Map<String, Value>| {
            (
                text(e, "series"),
                text(e, "volume"),
                text(e, "generation_id"),
            )
        };
        // Jobs held one by one before the plan (an upgrade waiting while this Bunko
        // claims a cloud library): their row is not held, they are only untimed.
        let held_jobs: HashSet<(String, String, String)> = items
            .iter()
            .filter(|e| bunko_sched::py::truthy(e.get("held")))
            .map(id)
            .collect();
        // Predicted finishes by (series, volume, row id).
        let mut finish: HashMap<(String, String, String), f64> = HashMap::new();
        let mut held_rows: BTreeSet<String> = BTreeSet::new();
        for e in plan.running.iter().chain(plan.pending.iter()) {
            let gid = text(e, "generation_id");
            if bunko_sched::py::truthy(e.get("held"))
                && !held_jobs.contains(&id(e))
                && let Some(name) = name_of.get(gid.as_str())
            {
                held_rows.insert((*name).to_string());
            }
            if let Some(seconds) = e.get("eta_seconds").and_then(Value::as_f64) {
                finish
                    .entry((text(e, "series"), text(e, "volume"), gid))
                    .or_insert(now + seconds);
            }
        }
        for (gid, _) in self.precision_holds() {
            if let Some(name) = name_of.get(gid.as_str()) {
                held_rows.insert((*name).to_string());
            }
        }
        let started: HashMap<(&str, &str), f64> = self
            .cards
            .iter()
            .map(|(job, card)| {
                let t0 = card
                    .get("started_at")
                    .and_then(Value::as_f64)
                    .unwrap_or(now);
                ((&*job.rel, &*job.gid), t0)
            })
            .collect();
        let claimed: HashSet<(&str, &str)> = self
            .claims
            .keys()
            .map(|job| (&*job.rel, &*job.gid))
            .collect();
        let board = self.owed_board();
        let mut series: std::collections::BTreeMap<String, SeriesLive> = Default::default();
        for (rel, owed) in &board.volumes {
            let job = Job::new(rel, "");
            let folder = job.series();
            if folder == "." || folder.contains('/') {
                continue;
            }
            let stem = job.volume().to_string();
            let mut jobs = Vec::new();
            for i in owed {
                let Some(row) = board.rows.get(usize::from(*i)) else {
                    continue;
                };
                let e = finish
                    .get(&(folder.to_string(), stem.clone(), row.id.clone()))
                    .copied();
                let key = (rel.as_str(), row.id.as_str());
                let state = if let Some(t0) = started.get(&key) {
                    LiveState::Running { t0: *t0, e }
                } else if claimed.contains(&key) {
                    LiveState::Claimed
                } else {
                    LiveState::Queued { e }
                };
                jobs.push(LiveJob {
                    row: row.name.clone(),
                    state,
                });
            }
            if jobs.is_empty() {
                continue;
            }
            series
                .entry(bunko_core::names::fold_name(folder))
                .or_insert_with(|| SeriesLive {
                    folder: folder.to_string(),
                    vols: Default::default(),
                })
                .vols
                .insert(stem, jobs);
        }
        // Volumes finished lately and owing nothing again: a file names them done
        // even when it never showed them (a job queued and finished between looks).
        let day = bunko_sched::series_queue::DONE_KEEP_SECONDS as f64;
        let mut finished: std::collections::BTreeMap<
            String,
            (String, std::collections::BTreeMap<String, f64>),
        > = Default::default();
        for (rel, at) in &self.recent_finished {
            if *at + day <= now || board.volumes.contains_key(rel.as_str()) {
                continue;
            }
            // Refused: neither owed nor done.
            if self
                .owed
                .volumes
                .get(rel)
                .is_some_and(|v| !v.blocked.is_empty())
            {
                continue;
            }
            let job = Job::new(rel, "");
            let folder = job.series();
            if folder == "." || folder.contains('/') {
                continue;
            }
            finished
                .entry(bunko_core::names::fold_name(folder))
                .or_insert_with(|| (folder.to_string(), Default::default()))
                .1
                .insert(job.volume().to_string(), *at);
        }
        Snapshot {
            now,
            rows: descs,
            held,
            held_rows,
            series,
            finished,
        }
    }
}

/// What a reader labels a row's job by, as the finished file will carry it
/// (`ocr_engine.parts`): recognizer, then detector, with versions.
fn row_parts(row: &Generation) -> Value {
    Value::Array(
        bunko_core::engines::parts(&row.engine, row.effective_detector())
            .iter()
            .map(|p| {
                let mut part = json!({"role": p.role, "name": p.name});
                if !p.version.is_empty() {
                    part["version"] = json!(p.version);
                }
                part
            })
            .collect(),
    )
}

/// One machine's speed on one row, as the admin speed list and the preset picker read
/// it, unrounded: its real throughput and its own benchmark (pages a second).
#[derive(Debug, Clone, Copy)]
pub struct RowSpeed {
    pub found: Option<bunko_sched::throughput::Throughput>,
    pub bench_pps: Option<f64>,
}

impl RowSpeed {
    /// The rate the presets order by: the benchmark where there is one, else the real
    /// throughput; None when neither is a positive finite rate.
    pub fn rate(&self) -> Option<(f64, bool)> {
        self.bench_pps
            .map(|r| (r, true))
            .or_else(|| self.found.map(|f| (f.pages_per_second(), false)))
            .filter(|(r, _)| r.is_finite() && *r > 0.0)
    }
}

/// One machine's [`RowSpeed`]s, rows it has nothing for left out.
#[derive(Debug, Clone)]
pub struct MachineSpeeds {
    pub name: String,
    pub local: bool,
    pub connected: bool,
    /// Its host as last registered (None for this server).
    pub host: Option<Value>,
    pub rows: Vec<(Generation, RowSpeed)>,
}

/// `bench_flat`: a profile's bench (its own `pages_per_second`), else a
/// `.ocr-bench.json` result (`best`, then `baseline`). The first positive rate.
fn bench_rate(bench: Option<&Map<String, Value>>, bench_flat: bool) -> Option<f64> {
    let blocks: Vec<Option<&Value>> = match bench {
        None => Vec::new(),
        Some(b) if bench_flat => vec![b.get("pages_per_second")],
        Some(b) => vec![
            b.get("best").and_then(|v| v.get("pages_per_second")),
            b.get("baseline").and_then(|v| v.get("pages_per_second")),
        ],
    };
    blocks
        .into_iter()
        .flatten()
        .filter(|v| v.is_number())
        .filter_map(Value::as_f64)
        .find(|v| *v > 0.0)
}

/// One (machine, layer) line of the admin speed list (`_speed_layer`), or None when
/// there is nothing to say.
fn speed_layer(row: &Generation, speed: &RowSpeed) -> Option<Value> {
    let (found, bench_pps) = (speed.found, speed.bench_pps);
    if found.is_none() && bench_pps.is_none() {
        return None;
    }
    Some(json!({
        "generation_id": row.id,
        "generation": row.name,
        "pages_per_minute": found.map(|f| bunko_sched::py::round_to(f.pages_per_minute(), 1)),
        "volumes": found.map_or(0, |f| f.volumes),
        "last_at": found.and_then(|f| f.last_at),
        "bench_pages_per_minute": bench_pps.map(|p| bunko_sched::py::round_to(p * 60.0, 1)),
    }))
}

/// `_hardware(host)`: `{cpu, gpu}` as text, or None for nothing to show.
fn hardware(host: Option<&Value>) -> Value {
    let Some(Value::Object(h)) = host else {
        return Value::Null;
    };
    let pick = |k: &str| match h.get(k) {
        Some(v) if bunko_sched::py::truthy(Some(v)) => match v {
            Value::String(s) => json!(s),
            other => json!(other.to_string()),
        },
        _ => Value::Null,
    };
    let (cpu, gpu) = (pick("cpu"), pick("gpu"));
    if cpu.is_null() && gpu.is_null() {
        Value::Null
    } else {
        json!({"cpu": cpu, "gpu": gpu})
    }
}

impl Scheduler {
    /// `_processor_speed`: per machine, per row it has run, what it really delivers
    /// (real throughput) beside its own benchmark — this server first (while it does
    /// OCR), then every connected processor, then every remembered one.
    pub fn admin_speed(&self, local_host: Option<&Value>) -> Vec<Value> {
        self.row_speeds(local_host, false)
    }

    /// An upgrade can re-enable a previously measured model. Keep those rates
    /// available to the picker without adding disabled rows to activity reports.
    pub fn preset_speeds(&self) -> Vec<Value> {
        self.row_speeds(None, true)
    }

    fn row_speeds(&self, local_host: Option<&Value>, include_disabled: bool) -> Vec<Value> {
        self.machine_speeds(include_disabled)
            .into_iter()
            .map(|m| {
                let layers: Vec<Value> = m
                    .rows
                    .iter()
                    .filter_map(|(row, speed)| speed_layer(row, speed))
                    .collect();
                if m.local {
                    json!({"name": m.name, "local": true, "connected": true,
                        "host": local_host.cloned().unwrap_or(Value::Null), "layers": layers})
                } else {
                    json!({"name": m.name, "local": false, "connected": m.connected,
                        "host": hardware(m.host.as_ref()), "layers": layers})
                }
            })
            .collect()
    }

    /// What [`Self::preset_speeds`] shows, unrounded: this server first (while it does
    /// OCR), then every connected processor, then every remembered one.
    pub fn machine_speeds(&self, include_disabled: bool) -> Vec<MachineSpeeds> {
        use bunko_sched::throughput::{RECENT_VOLUMES, profile_throughput, records_throughput};
        let rows: Vec<Generation> = self
            .settings
            .rows
            .iter()
            .filter(|r| r.enabled || (include_disabled && r.retired.is_none()))
            .cloned()
            .collect();
        if rows.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.settings.local_processing {
            let history = self.congestion.load();
            let saved = bunko_sched::bench_file::BenchFile::new(&self.storage()).load();
            let mut speeds = Vec::new();
            for row in &rows {
                let records: Vec<Value> = history
                    .iter()
                    .find(|(id, _)| *id == row.id)
                    .map(|(_, runs)| runs.iter().cloned().map(Value::Object).collect())
                    .unwrap_or_default();
                let found = records_throughput(&records, RECENT_VOLUMES);
                let mine = saved.get(&row.id).and_then(Value::as_object);
                let measured_here = mine.is_some_and(|m| {
                    matches!(m.get("processor"), None | Some(Value::Null))
                        || m.get("processor")
                            .and_then(Value::as_str)
                            .is_some_and(|p| p.is_empty() || p == LOCAL)
                });
                let bench_pps = if measured_here {
                    bench_rate(mine, false)
                } else {
                    let profile = self.machine_profile(LOCAL, row);
                    bench_rate(profile.and_then(|p| p.bench).as_ref(), true)
                };
                if found.is_some() || bench_pps.is_some() {
                    speeds.push((row.clone(), RowSpeed { found, bench_pps }));
                }
            }
            out.push(MachineSpeeds {
                name: LOCAL.to_string(),
                local: true,
                connected: true,
                host: None,
                rows: speeds,
            });
        }
        let connected: Vec<&super::Machine> = self
            .machines
            .values()
            .filter(|m| !m.local && m.connected())
            .collect();
        let mut names: Vec<String> = connected.iter().map(|m| m.name.clone()).collect();
        let mut remembered: Vec<String> = self
            .profiles
            .names()
            .into_iter()
            .filter(|n| !names.contains(n))
            .collect();
        remembered.sort();
        names.extend(remembered);
        for name in names {
            let live = connected.iter().find(|m| m.name == name);
            let mut speeds = Vec::new();
            for row in &rows {
                let profile = match live {
                    Some(_) => self.machine_profile(&name, row),
                    None => self.profiles.row_for(
                        &name,
                        &row.id,
                        Some(&row.output_affecting()),
                        &row.precision,
                        crate::ocr::profiles::Formats::Recorded,
                    ),
                };
                let Some(profile) = profile else { continue };
                let runs = Value::Object(profile.runs.clone());
                let speed = RowSpeed {
                    found: profile_throughput(Some(&runs)),
                    bench_pps: bench_rate(profile.bench.as_ref(), true),
                };
                if speed.found.is_some() || speed.bench_pps.is_some() {
                    speeds.push((row.clone(), speed));
                }
            }
            let host = match live {
                Some(m) => Some(m.host_value.clone()),
                None => self.profiles.load(&name).get("host").cloned(),
            };
            out.push(MachineSpeeds {
                name,
                local: false,
                connected: live.is_some(),
                host,
                rows: speeds,
            });
        }
        out
    }
}
