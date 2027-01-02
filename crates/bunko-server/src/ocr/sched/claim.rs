//! The claim (spec ocr-scheduling §7): which job a lane takes, decided in one place.
//! Phase A refuses cheaply, phase B proposes the queue in order and prices the walk
//! (earliest-finish, warm sessions, backoffs, autobench gating), phase C takes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bunko_core::generations::Generation;
use bunko_proto::{PoolsSpec, RowSpec};
use bunko_sched::breaker::{BackoffState, backoff_state};
use bunko_sched::eft::{
    EftLane, EftParams, InflightCard, WarmMachine, earliest_finish_claim_where, lane_free_in,
    single_volume_rows, warm_session_wins,
};
use bunko_sched::failures::{Eligibility, Fleet, eligibility_in, failure_key};
use bunko_sched::job_order::{JobKey, order_jobs};
use bunko_sched::plan::{LanePricing, MachineBench, Pricing};
use serde_json::{Map, Value};

use super::{Claimed, Lane, Msg, Scheduler};
use crate::ocr::owed::{PageSuffixes, read_page_suffixes};
use crate::ocr::profiles::{
    Formats, RowProfile, machine_pools, machine_pools_marked, profile_key, runner_pools,
};
use crate::ocr::types::{Job, LOCAL, Stamp, stamp_of};

/// What `machine_reads` knows of a volume's page formats.
enum Suffixes {
    Known(Arc<[String]>),
    /// Not readable (gone, damaged, an I/O error on a local disk): the claim's own
    /// checks decide, as for any machine.
    Unknown,
    /// Being read on a helper (remote store): offered once known.
    Wait,
}

impl From<&PageSuffixes> for Suffixes {
    fn from(read: &PageSuffixes) -> Self {
        match read {
            PageSuffixes::Read(suffixes) => Suffixes::Known(suffixes.clone()),
            PageSuffixes::Unreadable => Suffixes::Unknown,
        }
    }
}

/// The most page-suffix reads asked of a helper at a time (remote store).
pub const SUFFIX_BATCH: usize = 8;

/// The start of [`Scheduler::upgrade_hold`]'s reason.
pub const UPGRADES_WAIT: &str = "Upgrades wait until this Bunko holds the library";

/// Appended to a row id to name that row's upgrade jobs in the queue order: they are a
/// group of their own, ranked right after the row's missing files. Row ids are
/// `[A-Za-z0-9_-]`, so the name never collides with a real row.
pub const UPGRADE_CLASS: &str = "\u{1}upgrade";

/// What phase B decided about the earliest-finish walk.
#[derive(Default, Debug)]
pub struct EftOutcome {
    pub mine: Option<Job>,
    pub skip: HashSet<Job>,
}

/// `supported_for(device)` on a processor's reported devices: what the row's model
/// device computes in for a row asking `mode`, as the engines there will resolve it
/// (`bunko_sched::precision::device_formats`: bf16 only where native for the auto
/// modes, wherever it exists for a forced `bf16`). `auto` is the first GPU when it runs
/// the row's `engine` (any recognizer with `None`) in some format, else the CPU, as the
/// engines place it. `None`: the card is not reported.
pub fn supported_for(
    catalog: &bunko_proto::Catalog,
    device: &str,
    mode: &str,
    engine: Option<&str>,
) -> Option<HashSet<String>> {
    let of = |d: &bunko_proto::Device| -> HashSet<String> {
        bunko_sched::precision::device_formats(
            mode,
            &bunko_sched::precision::formats_for_engine(&d.formats, &d.format_engines, engine),
            d.provider
                .as_deref()
                .or(Some(if d.id == "cpu" { "cpu" } else { "" })),
            d.arch.as_deref(),
        )
        .into_iter()
        .collect()
    };
    let fp32 = || HashSet::from(["fp32".to_string()]);
    let cpu = || {
        catalog
            .devices
            .iter()
            .find(|d| d.id == "cpu")
            .map(of)
            .unwrap_or_else(fp32)
    };
    match device {
        "cpu" => Some(cpu()),
        // The engines place an automatic row on the first GPU when it runs the row's
        // engine in some format, else on the CPU (`runtime::place_runnable`).
        "" | "auto" => Some(
            match catalog.devices.iter().find(|d| d.id.starts_with("gpu:")) {
                Some(d)
                    if !bunko_sched::precision::formats_for_engine(
                        &d.formats,
                        &d.format_engines,
                        engine,
                    )
                    .is_empty() =>
                {
                    of(d)
                }
                _ => cpu(),
            },
        ),
        id => catalog.devices.iter().find(|d| d.id == id).map(of),
    }
}

/// `row_refusal`: a forced precision the machine's model device cannot run.
pub fn precision_refusal(
    row: &Generation,
    catalog: &bunko_proto::Catalog,
    stage_device: &Map<String, Value>,
) -> Option<String> {
    if !row.precision_applies() || !bunko_core::engines::is_forced_precision(&row.precision) {
        return None;
    }
    let device = stage_device
        .get("engine")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let mode = &row.precision;
    match supported_for(catalog, device, mode, Some(&row.engine)) {
        Some(s) if s.contains(mode.as_str()) => None,
        Some(_) => Some(format!("it cannot run {mode} ({mode} not supported)")),
        None if mode == "fp32" => None,
        None => Some(format!("it cannot run {mode} (card not reported)")),
    }
}

/// `catalog_can_run`: None when the machine can run the row as it would run it.
pub fn catalog_can_run(
    catalog: &bunko_proto::Catalog,
    row: &Generation,
    stage_device: &Map<String, Value>,
) -> Option<String> {
    if !catalog.engines.contains(&row.engine) {
        return Some(format!("{} is not installed on this processor", row.engine));
    }
    if let Some(why) = engine_revision_refusal(catalog, &row.engine) {
        return Some(why);
    }
    let detector = row.effective_detector();
    if !detector.is_empty() && !catalog.detectors.iter().any(|d| d == detector) {
        return Some(format!(
            "the {detector} detector is not installed on this processor"
        ));
    }
    let known: HashSet<&str> = catalog.devices.iter().map(|d| d.id.as_str()).collect();
    let mut pins: Vec<(&String, &Value)> = stage_device.iter().collect();
    pins.sort_by(|a, b| a.0.cmp(b.0));
    for (stage, device) in pins {
        let device = device.as_str().unwrap_or("");
        if !["auto", "cpu", ""].contains(&device) && !known.contains(device) {
            return Some(format!(
                "{stage} is pinned to {device}, which this processor does not report"
            ));
        }
    }
    precision_refusal(row, catalog, stage_device)
}

/// A processor whose build of `engine` writes an older revision than this library's
/// ([`bunko_layout::sidecar::engine_revision`]): what it made would be outdated at once
/// and queued again by the upgrade, round after round.
pub fn engine_revision_refusal(catalog: &bunko_proto::Catalog, engine: &str) -> Option<String> {
    let has = catalog.engine_revision(engine);
    let wanted = bunko_layout::sidecar::engine_revision(engine);
    (has < wanted).then(|| {
        format!(
            "its {engine} is revision {has}, older than this library's revision {wanted}; update the processor"
        )
    })
}

/// `model_device(row, None)`: where the row's model sits under its own placement.
pub fn model_device(row: &Generation) -> &str {
    row.pools
        .stage_device
        .get("engine")
        .map(String::as_str)
        .filter(|d| !d.is_empty())
        .unwrap_or("auto")
}

/// `resolve_device(asked, gpu)`: what `auto` means on a machine.
fn resolve_device(asked: &str, has_gpu: bool) -> String {
    match asked {
        "" | "auto" => {
            if has_gpu {
                "gpu:0".into()
            } else {
                "cpu".into()
            }
        }
        other => other.to_string(),
    }
}

