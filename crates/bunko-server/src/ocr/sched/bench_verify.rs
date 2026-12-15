//! A finished benchmark, checked before anything of it is kept (spec B1). The library
//! never takes a processor's word that its search finished: from the request it sent
//! and the machine's catalog it derives what a complete search of that row had to
//! measure (the formats, the two sides of each placement, the width search), and it
//! accepts the result only when the trials it recorded prove each of them, on full
//! windows. The winner's settings and every format's rate are tied to those trials; a
//! width counts as searched only where two trials on the same placement and format
//! differ in that width alone.
//!
//! [`verify`] is the one place this is decided. A result that is not proven is shown
//! for what it is (incomplete, or unverified) and never stored, applied or used to
//! answer "benchmark before it runs there".

use std::collections::{BTreeMap, BTreeSet};

use bunko_core::generations::Generation;
use bunko_proto::Device;
use bunko_sched::bench::{evidence, phases};
use bunko_sched::precision as policy;
use serde_json::{Map, Value};

/// The rules a result kept by this library was checked against. A result checked by
/// another (an earlier release's) is shown and never applied.
pub const VERIFIED_BY: u64 = 1;

/// The most trials a result may rest on. A full search makes its width trials
/// (`BENCH_MAX_TRIALS`) plus a few format and placement trials, far fewer than this.
/// The server holds one more than this, so a flood is seen and refused. The checks
/// compare trials pairwise, so they are bounded before they start.
pub const TRIAL_LIMIT: usize = 64;

/// The most stage keys a result may name: a road has a handful.
pub const STAGE_KEY_LIMIT: usize = 16;

/// Two rates (or windows) are the same number when they differ by less than this: both
/// sides read the same four-decimal (three for windows) figure off the same trial.
const SAME: f64 = 1e-9;

/// What the library asked for: the row it sent, whether only its precision was
/// measured, the machine's catalog when the result came, and the window every trial a
/// decision rests on must span.
pub struct Asked<'a> {
    pub row: &'a Generation,
    pub precision_only: bool,
    pub devices: &'a [Device],
    pub min_window: f64,
}

/// What the processor said: its `bench_ready`, the trials it reported one by one, and
/// its `bench_done`.
pub struct Heard<'a> {
    pub ready: Option<&'a Map<String, Value>>,
    pub trials: &'a [Map<String, Value>],
    pub done: &'a Map<String, Value>,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Proven complete.
    Complete(Verified),
    /// The processor says its search stopped short (its reason).
    Incomplete(String),
    /// Not proven: an older processor that says nothing of its coverage, or evidence
    /// that does not hold up (why).
    Unverified(String),
}

/// A proven result: what a stored or applied table may be built from.
#[derive(Debug, PartialEq)]
pub struct Verified {
    /// The winning trial, as recorded.
    pub winner: Map<String, Value>,
    /// The pools a width trial compared (only those may change, or reset to auto).
    pub searched: BTreeSet<String>,
    /// The stages a placement phase moved, and where to.
    pub moved: BTreeMap<String, String>,
    /// The precision the search settled on (rows with a precision only).
    pub precision: Option<String>,
}

/// `verify(asked, heard)`: the verdict on a finished benchmark.
pub fn verify(asked: &Asked<'_>, heard: &Heard<'_>) -> Verdict {
    let done = heard.done;
    if done.get("evidence").and_then(Value::as_u64).unwrap_or(0) < 1 {
        return Verdict::Unverified(
            "the processor does not say what its search covered (an older version): the numbers are shown, nothing is kept"
                .into(),
        );
    }
    match done.get("outcome").and_then(Value::as_str) {
        Some(evidence::COMPLETE) => {}
        Some(evidence::INCOMPLETE) => {
            return Verdict::Incomplete(
                done.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or(evidence::NOT_REACHED)
                    .to_string(),
            );
        }
        other => {
            return Verdict::Unverified(format!("the result has no outcome ({other:?})"));
        }
    }
    match check(asked, heard) {
        Ok(v) => Verdict::Complete(v),
        Err(why) => Verdict::Unverified(why),
    }
}