/// `_precision_pick_needed`: a balanced/speed row with candidates to choose between
/// on that machine and no current pick.
pub fn precision_pick_needed(
    row: &Generation,
    profile: Option<&RowProfile>,
    supported: Option<&BTreeSet<String>>,
) -> bool {
    use bunko_sched::precision as policy;
    if !row.precision_applies() {
        return false;
    }
    let Some(supported) = supported else {
        return false;
    };
    let usable =
        policy::resolve_mode(&row.engine, &row.precision, Some(supported), None, "").usable;
    if !policy::needs_bench(&row.precision, &usable) {
        return false;
    }
    policy::bench_pick(profile.and_then(|p| p.bench.as_ref()), &row.precision)
        .0
        .is_none()
}

impl Scheduler {
    // --- candidates -----------------------------------------------------------------------

    /// The job replaces OCR the volume already has rather than filling a gap: the
    /// primary's upgrade (generate, then swap), or a layer that is Bunko's own output at
    /// an older engine revision.
    pub fn is_upgrade(&self, job: &Job) -> bool {
        job.upgrade
            || self
                .owed
                .volumes
                .get(&*job.rel)
                .is_some_and(|v| v.outdated.contains(&job.gid))
    }

    /// `(series, volume, order group)` as `order_jobs` reads it. A row's upgrade jobs
    /// are a group of their own (own positions, own series cursor), ranked right after
    /// the row's missing files by [`Self::order_rank`].
    pub fn job_key(&self, job: &Job) -> JobKey {
        let class = if self.is_upgrade(job) {
            UPGRADE_CLASS
        } else {
            ""
        };
        JobKey {
            series: job.series().to_string(),
            volume: job.volume().to_string(),
            generation_id: format!("{}{class}", job.gid),
        }
    }

    /// The rank of every order group: row i of the run order ([`Self::run_rows`])
    /// ranks its missing files 2i, its upgrades 2i+1. Each generation's upgrades run at
    /// its place in the run order, after its missing files and before the next
    /// generation's.
    pub fn order_rank(&self) -> HashMap<String, usize> {
        let mut rank = HashMap::new();
        for (i, r) in self.run_rows().iter().enumerate() {
            rank.insert(r.id.clone(), 2 * i);
            rank.insert(format!("{}{UPGRADE_CLASS}", r.id), 2 * i + 1);
        }
        rank
    }

    pub fn failure_key_of(&self, job: &Job, row: &Generation) -> String {
        if job.upgrade {
            format!("{}@upgrade", job.rel)
        } else {
            failure_key(&job.rel, row.primary, &row.name)
        }
    }

    /// `_ocr_candidates`: runnable jobs (row live, not in failure backoff, not excluded),
    /// in processing order. `reset_stale` drops records a replaced archive made void.
    pub fn candidates(&mut self, exclude: &HashSet<Job>, reset_stale: bool) -> Vec<Job> {
        let now = self.now();
        let poll = self.settings.poll_interval;
        let primary = self.primary().map(|p| p.id.clone());
        let library_version = self.deps.version.clone();
        let fleet = Fleet {
            library_version: &library_version,
            machine_versions: self
                .machines
                .keys()
                .map(|pid| self.release_of(pid))
                .collect(),
        };
        let mut jobs = Vec::new();
        let mut stale: Vec<String> = Vec::new();
        for (rel, vol) in &self.owed.volumes {
            for job in super::by_volume::owed_jobs(rel, vol, primary.as_deref()) {
                let Some(row) = self.row(&job.gid) else {
                    continue;
                };
                // The key is a new string per job, and with no failure records there is
                // nothing to look up with it.
                let key = (!self.failures.is_empty()).then(|| self.failure_key_of(&job, row));
                let record = key
                    .as_ref()
                    .and_then(|k| self.failures.get(k))
                    .and_then(Value::as_object);
                match eligibility_in(record, Some(vol.mtime), now, poll, &fleet) {
                    Eligibility::BackedOff | Eligibility::Parked => continue,
                    Eligibility::Replaced => stale.extend(key),
                    _ => {}
                }
                if !exclude.contains(&job) {
                    jobs.push(job);
                }
            }
        }
        if reset_stale && !stale.is_empty() {
            for key in &stale {
                self.failures.shift_remove(key);
            }
            self.save_failures();
        }
        let ordered = order_jobs(
            jobs,
            &self.order_rank(),
            |j| self.job_key(j),
            &self.last_served,
        );
        if self.settings.by_volume {
            self.volume_order(ordered)
        } else {
            ordered
        }
    }

    /// A job is no longer owed (taken, finished, or found done at claim). Its volume is
    /// finished with its last one, also when it is off the owed board already: a walk
    /// (or an arrival's judgement) that saw the job's file in place can be answered
    /// before the scheduler hears that the file was installed. A walk that looked before
    /// the volume arrived leaves it off the board too, so there the library is asked
    /// whether another row is still owed.
    pub fn forget_candidate(&mut self, job: &Job) {
        if let Some(vol) = self.owed.volumes.get_mut(&*job.rel) {
            if job.upgrade {
                vol.upgrade = false;
            } else {
                vol.rows.retain(|g| *g != job.gid);
                vol.outdated.retain(|g| *g != job.gid);
            }
            if !vol.rows.is_empty() || vol.upgrade || !vol.skipped.is_empty() {
                return;
            }
            self.owed.volumes.remove(&*job.rel);
            self.volumes_started.remove(&*job.rel);
        } else if self.owes_a_row(&job.rel) {
            return;
        }
        self.note_finished(&job.rel);
    }

    /// Whether an enabled row of volume `rel` is owed, by the library itself (the claim's
    /// own check), not by the owed board.
    fn owes_a_row(&self, rel: &str) -> bool {
        let library = self.library();
        let probe = self.upgrade_probe();
        let probe = probe
            .as_deref()
            .map(|u| u as &dyn crate::ocr::owed::UpgradeProbe);
        bunko_core::generations::enabled_generations(&self.settings.rows)
            .any(|row| crate::ocr::owed::still_owed_with(&library, rel, row, false, probe))
    }

    /// Volume `rel` owes nothing any more: kept a day for the queue file v2's `done`
    /// entries ([`Self::recent_finished`]).
    pub fn note_finished(&mut self, rel: &str) {
        let now = self.now();
        self.recent_finished.shift_remove(rel);
        self.recent_finished.insert(rel.to_string(), now);
        let day = bunko_sched::series_queue::DONE_KEEP_SECONDS as f64;
        while self.recent_finished.len() > super::RECENT_FINISHED_MAX
            || self
                .recent_finished
                .first()
                .is_some_and(|(_, at)| *at + day <= now)
        {
            self.recent_finished.shift_remove_index(0);
        }
    }

    /// The pages the queue knows for a volume (cache count, else the zip's own).
    pub fn known_pages(&self, rel: &str) -> Option<i64> {
        if let Some(p) = self.owed.volumes.get(rel).and_then(|v| v.pages) {
            return Some(p);
        }
        self.deps.facts.page_count(&self.library().join(rel))
    }

    // --- what a machine can run --------------------------------------------------------------

    /// The machine's effective pools for a row: its stored pools over the row's own.
    pub fn machine_row_pools(&self, machine_name: &str, row: &Generation) -> Map<String, Value> {
        let profile = self.profiles.row(
            profile_key(machine_name),
            &row.id,
            Some(&row.output_affecting()),
        );
        runner_pools(&self.effective_pools(machine_name, row, profile.as_ref()))
    }

    /// The machine's pools for a row before the runner's `"auto"` clean-up, from its
    /// profile entry: what every reader of the pair's tables sees
    /// ([`Self::machine_row_pools`], [`Self::precision_on`]).
    /// - Unmarked stored tables (somebody's "Save for"), or automatic benchmarks off: a
    ///   non-empty stored table wins whole, as always.
    /// - Tables an automatic search wrote: the row's own entries win key by key
    ///   ([`machine_pools_marked`]); widths searched under another lane count are left
    ///   out while it is searched again ([`super::search_again`]).
    pub(super) fn effective_pools(
        &self,
        machine_name: &str,
        row: &Generation,
        profile: Option<&RowProfile>,
    ) -> Map<String, Value> {
        let own = row.pools.to_value();
        let Some(p) = profile else {
            return machine_pools(&Map::new(), &own);
        };
        if !(self.settings.autobench && p.autobench) {
            return machine_pools(&p.pools, &own);
        }
        let mut stored = p.pools.clone();
        if self.widths_left_out(machine_name, p) {
            stored.remove("stage_workers");
            stored.remove("queue_capacity");
        }
        machine_pools_marked(&stored, &own)
    }

    /// The page suffixes of `rel`'s volume, kept on its owed entry while its size and
    /// mtime stay ([`crate::ocr::owed::OwedVolume::page_suffixes`]). On a local library
    /// a miss is read here; on a remote one (spec §8: the actor reads no archive) it is
    /// asked of a helper ([`Self::start_suffix_reads`]) and the volume waits.
    fn page_suffixes(&mut self, rel: &str) -> Suffixes {
        let path = self.library().join(rel);
        let Some(stamp) = stamp_of(&path) else {
            return Suffixes::Unknown;
        };
        if let Some(v) = self.owed.volumes.get(rel)
            && let Some((at, read)) = &v.page_suffixes
            && *at == stamp
        {
            return Suffixes::from(read);
        }
        if self.remote_library() {
            // Only an owed volume keeps them: anything else would be asked for again
            // and again.
            // At most a batch is asked for at a time, in the order the volumes were
            // looked at (claim priority): an older processor facing a long backlog of
            // unknown volumes is offered the first it reads after one batch, not after
            // the whole backlog; the next pass asks for the next ones.
            if self.suffixes_wanted.len() < SUFFIX_BATCH
                && self.owed.volumes.contains_key(rel)
                && !self.suffixes_failed.contains(rel)
            {
                self.suffixes_wanted.insert(rel.to_string());
            }
            return Suffixes::Wait;
        }
        let Ok(read) = read_page_suffixes(&path) else {
            return Suffixes::Unknown;
        };
        let out = Suffixes::from(&read);
        if let Some(v) = self.owed.volumes.get_mut(rel) {
            v.page_suffixes = Some((stamp, read));
        }
        out
    }

    /// Read the page suffixes `machine_reads` asked for, on a helper thread (one batch
    /// of at most [`SUFFIX_BATCH`] at a time, in the order asked; called at the end of
    /// every pump). Each batch answers on its own, so the lanes look again after it.
    pub(super) fn start_suffix_reads(&mut self) {
        if self.suffixes_reading || self.suffixes_wanted.is_empty() || self.stopping {
            return;
        }
        self.suffixes_reading = true;
        let library = self.library();
        let n = self.suffixes_wanted.len().min(SUFFIX_BATCH);
        let rels: Vec<String> = self.suffixes_wanted.drain(..n).collect();
        self.run_background(Box::new(move || {
            let read = rels
                .into_iter()
                .map(|rel| {
                    let path = library.join(&rel);
                    let stamp = stamp_of(&path);
                    // A panic on a malformed archive must still answer, or no read
                    // would start again and the scan would never end: the volume is
                    // then judged by the claim's own checks, as a damaged one is.
                    let read = std::panic::catch_unwind(|| read_page_suffixes(&path))
                        .unwrap_or_else(|_| {
                            tracing::warn!("reading the page formats of {rel} panicked");
                            Ok(PageSuffixes::Unreadable)
                        })
                        .map_err(|e| e.to_string());
                    (rel, stamp, read)
                })
                .collect();
            Msg::PageSuffixesRead(read)
        }));
    }

    /// A helper's page suffixes: kept on each volume still owed, and every lane looks
    /// again. One that could not be read waits for the next walk.
    pub(super) fn page_suffixes_read(
        &mut self,
        read: Vec<(String, Option<Stamp>, Result<PageSuffixes, String>)>,
    ) {
        self.suffixes_reading = false;
        for (rel, stamp, result) in read {
            match (stamp, result) {
                (Some(stamp), Ok(read)) => {
                    if let Some(v) = self.owed.volumes.get_mut(&rel) {
                        v.page_suffixes = Some((stamp, read));
                    }
                }
                (_, Err(e)) => {
                    tracing::warn!("could not read the page formats of {rel}: {e}");
                    self.suffixes_failed.insert(rel);
                }
                // Gone meanwhile: its removal follows.
                (None, Ok(_)) => {}
            }
        }
        self.bump();
        if self.processing_hold().is_none() {
            self.maybe_start_scan();
        }
    }

    /// Whether machine `pid`'s release reads every page of `job`'s volume. This server's
    /// own OCR does; a processor is judged by the version it registered with
    /// ([`bunko_proto::PAGE_FORMATS_SINCE`]), so a volume is looked into only for a
    /// processor older than some page format. A volume it cannot read waits for one
    /// that can instead of failing there; so does one whose pages are not known yet
    /// (being read on a helper, remote store).
    pub fn machine_reads(&mut self, pid: &str, job: &Job) -> bool {
        self.machine_reading(pid, job) == Some(true)
    }

    /// [`Self::machine_reads`], telling a volume whose pages are still being read
    /// (None) from one the machine cannot read (`Some(false)`).
    pub(super) fn machine_reading(&mut self, pid: &str, job: &Job) -> Option<bool> {
        let Some(machine) = self.machines.get(pid) else {
            return Some(false);
        };
        if machine.local || bunko_proto::release_reads_every_page_format(&machine.host.version) {
            return Some(true);
        }
        let (version, label) = (machine.host.version.clone(), machine.label());
        let suffixes = match self.page_suffixes(&job.rel) {
            Suffixes::Known(suffixes) => suffixes,
            Suffixes::Unknown => return Some(true),
            Suffixes::Wait => return None,
        };
        let unread: Vec<&str> = suffixes
            .iter()
            .filter(|s| !bunko_proto::release_reads_page(&version, s))
            .map(String::as_str)
            .collect();
        if unread.is_empty() {
            return Some(true);
        }
        if self.unreadable_logged.insert((job.clone(), label.clone())) {
            let version = if version.is_empty() {
                "unknown"
            } else {
                &version
            };
            self.log(format!(
                "Not offering {} to {label}: its release ({version}) cannot read {} pages",
                job.file_name(),
                unread.join(", ")
            ));
        }
        Some(false)
    }

    /// The release machine `pid` runs: what it registered with; this server's own OCR
    /// runs the library's.
    pub fn release_of(&self, pid: &str) -> String {
        match self.machines.get(pid) {
            Some(m) if m.local && m.host.version.is_empty() => self.deps.version.clone(),
            Some(m) => m.host.version.clone(),
            None => String::new(),
        }
    }

    /// Whether machine `pid` may try `job` again, given its failure record: a failure of
    /// the volume itself only by a release that has not tried it (or any once the
    /// library's release changed); see `bunko_sched::failures::machine_may_retry`.
    pub(super) fn may_retry_on(&self, pid: &str, job: &Job) -> bool {
        let Some(row) = self.row(&job.gid) else {
            return true;
        };
        let key = self.failure_key_of(job, row);
        let Some(record) = self.failures.get(&key).and_then(Value::as_object) else {
            return true;
        };
        let mtime = self.owed.volumes.get(&*job.rel).map(|v| v.mtime);
        if bunko_sched::failures::replaced_since_failure(mtime, record) {
            return true;
        }
        bunko_sched::failures::machine_may_retry(
            Some(record),
            &self.release_of(pid),
            self.now(),
            self.settings.poll_interval,
            &self.deps.version,
        )
    }

    /// Whether machine `pid` may be given `job`: it may try it again after a failure,
    /// and its release reads the volume's pages ([`Self::machine_reads`]).
    pub fn machine_takes(&mut self, pid: &str, job: &Job) -> bool {
        self.may_retry_on(pid, job) && self.machine_reads(pid, job)
    }