fn str_of<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Value::as_str)
}

fn f64_of(m: &Map<String, Value>, key: &str) -> Option<f64> {
    m.get(key).and_then(Value::as_f64)
}

fn obj<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    m.get(key).and_then(Value::as_object)
}

/// A recorded trial.
#[derive(Clone, Copy)]
struct Trial<'a>(u64, &'a Map<String, Value>);

impl<'a> Trial<'a> {
    fn rate(&self) -> f64 {
        f64_of(self.1, "pages_per_second").unwrap_or(f64::NAN)
    }

    fn device(&self, stage: &str) -> Option<&'a str> {
        obj(self.1, "stage_device").and_then(|d| str_of(d, stage))
    }

    fn width(&self, key: &str) -> Option<u64> {
        obj(self.1, "stage_workers").and_then(|w| w.get(key).and_then(Value::as_u64))
    }

    fn capacity(&self, key: &str) -> Option<u64> {
        obj(self.1, "queue_capacity").and_then(|w| w.get(key).and_then(Value::as_u64))
    }

    fn precision(&self) -> Option<&'a str> {
        str_of(self.1, "precision")
    }

    /// Where it ran and in what format: two trials alike here measured the same
    /// placement and format.
    fn setting(&self) -> (Option<&'a str>, Option<&'a str>, Option<&'a str>) {
        (
            self.device("engine"),
            self.device("detect"),
            self.precision(),
        )
    }

    /// A trial a decision may rest on: every page read, not cut, a rate, the window.
    fn clean(&self, min_window: f64) -> Result<(), String> {
        let n = self.0;
        let m = self.1;
        match m.get("failed_pages").and_then(Value::as_u64) {
            Some(0) => {}
            Some(k) => return Err(format!("trial {n}: {k} pages failed inside its window")),
            None => return Err(format!("trial {n} does not say whether a page failed")),
        }
        if m.get("cut_by_deadline").and_then(Value::as_bool) != Some(false) {
            return Err(format!("trial {n} was cut by the deadline"));
        }
        if m.get("short_window").and_then(Value::as_bool) == Some(true) {
            return Err(format!("trial {n}'s window was short"));
        }
        let window = f64_of(m, "window_seconds").unwrap_or(0.0);
        if window + 1e-3 < min_window {
            return Err(format!(
                "trial {n} measured {window:.1}s, under the {min_window:.0}s a decision needs"
            ));
        }
        let rate = self.rate();
        if !rate.is_finite() || rate <= 0.0 {
            return Err(format!("trial {n} measured no rate"));
        }
        if m.get("pages_measured").and_then(Value::as_u64).unwrap_or(0) < 2 {
            return Err(format!("trial {n} measured fewer than two pages"));
        }
        Ok(())
    }
}

fn same(a: f64, b: f64) -> bool {
    (a - b).abs() <= SAME
}

fn unavailable(done: &Map<String, Value>, phase: &str, candidate: &str) -> bool {
    obj(done, "coverage")
        .and_then(|c| obj(c, phase))
        .and_then(|p| p.get("unavailable"))
        .and_then(Value::as_array)
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(candidate)))
}

fn device_formats(d: &Device) -> phases::DeviceFormats<'_> {
    phases::DeviceFormats {
        formats: &d.formats,
        format_engines: &d.format_engines,
        provider: d.provider.as_deref(),
        arch: d.arch.as_deref(),
    }
}

fn pinned(pin: Option<&String>) -> Option<&str> {
    pin.map(String::as_str)
        .filter(|p| !p.is_empty() && *p != "auto")
}