    /// `_slot_refusal`: why this machine may not be offered the row.
    pub fn refusal(&self, pid: &str, row: &Generation) -> Option<String> {
        let machine = self.machines.get(pid)?;
        if machine.installing() {
            return Some("it is still installing".into());
        }
        let pools = self.machine_row_pools(&machine.name, row);
        let stage_device = pools
            .get("stage_device")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        catalog_can_run(&machine.catalog, row, &stage_device)
    }

    /// `_machine_formats(machine, row)`: what that machine's model device computes in,
    /// as it reported it; None when the machine is not here.
    pub fn machine_formats(
        &self,
        machine_name: &str,
        row: &Generation,
    ) -> Option<BTreeSet<String>> {
        let machine = self.machine_by_name(machine_name)?;
        supported_for(
            &machine.catalog,
            model_device(row),
            &row.precision,
            Some(&row.engine),
        )
        .map(|s| s.into_iter().collect())
    }

    /// The machine's profile entry for the row, its benchmark judged for the row's mode
    /// on that machine's device (a stale one reads as absent).
    pub fn machine_profile(&self, machine_name: &str, row: &Generation) -> Option<RowProfile> {
        let formats = self.machine_formats(machine_name, row);
        self.profiles.row_for(
            profile_key(machine_name),
            &row.id,
            Some(&row.output_affecting()),
            &row.precision,
            Formats::Known(formats.as_ref()),
        )
    }

    /// `_machine_pick`: this machine's benchmarked pick for a balanced/speed row.
    pub fn machine_pick(&self, machine_name: &str, row: &Generation) -> (Option<String>, String) {
        if !row.precision_applies() {
            return (None, String::new());
        }
        let bench = self
            .machine_profile(machine_name, row)
            .and_then(|p| p.bench);
        bunko_sched::precision::bench_pick(bench.as_ref(), &row.precision)
    }

    /// `precision_on(row, machines, unpicked)`: what EVERY mode comes to on every
    /// machine that may run the row (this server when it runs OCR of its own, each
    /// connected processor), for the admin panel. A balanced/speed mode with more than
    /// one candidate there also says where its pick stands (`bench`).
    pub fn precision_on(&self, row: &Generation) -> Map<String, Value> {
        use bunko_sched::precision as policy;
        let mut out = Map::new();
        if !row.precision_applies() {
            return out;
        }
        for machine in self.machines.values() {
            if machine.local && !self.settings.local_processing {
                continue;
            }
            if !machine.connected() {
                continue;
            }
            let name = if machine.local {
                LOCAL.to_string()
            } else {
                machine.name.clone()
            };
            let profile = self.machine_profile(&machine.name, row);
            // The placement the machine runs the row with: the same tables a session
            // there opens with.
            let placement: BTreeMap<String, String> = self
                .effective_pools(&machine.name, row, profile.as_ref())
                .get("stage_device")
                .and_then(Value::as_object)
                .map(|t| {
                    t.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let device = placement
                .get("engine")
                .map(String::as_str)
                .filter(|d| !d.is_empty())
                .unwrap_or("auto");
            let bench = profile.and_then(|p| p.bench);
            let key = (profile_key(&machine.name).to_string(), row.id.clone());
            let unpicked = if !self.settings.autobench {
                "off"
            } else if self.autobench.failed.contains_key(&key) {
                "failed"
            } else {
                "pending"
            };
            let mut modes = Map::new();
            for mode in policy::engine_modes(&row.engine) {
                // What the engines there resolve THIS mode on that device.
                let supported: Option<BTreeSet<String>> =
                    supported_for(&machine.catalog, device, mode, Some(&row.engine))
                        .map(|s| s.into_iter().collect());
                let (pick, why) = policy::bench_pick(bench.as_ref(), mode);
                let resolved = policy::resolve_mode(
                    &row.engine,
                    mode,
                    supported.as_ref(),
                    pick.as_deref(),
                    &why,
                );
                let mut entry = policy::resolution_entry(&resolved, bench.as_ref(), mode);
                if policy::needs_bench(mode, &resolved.usable) {
                    let done = pick.as_ref().is_some_and(|p| resolved.usable.contains(p));
                    entry.insert(
                        "bench".into(),
                        Value::String(if done { "done" } else { unpicked }.to_string()),
                    );
                }
                modes.insert(mode.to_string(), Value::Object(entry));
            }
            out.insert(name, Value::Object(modes));
        }
        out
    }

    /// The row as that machine runs it (its pools, the row's precision, and its
    /// benchmarked pick for a balanced/speed mode, which the runner there takes while
    /// its device still supports it).
    pub fn row_spec(&self, machine_name: &str, row: &Generation) -> RowSpec {
        let pools = self.machine_row_pools(machine_name, row);
        let table_u32 = |key: &str| -> BTreeMap<String, u32> {
            pools
                .get(key)
                .and_then(Value::as_object)
                .map(|t| {
                    t.iter()
                        .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n as u32)))
                        .collect()
                })
                .unwrap_or_default()
        };
        let stage_device: BTreeMap<String, String> = pools
            .get("stage_device")
            .and_then(Value::as_object)
            .map(|t| {
                t.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let pick = self.machine_pick(machine_name, row);
        RowSpec {
            id: row.id.clone(),
            name: row.name.clone(),
            engine: row.engine.clone(),
            detector: row.detector.clone(),
            patch_budget: row.patch_budget,
            precision: row.precision.clone(),
            pools: PoolsSpec {
                stage_workers: table_u32("stage_workers"),
                queue_capacity: table_u32("queue_capacity"),
                stage_device,
            },
            precision_pick: pick.0,
            precision_why: pick.1,
            primary: row.primary,
        }
    }

    /// The device the row's model runs on, on that machine.
    pub fn engine_device(&self, pid: &str, row: &Generation) -> String {
        let Some(machine) = self.machines.get(pid) else {
            return "cpu".into();
        };
        let pools = self.machine_row_pools(&machine.name, row);
        let asked = pools
            .get("stage_device")
            .and_then(|t| t.get("engine"))
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        resolve_device(&asked, machine.has_gpu())
    }

    pub fn breaker_open(&self, pid: &str) -> bool {
        let now = self.now();
        self.breakers.get(pid).is_some_and(|b| b.is_open(now))
    }

    pub fn held(&self, machine_name: &str) -> bool {
        self.update_drain
            || self.storage_hold().is_some()
            || self.holds.get(machine_name).copied().unwrap_or(0) > 0
    }

    /// Why a remote library store takes no new claims now (spec §3.5, §9.1
    /// `held.reason`): `storage-offline`, `storage-auth`, `storage-full`,
    /// `storage-transfer-quota` or `storage-lease`; and while it is reachable,
    /// `storage-outbox-full` (its outbox over `outbox_hold_mb`), `storage-disk-low`
    /// (its disk under the free-space floor), `storage-not-writable` (the library did
    /// not take this Bunko's marker) or `storage-offline` (its markers could not be read).
    /// On a local library only `storage-disk-low`: no result can be saved while the disk
    /// of the storage folder is full.
    pub fn storage_hold(&self) -> Option<&'static str> {
        use bunko_store::{Blocked, Health};
        if self.disk_full.load(std::sync::atomic::Ordering::SeqCst) {
            return Some("storage-disk-low");
        }
        let store = bunko_store::store_for(&self.library())?;
        if !store.caps().remote {
            return None;
        }
        match store.health() {
            Health::Online | Health::Syncing { .. } | Health::Suspect => store.claims_held(),
            Health::Degraded { .. } | Health::Offline => Some("storage-offline"),
            Health::NeedsReauth => Some("storage-auth"),
            Health::Blocked(Blocked::StorageFull) => Some("storage-full"),
            Health::Blocked(_) => Some("storage-transfer-quota"),
            Health::LeaseHeld { .. } => Some("storage-lease"),
        }
    }

    /// Does `job`'s result replace a file the library has, in place: an upgrade's swap,
    /// or a generation layer written again over its own outdated file (critique C10)?
    /// That is a Sync write; a new file is a Deferred one.
    pub fn replaces_in_place(&self, job: &Job) -> bool {
        job.upgrade
            || self
                .owed
                .volumes
                .get(&*job.rel)
                .is_some_and(|v| v.outdated.iter().any(|g| **g == *job.gid))
    }

    /// Why the jobs that replace a file in place ([`Self::replaces_in_place`]: upgrades,
    /// and outdated layers written again) wait while the rest of the queue runs, or
    /// None: on a cloud library this Bunko is still claiming (its first sync, or the
    /// claim's marker write, spec §9.2). Such a replace is a Sync write checked against
    /// the cloud's current version, which only the Bunko holding the library may make;
    /// a new OCR file is a Deferred write that waits in the outbox, so other jobs run.
    pub fn upgrade_hold(&self) -> Option<String> {
        let store = bunko_store::store_for(&self.library())?;
        if !store.caps().remote || !store.claiming() {
            return None;
        }
        Some(format!("{UPGRADES_WAIT}; it is still claiming it"))
    }

    /// Hold (or release) every machine for an update: no new claims and no new
    /// benchmarks; the claims in flight finish and upload.
    pub fn set_update_drain(&mut self, on: bool) {
        if self.update_drain == on {
            return;
        }
        self.update_drain = on;
        self.log(if on {
            "OCR holds new work: an update installs once the volumes in flight finish"
        } else {
            "OCR takes new work again (the update is not happening now)"
        });
        self.bump();
        self.bump_page();
        if !on {
            for lane in &mut self.lanes {
                lane.idle_at = None;
            }
            self.maybe_start_scan();
            self.bench_after_update_drain();
        }
    }

    /// What a restart would break now: claims in flight (with their machines) and
    /// uploaded results waiting for their `volume_done`. None: nothing.
    pub fn in_flight(&self) -> Option<String> {
        let mut machines: Vec<String> = self
            .claims
            .values()
            .map(|c| {
                if c.machine == crate::ocr::types::LOCAL {
                    "this server".to_string()
                } else {
                    c.machine.clone()
                }
            })
            .collect();
        machines.sort();
        machines.dedup();
        let mut parts = Vec::new();
        if !self.claims.is_empty() {
            parts.push(format!(
                "{} OCR volume(s) in flight ({})",
                self.claims.len(),
                machines.join(", ")
            ));
        }
        if !self.results.is_empty() {
            parts.push(format!(
                "{} OCR result(s) being received",
                self.results.len()
            ));
        }
        // Only a benchmark a machine is running: one still waiting for its turn is
        // held by the update's drain itself, and would otherwise hold the drain forever.
        if self.bench_dispatched() {
            parts.push("a benchmark".to_string());
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    /// `_backed_off_rows`: rows whose runner would not start here lately.
    pub fn backed_off_rows(&mut self, pid: &str, rows: &[String]) -> HashSet<String> {
        let Some(name) = self.machines.get(pid).map(|m| m.name.clone()) else {
            return HashSet::new();
        };
        let now = self.now();
        let mut out = HashSet::new();
        for gid in rows {
            let key = (gid.clone(), name.clone());
            let Some(backoff) = self.start_backoff.get(&key).cloned() else {
                continue;
            };
            let Some(row) = self.row(gid).cloned() else {
                continue;
            };
            let signature = self.start_signature(pid, &row);
            match backoff_state(&backoff, &signature, now) {
                BackoffState::Void => {
                    self.start_backoff.remove(&key);
                }
                BackoffState::Waiting => {
                    out.insert(gid.clone());
                }
                BackoffState::Expired => {}
            }
        }
        out
    }

    /// The row as that machine would run it, hashed with the machine: a change of
    /// either retries a backed-off start at once.
    pub fn start_signature(&self, pid: &str, row: &Generation) -> String {
        use sha2::Digest;
        let name = self
            .machines
            .get(pid)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| LOCAL.into());
        let spec = serde_json::to_string(&self.row_spec(&name, row)).unwrap_or_default();
        let digest = hex::encode(sha2::Sha256::digest(format!("{spec}\0{pid}").as_bytes()));
        digest[..16].to_string()
    }

    /// `autobench_kind`: which benchmark the (row, machine) pair needs before it runs
    /// there. `"full"`: no benchmark or pools in the profile for the row's current
    /// recipe, or a stale benchmark (widths, and the precision trials of a
    /// balanced/speed mode). A pair whose last automatic benchmark failed waits out its
    /// backoff ([`super::AutobenchRetry`]) first.
    /// `"precision"`: hand-set pools switch width tuning off but not the pick — a
    /// balanced/speed row with more than one candidate here and no current pick gets a
    /// precision-only benchmark at the machine's pools. None: nothing to measure.
    pub fn autobench_kind(&self, pid: &str, row: &Generation) -> Option<&'static str> {
        if !self.settings.autobench {
            return None;
        }
        let machine = self.machines.get(pid)?;
        if machine.local && !self.settings.local_processing {
            return None;
        }
        let key = (profile_key(&machine.name).to_string(), row.id.clone());
        if self
            .autobench
            .failed
            .get(&key)
            .is_some_and(|r| self.mono() < r.not_before)
        {
            return None;
        }
        let supported = self.machine_formats(&machine.name, row);
        let profile = self.profiles.row_for(
            profile_key(&machine.name),
            &row.id,
            Some(&row.output_affecting()),
            &row.precision,
            Formats::Known(supported.as_ref()),
        );
        let hand_set = machine.local && !row.pools.is_empty();
        // An entry with only run statistics (volumes it finished while its benchmark
        // was failing) is no benchmark: the full one is still owed.
        // Automatic settings that can no longer be relied on are owed again
        // ([`super::search_again`]): other lanes, older evidence, or a refresh asked.
        let full = !hand_set
            && profile.as_ref().is_none_or(|p| {
                // A marked pair whose search asked again could only answer unverified
                // for this processor version: no full search, whatever the summary
                // says ([`super::search_again`]).
                if p.autobench && self.answered_unverified(&machine.name, p) {
                    return false;
                }
                p.stale_bench
                    || (p.bench.is_none() && p.pools.is_empty())
                    || self.search_again_reason(&machine.name, row, p).is_some()
            });
        if full {
            return Some("full");
        }
        precision_pick_needed(row, profile.as_ref(), supported.as_ref()).then_some("precision")
    }

    /// The benchmark of row `gid` on the machine named `machine` is asked for or runs.
    pub fn autobench_asked(&self, machine: &str, gid: &str) -> bool {
        let key = (profile_key(machine).to_string(), gid.to_string());
        self.autobench.inflight.contains(&key)
            || (self.autobench.asked.contains(&key) && !self.asked_for_other(machine, &key))
    }

    /// A completed ask of the pair was for the machine as it was then: it has other
    /// lanes or another processor version now.
    fn asked_for_other(&self, machine: &str, key: &(String, String)) -> bool {
        self.autobench
            .asked_for
            .get(key)
            .is_some_and(|(lanes, version)| {
                *lanes != self.machine_lanes(machine) || *version != self.processor_version(machine)
            })
    }

    pub fn want_autobench(&mut self, pid: &str, row: &Generation) {
        let Some(name) = self.machines.get(pid).map(|m| m.name.clone()) else {
            return;
        };
        let key = (profile_key(&name).to_string(), row.id.clone());
        if self.autobench_asked(&name, &row.id) {
            return;
        }
        let asked_for = (self.machine_lanes(&name), self.processor_version(&name));
        self.autobench.asked_for.insert(key.clone(), asked_for);
        self.autobench.asked.insert(key.clone());
        self.autobench.inflight.insert(key.clone());
        self.autobench.wanted.push(key);
    }

    /// The machine's saved benchmark of a row (its rate/startup prior), for the row's
    /// current recipe and mode.
    pub fn machine_bench(&self, gid: &str, machine: &str) -> Option<MachineBench> {
        let row = self.settings.rows.iter().find(|r| r.id == gid)?;
        let profile = self.machine_profile(machine, row)?;
        Some(MachineBench {
            pages_per_second: profile.bench_pages_per_second(),
            startup_seconds: profile.bench_startup_seconds(),
        })
    }