fn check(asked: &Asked<'_>, heard: &Heard<'_>) -> Result<Verified, String> {
    if heard.trials.len() > TRIAL_LIMIT {
        return Err(format!(
            "the processor sent more than {TRIAL_LIMIT} trials, more than any search makes"
        ));
    }
    let row = asked.row;
    let done = heard.done;
    let ready = heard
        .ready
        .ok_or("the processor never said it was ready, so nothing says where the row ran")?;
    let placed: BTreeMap<String, String> = obj(ready, "stage_device")
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let engine_dev = placed
        .get("engine")
        .ok_or("the processor did not say where the engine stage ran")?
        .clone();
    let stage_keys: Vec<String> = match ready.get("stage_keys").and_then(Value::as_array) {
        Some(keys) => keys
            .iter()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect(),
        None => obj(ready, "stage_workers")
            .map(|w| w.keys().cloned().collect())
            .unwrap_or_default(),
    };
    if stage_keys.len() > STAGE_KEY_LIMIT {
        return Err(format!(
            "the processor named {} stage keys, more than any road has",
            stage_keys.len()
        ));
    }

    // Every trial once, by its number.
    let mut by_n: BTreeMap<u64, &Map<String, Value>> = BTreeMap::new();
    for t in heard.trials {
        let n = t
            .get("n")
            .and_then(Value::as_u64)
            .ok_or("a trial has no number")?;
        if by_n.insert(n, t).is_some() {
            return Err(format!("trial {n} was reported twice"));
        }
    }
    let trials: Vec<Trial<'_>> = by_n.iter().map(|(n, m)| Trial(*n, m)).collect();
    let trial = |n: u64| -> Result<Trial<'_>, String> {
        by_n.get(&n)
            .map(|m| Trial(n, m))
            .ok_or(format!("trial {n} was never reported"))
    };
    let clean = |n: u64| -> Result<Trial<'_>, String> {
        let t = trial(n)?;
        t.clean(asked.min_window)?;
        Ok(t)
    };
    if asked.precision_only {
        precision_only_pins(row, &stage_keys, &trials)?;
    }

    // 1. Precision: every format the row's mode can take on the device the engine ran
    // on, measured there in that very format or said unavailable, and the pick is the
    // one those rates make.
    let said = str_of(done, "precision");
    let device = asked.devices.iter().find(|d| d.id == engine_dev);
    let candidates =
        phases::row_precision_candidates(&row.engine, &row.precision, device.map(device_formats));
    let mut picked: Option<(String, u64)> = None;
    if !candidates.is_empty() {
        let entries: Vec<&Map<String, Value>> = done
            .get("precision_trials")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        if let Some(stray) = entries
            .iter()
            .filter_map(|e| str_of(e, "precision"))
            .find(|p| !candidates.iter().any(|c| c == p))
        {
            return Err(format!(
                "a format trial of {stray}, which the row does not try here"
            ));
        }
        let mut measured: Vec<(String, f64)> = Vec::new();
        let mut trial_of: BTreeMap<String, u64> = BTreeMap::new();
        for c in &candidates {
            let of_c: Vec<&&Map<String, Value>> = entries
                .iter()
                .filter(|e| str_of(e, "precision") == Some(c.as_str()))
                .collect();
            let backed: Vec<u64> = of_c
                .iter()
                .filter_map(|e| e.get("trial").and_then(Value::as_u64))
                .collect();
            match backed.as_slice() {
                [n] => {
                    let t = clean(*n)?;
                    if t.precision() != Some(c.as_str()) {
                        return Err(format!(
                            "{c}'s rate is trial {n}'s, which ran {}",
                            t.precision().unwrap_or("an unnamed format")
                        ));
                    }
                    if t.device("engine") != Some(engine_dev.as_str()) {
                        return Err(format!(
                            "{c} was measured on {}, not on {engine_dev} where the row runs",
                            t.device("engine").unwrap_or("an unnamed device")
                        ));
                    }
                    let entry = of_c
                        .iter()
                        .find(|e| e.get("trial").and_then(Value::as_u64) == Some(*n))
                        .and_then(|e| f64_of(e, "pages_per_second"))
                        .unwrap_or(f64::NAN);
                    if !same(entry, t.rate()) {
                        return Err(format!("{c}'s rate is not trial {n}'s"));
                    }
                    measured.push((c.clone(), t.rate()));
                    trial_of.insert(c.clone(), *n);
                }
                [] if unavailable(done, evidence::PRECISION, c)
                    && of_c.iter().all(|e| {
                        e.get("chosen") != Some(&Value::Bool(true))
                            && f64_of(e, "pages_per_second").unwrap_or(0.0) == 0.0
                    }) => {}
                [] => {
                    return Err(format!("{c} was neither measured nor found unavailable"));
                }
                _ => return Err(format!("{c} has more than one rate")),
            }
        }
        let (pick, _) = policy::pick_precision(&measured, &candidates)
            .ok_or("no format the row tries here was measured")?;
        if said != Some(pick.as_str()) {
            return Err(format!(
                "the trials pick {pick}, the result says {}",
                said.unwrap_or("nothing")
            ));
        }
        let n = trial_of[&pick];
        picked = Some((pick, n));
    } else if row.precision_applies() {
        // No contest: the format the row resolves to there, as a trial ran it.
        let p = said.ok_or("the result does not say its precision")?;
        if !trials
            .iter()
            .any(|t| t.precision() == Some(p) && t.device("engine") == Some(engine_dev.as_str()))
        {
            return Err(format!("no trial ran {p} on {engine_dev}"));
        }
    }
    if row.precision_applies() && said.is_some() {
        let mode = policy::normalize_mode(Some(&row.precision)).unwrap_or(policy::DEFAULT_MODE);
        if str_of(done, "precision_mode") != Some(mode) {
            return Err(format!(
                "the result's precision mode is {:?}, the row's {mode}",
                str_of(done, "precision_mode")
            ));
        }
    }

    // 2. Placement: the GPU side and the CPU side of each placement the row leaves to
    // the benchmark, each on a clean trial (a CPU that would not load is unavailable),
    // the CPU kept only where the shared rule says it wins.
    let mut moved: BTreeMap<String, String> = BTreeMap::new();
    let mut settled: Option<u64> = picked.as_ref().map(|(_, n)| *n);
    if !asked.precision_only {
        let engine_pin = row.pools.stage_device.get("engine").map(String::as_str);
        if !phases::engine_candidates(&row.engine, engine_pin, &engine_dev).is_empty() {
            let gpu_n = match settled {
                Some(n) => n,
                None => trials
                    .iter()
                    .find(|t| t.device("engine") == Some(engine_dev.as_str()))
                    .map(|t| t.0)
                    .ok_or(format!("no trial ran the engine on {engine_dev}"))?,
            };
            let gpu = clean(gpu_n)?;
            match trials.iter().find(|t| t.device("engine") == Some("cpu")) {
                Some(cpu) => {
                    cpu.clean(asked.min_window)?;
                    if phases::cpu_beats_gpu(gpu.rate(), cpu.rate()) {
                        moved.insert("engine".into(), "cpu".into());
                        settled = Some(cpu.0);
                    } else {
                        settled = Some(gpu_n);
                    }
                }
                None if unavailable(done, evidence::ENGINE_PLACEMENT, "cpu") => {
                    settled = Some(gpu_n);
                }
                None => {
                    return Err(
                        "the engine on the CPU was neither measured nor found unavailable".into(),
                    );
                }
            }
        }
        if let Some(detect_dev) = placed.get("detect") {
            let detect_pin = row.pools.stage_device.get("detect").map(String::as_str);
            let detector = row.detector.as_deref().unwrap_or("");
            if !phases::detect_candidates(detector, detect_pin, detect_dev).is_empty() {
                let gpu_n = match settled {
                    Some(n) => n,
                    None => trials
                        .iter()
                        .find(|t| t.device("detect") == Some(detect_dev.as_str()))
                        .map(|t| t.0)
                        .ok_or(format!("no trial detected on {detect_dev}"))?,
                };
                let gpu = clean(gpu_n)?;
                // A settled runner that no longer detects on a GPU has nothing to try.
                if gpu.device("detect").is_some_and(|d| d.starts_with("gpu")) {
                    let cpu = trials.iter().find(|t| {
                        t.device("detect") == Some("cpu")
                            && t.device("engine") == gpu.device("engine")
                    });
                    match cpu {
                        Some(cpu) => {
                            cpu.clean(asked.min_window)?;
                            if phases::cpu_beats_gpu(gpu.rate(), cpu.rate()) {
                                moved.insert("detect".into(), "cpu".into());
                                settled = Some(cpu.0);
                            } else {
                                settled = Some(gpu_n);
                            }
                        }
                        None if unavailable(done, evidence::DETECT_PLACEMENT, "cpu") => {
                            settled = Some(gpu_n);
                        }
                        None => {
                            return Err(
                                "detection on the CPU was neither measured nor found unavailable"
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
    }

    // 3. Widths: the search ended whole, and a pool counts as searched only where two
    // clean trials of the same placement and format differ in its width alone.
    let mut searched = BTreeSet::new();
    if !asked.precision_only {
        let width = obj(done, "coverage")
            .and_then(|c| obj(c, evidence::WIDTH))
            .ok_or("the result does not say how its width search ended")?;
        match str_of(width, "stop") {
            Some(evidence::DONE | evidence::NOT_TUNABLE) => {}
            Some(evidence::TRIAL_CAP) => {
                let cap = ready.get("max_trials").and_then(Value::as_u64).unwrap_or(0);
                if (trials.len() as u64) < cap {
                    return Err(format!(
                        "the width search says it hit its trial cap after {} of {cap} trials",
                        trials.len()
                    ));
                }
            }
            other => return Err(format!("the width search ended {other:?}")),
        }
        let claimed: BTreeSet<&str> = width
            .get("searched_keys")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let fair: Vec<&Trial<'_>> = trials
            .iter()
            .filter(|t| t.clean(asked.min_window).is_ok())
            .collect();
        for (i, a) in fair.iter().enumerate() {
            for b in &fair[i + 1..] {
                if a.setting() != b.setting() {
                    continue;
                }
                let differ: Vec<&String> = stage_keys
                    .iter()
                    .filter(|k| a.width(k) != b.width(k))
                    .collect();
                if let [k] = differ.as_slice()
                    && claimed.contains(k.as_str())
                {
                    searched.insert((*k).clone());
                }
            }
        }
    }

    // 4. The winner: a clean trial on the settled placement (and format), whose rate
    // and window the result repeats, and whose widths and devices it changes only
    // where a phase above proved the change.
    let best = obj(done, "best").ok_or("the result names no best trial")?;
    let wn = best
        .get("trial")
        .and_then(Value::as_u64)
        .ok_or("the result's best names no trial")?;
    let winner = clean(wn)?;
    if !same(
        f64_of(best, "pages_per_second").unwrap_or(f64::NAN),
        winner.rate(),
    ) {
        return Err(format!("the best rate is not trial {wn}'s"));
    }
    match (
        f64_of(best, "window_seconds"),
        f64_of(winner.1, "window_seconds"),
    ) {
        (Some(a), Some(b)) if same(a, b) => {}
        _ => return Err(format!("the best window is not trial {wn}'s")),
    }
    match settled {
        Some(s) => {
            let s = trial(s)?;
            if winner.device("engine") != s.device("engine")
                || winner.device("detect") != s.device("detect")
                || winner.precision() != s.precision()
            {
                return Err(format!(
                    "the best trial {wn} did not run where (or as) the phases settled"
                ));
            }
        }
        None => {
            if winner.device("engine") != Some(engine_dev.as_str()) {
                return Err(format!("the best trial {wn} did not run on {engine_dev}"));
            }
        }
    }
    // The format the row keeps is the one its own device ran; only a proven move of
    // the engine to the CPU runs another (the CPU's own) for it.
    if row.precision_applies()
        && !moved.contains_key("engine")
        && let Some(p) = said
        && winner.precision() != Some(p)
    {
        return Err(format!(
            "the best trial {wn} ran {:?}, the result keeps {p}",
            winner.precision()
        ));
    }
    if let Some(workers) = obj(best, "stage_workers") {
        for (k, v) in workers {
            let v = v
                .as_u64()
                .ok_or(format!("the best width of {k} is not a number"))?;
            if !searched.contains(k) {
                return Err(format!("the best changes {k}, which no trial compared"));
            }
            if winner.width(k) != Some(v) {
                return Err(format!("the best says {k} ×{v}, trial {wn} ran otherwise"));
            }
        }
    }
    if obj(best, "queue_capacity").is_some_and(|q| !q.is_empty()) {
        return Err("the best changes a queue, which no benchmark searches".into());
    }
    if let Some(devices) = obj(best, "stage_device") {
        for (k, v) in devices {
            let v = v.as_str().unwrap_or_default();
            let proven = moved.get(k).is_some_and(|m| m == v)
                // A stage that moved with the engine (the CPU runner's own placement).
                || (moved.contains_key("engine") && winner.device(k) == Some(v));
            if !proven || winner.device(k) != Some(v) {
                return Err(format!(
                    "the best puts {k} on {v}, which no placement trial proved"
                ));
            }
        }
    }
    for (k, v) in &moved {
        if obj(best, "stage_device").and_then(|d| str_of(d, k)) != Some(v.as_str()) {
            return Err(format!(
                "the trials put {k} on {v}, the best does not say so"
            ));
        }
    }

    Ok(Verified {
        winner: winner.1.clone(),
        searched,
        moved,
        precision: if row.precision_applies() {
            said.map(str::to_string)
        } else {
            None
        },
    })
}

/// A precision-only benchmark measures the machine's pools as they are: every trial ran
/// each pinned width, queue and device of the row's stages, said positively.
fn precision_only_pins(
    row: &Generation,
    stage_keys: &[String],
    trials: &[Trial<'_>],
) -> Result<(), String> {
    let pools = &row.pools;
    for t in trials {
        for (k, pin) in &pools.stage_workers {
            if stage_keys.contains(k) && t.width(k) != Some(u64::from(*pin)) {
                return Err(format!("trial {} did not run {k} at its pinned {pin}", t.0));
            }
        }
        for (k, pin) in &pools.queue_capacity {
            if stage_keys.contains(k) && t.capacity(k) != Some(u64::from(*pin)) {
                return Err(format!(
                    "trial {} did not run {k}'s queue at its pinned {pin}",
                    t.0
                ));
            }
        }
        for (k, pin) in &pools.stage_device {
            if let Some(pin) = pinned(Some(pin))
                && stage_keys.contains(k)
                && t.device(k) != Some(pin)
            {
                return Err(format!("trial {} did not run {k} on its pinned {pin}", t.0));
            }
        }
    }
    Ok(())
}

/// The pool tables a verified result applies: the searched widths that changed, each
/// pin kept unless its own pool was searched and the derivation measured best (then
/// `auto`); every queue pin kept; the device pins (an unhonoured one replaced by where
/// the row ran) and the proven moves.
pub fn tables(
    row: &Generation,
    v: &Verified,
    best: &Map<String, Value>,
    placed: Option<&Value>,
) -> (Map<String, Value>, Map<String, Value>, Map<String, Value>) {
    let mut workers: Map<String, Value> = obj(best, "stage_workers").cloned().unwrap_or_default();
    let winner = Trial(0, &v.winner);
    for (k, pin) in &row.pools.stage_workers {
        if workers.contains_key(k) {
            continue;
        }
        let reset = v.searched.contains(k) && winner.width(k) != Some(u64::from(*pin));
        workers.insert(
            k.clone(),
            if reset {
                Value::from(crate::ocr::profiles::POOL_AUTO)
            } else {
                Value::from(*pin)
            },
        );
    }
    let capacity: Map<String, Value> = row
        .pools
        .queue_capacity
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(*v)))
        .collect();
    // The moves [`verify`] proved (the best's devices are exactly those).
    let moved = best
        .get("stage_device")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let devices = super::bench::placement_to_apply(&row.pools.stage_device, placed, Some(&moved));
    (workers, capacity, devices)
}