    pub fn pricing(&self) -> LanePricing<'_, impl Fn(&str, &str) -> Option<MachineBench> + '_> {
        LanePricing::new(&self.rates, move |g: &str, m: &str| {
            self.machine_bench(g, m)
        })
    }

    // --- the claim ----------------------------------------------------------------------

    /// `claim_for_session(slot, generation_id)` / `claim_next(slot)`: `(job, preempt)`.
    pub fn claim(&mut self, lane_id: u64, gid: Option<&str>) -> (Option<Job>, bool) {
        let Some(lane) = self.lanes.iter().find(|l| l.id == lane_id).cloned() else {
            return (None, false);
        };
        let Some((mname, local)) = self
            .machines
            .get(&lane.pid)
            .map(|m| (m.name.clone(), m.local))
        else {
            return (None, false);
        };
        let pid = lane.pid.clone();
        // Phase A. This server's own OCR turned off takes nothing (turning it off drops
        // its lanes; this holds whatever path the setting took).
        if self.stopping
            || (local && !self.settings.local_processing)
            || self.held(&mname)
            || self.breaker_open(&pid)
            || self.machine_paused(&pid)
        {
            return (None, false);
        }
        let unavailable: HashSet<Job> = self
            .claims
            .keys()
            .cloned()
            .chain(self.attempted.iter().cloned())
            .collect();
        // Phase B. Upgrade jobs (and outdated layers written again) wait while this
        // Bunko is still claiming a cloud library: their replace needs the lease. The
        // rest of the queue runs.
        let mut proposed = self.candidates(&unavailable, true);
        if self.upgrade_hold().is_some() {
            proposed.retain(|j| !self.replaces_in_place(j));
        }
        // By volume: the jobs of volumes this lane started come first and are never left
        // to another lane; of the rest, only the jobs open to it.
        let by_volume = self.settings.by_volume;
        let (mine, proposed) = if by_volume {
            self.volume_turns(&lane, proposed)
        } else {
            (Vec::new(), proposed)
        };
        let mut offered: HashMap<String, bool> = HashMap::new();
        let mut walked_rows: Vec<String> = Vec::new();
        for job in mine.iter().chain(&proposed) {
            if !offered.contains_key(&*job.gid) {
                walked_rows.push(job.gid.to_string());
                let ok = self
                    .row(&job.gid)
                    .is_some_and(|r| self.refusal(&pid, r).is_none());
                offered.insert(job.gid.to_string(), ok);
            }
        }
        let mut unmeasured: HashSet<String> = HashSet::new();
        for g in &walked_rows {
            if offered.get(g) == Some(&true)
                && let Some(row) = self.row(g)
                && self.autobench_kind(&pid, row).is_some()
                // Its quick estimate ended: it runs with the settings it has while the
                // full search is owed ([`super::quick`]).
                && !self.quick_lets_run(&pid, row)
            {
                unmeasured.insert(g.clone());
            }
        }
        let backed_off = self.backed_off_rows(&pid, &walked_rows);
        // By volume a warm session elsewhere runs its own volume next, not this row's
        // last volume.
        let left_to_warm = if gid.is_none() && !by_volume {
            self.rows_left_to_warm(&lane, &proposed)
        } else {
            HashSet::new()
        };
        let eft = self.eft_left(&lane, &proposed);
        // Phase C.
        // A session on row i (rank 2i) drains for any job ranked before it that this
        // machine would take: an earlier row's missing files or upgrades. Its own row's
        // upgrades rank after it and never do. By volume a session drains when the
        // lane's next job is another row's (the walk below).
        let rank = self.order_rank();
        let mut preempt = false;
        if let Some(g) = gid
            && !by_volume
        {
            let mine = rank.get(g).copied().unwrap_or(rank.len());
            // The earlier jobs this machine would be given: ranked before this row, on
            // a row not stopped, backed off or waiting for a measurement there, one it
            // runs, not left to a faster lane and not one it gave back.
            let earlier: Vec<Job> = proposed
                .iter()
                .filter(|j| {
                    rank.get(&self.job_key(j).generation_id)
                        .copied()
                        .unwrap_or(rank.len())
                        < mine
                        && !self.stopped.contains(&(j.gid.to_string(), mname.clone()))
                        && !backed_off.contains(&*j.gid)
                        && !unmeasured.contains(&*j.gid)
                        && offered.get(&*j.gid) == Some(&true)
                        && !eft.skip.contains(j)
                        && !self.returned_by.get(j).is_some_and(|by| by.contains(&pid))
                })
                .cloned()
                .collect();
            // The session takes no more of its own row and drains, for one of those
            // same jobs that the machine may try and is known to read. One it may not
            // retry, cannot read or whose pages are not known yet drains nothing (else
            // each reopening would drain again): the session runs on, and a later claim
            // drains once the job is known to be readable.
            if self.earlier_ready(&pid, &earlier) {
                return (None, true);
            }
        }
        let mut ordered = proposed.clone();
        if gid.is_none() {
            let busy: HashSet<String> = self
                .sessions
                .values()
                .filter(|s| s.pid == pid && s.lane != lane_id && !s.closing)
                .map(|s| self.engine_device(&pid, &s.row))
                .collect();
            if !busy.is_empty() {
                let (free, taken): (Vec<Job>, Vec<Job>) = ordered.into_iter().partition(|j| {
                    self.row(&j.gid)
                        .is_none_or(|r| !busy.contains(&self.engine_device(&pid, r)))
                });
                ordered = free.into_iter().chain(taken).collect();
            }
        }
        if let Some(best) = &eft.mine {
            if gid.is_some_and(|g| *best.gid != *g) {
                ordered.clear();
                // By volume the session makes way for the lane's best next job.
                preempt |= by_volume && mine.is_empty();
            } else if let Some(pos) = ordered.iter().position(|j| j == best) {
                let j = ordered.remove(pos);
                ordered.insert(0, j);
            }
        }
        let library = self.library();
        let mut taken: Option<(Job, Generation)> = None;
        let walk = mine
            .into_iter()
            .map(|j| (j, true))
            .chain(ordered.into_iter().map(|j| (j, false)));
        for (job, owned) in walk {
            if !by_volume && gid.is_some_and(|g| *job.gid != *g) {
                continue;
            }
            if self.stopped.contains(&(job.gid.to_string(), mname.clone()))
                || backed_off.contains(&*job.gid)
                || (!owned && left_to_warm.contains(&*job.gid))
            {
                continue;
            }
            if (!owned && eft.skip.contains(&job))
                || self.claims.contains_key(&job)
                || self.attempted.contains(&job)
            {
                continue;
            }
            if self
                .returned_by
                .get(&job)
                .is_some_and(|by| by.contains(&pid))
            {
                continue;
            }
            let Some(row) = self.row(&job.gid).cloned() else {
                continue;
            };
            if offered.get(&*job.gid) != Some(&true) {
                continue;
            }
            // A row this machine has not measured takes nothing here until its benchmark
            // lands, so once that benchmark is asked for, the row's other volumes are
            // passed over unread. Each look at a volume lists its folder several times (a
            // provider index read on a cloud library), and a large queue holds thousands.
            if unmeasured.contains(&*job.gid) && self.autobench_asked(&mname, &job.gid) {
                continue;
            }
            let probe = self.upgrade_probe();
            let probe = probe
                .as_deref()
                .map(|u| u as &dyn crate::ocr::owed::UpgradeProbe);
            if !crate::ocr::owed::still_owed_with(&library, &job.rel, &row, job.upgrade, probe) {
                self.forget_candidate(&job);
                continue;
            }
            if !self.may_retry_on(&pid, &job) {
                continue;
            }
            match self.machine_reading(&pid, &job) {
                Some(true) => {}
                Some(false) => continue,
                // Its pages are being read: a lane running the volume waits for them
                // rather than start another volume.
                None if owned => break,
                None => continue,
            }
            if unmeasured.contains(&*job.gid) {
                self.want_autobench(&pid, &row);
                if owned {
                    // The volume's next job waits for the benchmark, on this lane.
                    preempt |= gid.is_some_and(|g| *job.gid != *g);
                    break;
                }
                continue;
            }
            if by_volume && gid.is_some_and(|g| *job.gid != *g) {
                // The lane's next job is another row's: this session ends, and the lane
                // opens one for it.
                preempt = true;
                break;
            }
            taken = Some((job, row));
            break;
        }
        match taken {
            Some((job, row)) => {
                self.take(&lane, &mname, &job, row);
                (Some(job), preempt)
            }
            None => {
                let waiting = proposed.iter().any(|j| eft.skip.contains(j));
                if let Some(l) = self.lanes.iter_mut().find(|l| l.id == lane_id) {
                    l.waiting_for_faster = waiting;
                }
                (None, preempt)
            }
        }
    }

    /// Whether machine `pid` could start one of `jobs` now: it may try it again, its
    /// release is known to read its pages, and the job is still owed (the claim's own
    /// last check: one done meanwhile is forgotten and drains nothing).
    fn earlier_ready(&mut self, pid: &str, jobs: &[Job]) -> bool {
        let library = self.library();
        for job in jobs {
            if !self.may_retry_on(pid, job) || self.machine_reading(pid, job) != Some(true) {
                continue;
            }
            let Some(row) = self.row(&job.gid).cloned() else {
                continue;
            };
            let probe = self.upgrade_probe();
            let probe = probe
                .as_deref()
                .map(|u| u as &dyn crate::ocr::owed::UpgradeProbe);
            if crate::ocr::owed::still_owed_with(&library, &job.rel, &row, job.upgrade, probe) {
                return true;
            }
            self.forget_candidate(job);
        }
        false
    }

    fn take(&mut self, lane: &Lane, machine: &str, job: &Job, row: Generation) {
        let stamp = stamp_of(&job.path(&self.library()));
        self.attempted.insert(job.clone());
        self.eft_deadlines.forget(job);
        if let Some(l) = self.lanes.iter_mut().find(|l| l.id == lane.id) {
            l.waiting_for_faster = false;
        }
        // By volume a series' turn is taken when one of its volumes starts.
        if !self.settings.by_volume || !self.volumes_started.contains(&*job.rel) {
            let key = self.job_key(job);
            self.last_served.insert(key.generation_id, key.series);
        }
        if self.settings.by_volume {
            self.own_volume(lane, job);
        }
        self.claims.insert(
            job.clone(),
            Claimed {
                lane: lane.id,
                pid: lane.pid.clone(),
                machine: machine.to_string(),
                sid: None,
                claim: None,
                stamp,
                settling: false,
                row,
                spool: None,
            },
        );
        self.bump();
    }

    // --- earliest finish ---------------------------------------------------------------------

    /// The in-flight volumes of a lane, priced as `_eft_lanes` prices them.
    fn lane_cards(&self, lane_id: u64) -> Vec<InflightCard> {
        self.claims
            .iter()
            .filter(|(_, c)| c.lane == lane_id)
            .map(|(job, _)| {
                let card = self.cards.get(job);
                let get_i = |k: &str| card.and_then(|c| c.get(k)).and_then(Value::as_i64);
                InflightCard {
                    generation_id: job.gid.to_string(),
                    eta_seconds: card
                        .and_then(|c| c.get("eta_seconds"))
                        .and_then(Value::as_f64),
                    total_pages: get_i("total_pages")
                        .filter(|t| *t > 0)
                        .or_else(|| self.known_pages(&job.rel)),
                    done_pages: get_i("done_pages"),
                }
            })
            .collect()
    }

    /// `_eft_lanes`: every active lane, or None (plain first-come).
    fn eft_lanes(&self, asker: &Lane, walked: &[String]) -> Option<Vec<EftLane<u64>>> {
        if self.lanes.len() < 2 || !self.lanes.iter().any(|l| l.id == asker.id) {
            return None;
        }
        let pricing = self.pricing();
        let mut out = Vec::new();
        for lane in &self.lanes {
            let Some(machine) = self.machines.get(&lane.pid) else {
                continue;
            };
            if self.held(&machine.name)
                || (!machine.local && self.breaker_open(&lane.pid))
                || (machine.local && !self.settings.local_processing)
            {
                continue;
            }
            // By volume a lane with a volume to finish runs that next, not this work.
            if lane.id != asker.id && self.lane_runs_a_volume(lane.id) {
                continue;
            }
            let cards = self.lane_cards(lane.id);
            let name = machine.name.clone();
            let free_in = lane_free_in(&cards, |g| pricing.rate_for(g, Some(&name), 0, 0.0))?;
            let warm = lane
                .session
                .as_ref()
                .and_then(|sid| self.sessions.get(sid))
                .filter(|s| !s.closing)
                .map(|s| s.row.id.clone());
            let now = self.now();
            let rows: HashSet<String> = walked
                .iter()
                .filter(|g| {
                    let Some(row) = self.row(g) else { return false };
                    !self.stopped.contains(&((*g).clone(), name.clone()))
                        && !self
                            .start_backoff
                            .get(&((*g).clone(), name.clone()))
                            .is_some_and(|b| now < b.until)
                        && self.refusal(&lane.pid, row).is_none()
                        && self.autobench_kind(&lane.pid, row).is_none()
                })
                .cloned()
                .collect();
            out.push(EftLane {
                key: lane.id,
                machine: name,
                free_in,
                warm,
                rows,
            });
        }
        Some(out)
    }

    /// `_eft_left`: the walk's decision for the asking lane, with deadlines applied.
    pub fn eft_left(&mut self, lane: &Lane, proposed: &[Job]) -> EftOutcome {
        let mut walked: Vec<String> = Vec::new();
        for j in proposed {
            if !walked.iter().any(|g| **g == *j.gid) {
                walked.push(j.gid.to_string());
            }
        }
        let Some(lanes) = self.eft_lanes(lane, &walked) else {
            return EftOutcome::default();
        };
        let jobs: Vec<(Job, String, Option<i64>)> = proposed
            .iter()
            .take(bunko_sched::eft::EFT_LOOKAHEAD)
            .map(|j| (j.clone(), j.gid.to_string(), self.known_pages(&j.rel)))
            .collect();
        // A lane whose release cannot read a volume is no candidate for it, or the lane
        // that can would step aside for one that never takes it.
        let lane_pids: Vec<(u64, String)> = lanes
            .iter()
            .filter_map(|l| {
                self.lanes
                    .iter()
                    .find(|x| x.id == l.key)
                    .map(|x| (l.key, x.pid.clone()))
            })
            .collect();
        let mut cannot: HashSet<(Job, u64)> = HashSet::new();
        for (job, _, _) in &jobs {
            for (key, pid) in &lane_pids {
                if !self.machine_takes(pid, job) {
                    cannot.insert((job.clone(), *key));
                }
            }
        }
        let decision = {
            let pricing = self.pricing();
            earliest_finish_claim_where(
                &jobs,
                &lanes,
                &lane.id,
                |g, m| pricing.rate_for(g, Some(m), 0, 0.0),
                |g, m| pricing.startup_for(g, Some(m)).seconds,
                EftParams::default(),
                |job, key| !cannot.contains(&(job.clone(), *key)),
            )
        };
        let Some(decision) = decision else {
            return EftOutcome::default();
        };
        if decision.left.is_empty() {
            return EftOutcome {
                mine: decision.mine,
                ..EftOutcome::default()
            };
        }
        let proposed_set: HashSet<Job> = proposed.iter().cloned().collect();
        let now = self.now();
        let outcome = self.eft_deadlines.apply(&proposed_set, &decision.left, now);
        if outcome.fresh {
            // A volume was just left to another lane: wake the idle ones.
            for l in &mut self.lanes {
                l.idle_at = None;
            }
        }
        let my_machine = self
            .machines
            .get(&lane.pid)
            .map(|m| m.label())
            .unwrap_or_default();
        for left in &outcome.kept {
            let to = self
                .lanes
                .iter()
                .find(|l| l.id == left.to)
                .and_then(|l| self.machines.get(&l.pid))
                .map(|m| m.label())
                .unwrap_or_default();
            if self.left_logged.insert((left.job.clone(), to.clone())) {
                let row = self
                    .row(&left.job.gid)
                    .map(|r| r.name.clone())
                    .unwrap_or_default();
                self.log(format!(
                    "Leaving {} ({row}) to {to}: done there in ~{}s; {my_machine} would take ~{}s",
                    left.job.file_name(),
                    left.there.round(),
                    left.here.round()
                ));
            }
        }
        EftOutcome {
            mine: decision.mine,
            skip: outcome.skip,
        }
    }

    /// `_rows_left_to_warm`: a row with ONE volume left, read sooner by a warm session
    /// elsewhere than by opening one here.
    fn rows_left_to_warm(&mut self, lane: &Lane, proposed: &[Job]) -> HashSet<String> {
        let Some(my_name) = self.machines.get(&lane.pid).map(|m| m.name.clone()) else {
            return HashSet::new();
        };
        // Rows with an open, live session on ANOTHER machine that may work.
        let mut warm_on: HashMap<String, Vec<String>> = HashMap::new();
        for s in self.sessions.values() {
            if s.closing || s.pid == lane.pid {
                continue;
            }
            let Some(m) = self.machines.get(&s.pid) else {
                continue;
            };
            if self.held(&m.name) || self.breaker_open(&s.pid) {
                continue;
            }
            let list = warm_on.entry(s.row.id.clone()).or_default();
            if !list.contains(&s.pid) {
                list.push(s.pid.clone());
            }
        }
        if warm_on.is_empty() {
            return HashSet::new();
        }
        let warm_rows: HashSet<String> = warm_on.keys().cloned().collect();
        let unavailable: HashSet<Job> = self
            .claims
            .keys()
            .cloned()
            .chain(self.attempted.iter().cloned())
            .collect();
        let pairs: Vec<(Job, String)> = proposed
            .iter()
            .map(|j| (j.clone(), j.gid.to_string()))
            .collect();
        let singles = single_volume_rows(&pairs, &warm_rows, &unavailable);
        let mut out = HashSet::new();
        for (gid, job) in singles {
            // Only a warm session whose release reads the volume may keep it.
            let readers: Vec<String> = warm_on[&gid]
                .iter()
                .filter(|pid| self.machine_takes(pid, &job))
                .cloned()
                .collect();
            if readers.is_empty() {
                continue;
            }
            let pages = self.deps.facts.page_count(&job.path(&self.library()));
            let leave = {
                let pricing = self.pricing();
                let mine_rate = pricing.rate_for(&gid, Some(&my_name), 0, 0.0);
                let mine_startup = pricing.startup_for(&gid, Some(&my_name)).seconds;
                let warm: Vec<WarmMachine> = readers
                    .iter()
                    .filter_map(|pid| self.machines.get(pid))
                    .map(|m| {
                        let ahead: Vec<InflightCard> = self
                            .claims
                            .iter()
                            .filter(|(j, c)| c.pid == m.pid && *j.gid == *gid)
                            .map(|(j, _)| {
                                let card = self.cards.get(j);
                                InflightCard {
                                    generation_id: gid.clone(),
                                    eta_seconds: card
                                        .and_then(|c| c.get("eta_seconds"))
                                        .and_then(Value::as_f64),
                                    total_pages: card
                                        .and_then(|c| c.get("total_pages"))
                                        .and_then(Value::as_i64),
                                    done_pages: card
                                        .and_then(|c| c.get("done_pages"))
                                        .and_then(Value::as_i64),
                                }
                            })
                            .collect();
                        WarmMachine {
                            machine: m.name.clone(),
                            rate: pricing.rate_for(&gid, Some(&m.name), 0, 0.0),
                            ahead,
                        }
                    })
                    .collect();
                warm_session_wins(pages, mine_rate.as_ref(), mine_startup, &warm)
            };
            if let Some(leave) = leave {
                if self
                    .left_logged
                    .insert((job.clone(), leave.machine.clone()))
                {
                    let row = self.row(&gid).map(|r| r.name.clone()).unwrap_or_default();
                    self.log(format!(
                        "Leaving {} ({row}) to {}: its warm session reads it in ~{}s; opening one on {my_name} would take ~{}s",
                        job.file_name(),
                        leave.machine,
                        leave.theirs.round(),
                        leave.mine.round()
                    ));
                }
                out.insert(gid);
            }
        }
        out
    }
}

#[cfg(test)]
mod supported_for_tests {
    use super::supported_for;
    use bunko_proto::{Catalog, Device};
    use std::collections::{BTreeMap, HashSet};

    fn dev(id: &str, provider: &str, formats: &[&str], only: &[(&str, &[&str])]) -> Device {
        Device {
            id: id.into(),
            label: id.into(),
            formats: formats.iter().map(|f| f.to_string()).collect(),
            format_engines: only
                .iter()
                .map(|(f, e)| (f.to_string(), e.iter().map(|x| x.to_string()).collect()))
                .collect::<BTreeMap<_, _>>(),
            provider: Some(provider.into()),
            arch: Some(if id == "cpu" { "x86_64" } else { "gfx1201" }.into()),
        }
    }

    fn set(f: &[&str]) -> HashSet<String> {
        f.iter().map(|x| x.to_string()).collect()
    }

    /// `auto` matches the engines' placement (`runtime::place_runnable`): the first GPU
    /// when it runs the row's engine in some format, else the CPU. A GPU whose formats
    /// serve other engines only is the CPU for this one.
    #[test]
    fn auto_is_the_first_gpu_that_runs_the_engine_else_the_cpu() {
        // A gfx with hayai-nova's packages and no nar-small one: fp32 is hayai's and paddle's.
        let hayai_only = Catalog {
            devices: vec![
                dev("cpu", "cpu", &["fp32"], &[]),
                dev(
                    "gpu:0",
                    "rocm",
                    &["fp32", "fp16"],
                    &[
                        ("fp32", &["hayai-nova", "paddle-manga"]),
                        ("fp16", &["hayai-nova", "paddle-manga"]),
                    ],
                ),
            ],
            ..Default::default()
        };
        let auto = |c: &Catalog, e: &str| supported_for(c, "auto", "auto-accuracy", Some(e));
        assert_eq!(
            auto(&hayai_only, "hayai-nova"),
            Some(set(&["fp32", "fp16"]))
        );
        assert_eq!(auto(&hayai_only, "nar-small"), Some(set(&["fp32"])));
        assert_eq!(
            supported_for(&hayai_only, "", "auto-accuracy", Some("nar-small")),
            Some(set(&["fp32"]))
        );
        // A gfx with only nar-small's package, on a host whose CPU has hayai-nova's bf16
        // package: a hayai row reads on the CPU, so a forced bf16 is the CPU's to run.
        let nar_only = Catalog {
            devices: vec![
                dev("cpu", "cpu", &["fp32", "bf16"], &[]),
                dev("gpu:0", "rocm", &["fp32"], &[("fp32", &["nar-small"])]),
            ],
            ..Default::default()
        };
        assert_eq!(auto(&nar_only, "nar-small"), Some(set(&["fp32"])));
        assert_eq!(
            supported_for(&nar_only, "auto", "bf16", Some("hayai-nova")),
            Some(set(&["fp32", "bf16"]))
        );
        // The engines place `auto` on the first GPU only: a later GPU that could run the
        // engine is not where the row goes.
        let second = Catalog {
            devices: vec![
                dev("cpu", "cpu", &["fp32"], &[]),
                dev("gpu:0", "rocm", &[], &[]),
                dev("gpu:1", "rocm", &["fp32", "fp16"], &[]),
            ],
            ..Default::default()
        };
        assert_eq!(auto(&second, "hayai-nova"), Some(set(&["fp32"])));
    }
}
