//! A finished benchmark, checked before anything of it is kept.
//!
//! Whom the check is for: a processor is the owner's own machine running this
//! project's executable, signed in with the processor role. A wrong result can only
//! mistune that one machine. So the library does not audit the search; the processor
//! is where its honesty lives (it says `complete` only when the search it ran was, and
//! names what it searched and what ran; `bunko_processor::bench` proves that with its
//! tests). The library checks that a result answers the question it asked (the
//! benchmark id, mode and row it sent that machine), that the processor negotiated the
//! evidence and says the search is complete, and that every field the storage step
//! reads is there, well-formed and within fixed bounds, so nothing a processor sends can
//! make the library loop or store without limit. Then it believes it. Whether a result
//! is still relevant (the row's recipe, the machine's hardware) is decided where it is
//! stored and where it is applied ([`super::bench`]).
//!
//! [`verify`] is the one place this is decided. A result that does not pass is shown
//! for what it is (incomplete, or unverified) and is never stored as tuning, applied or
//! used to answer "benchmark before it runs there".

use std::collections::BTreeSet;

use bunko_core::generations::Generation;
use bunko_sched::bench::evidence;
use bunko_sched::precision as policy;
use serde_json::{Map, Value, json};

/// The rules a result kept by this library was checked against. A result checked by
/// another (an earlier release's) is shown and never applied.
pub const VERIFIED_BY: u64 = 1;

/// The most trials the library holds for one benchmark (one more than this marks a
/// flood). A full search makes its width trials plus a few format and placement
/// trials: 14 at most today.
pub const TRIAL_LIMIT: usize = 64;

/// The largest trial, `bench_ready` or progress report the library holds, serialized. A
/// real one is a few kilobytes.
/// Half the last of the four decimals an estimate's rate is sent with (a float's own
/// error on top is far below it at any rate a pipeline reaches).
const RATE_ROUNDING: f64 = 0.5e-4 + 1e-9;

pub const DETAIL_BYTES: usize = 16 * 1024;

/// The largest `bench_done` the library reads, serialized.
pub const DONE_BYTES: usize = 64 * 1024;

/// The most entries a list or table of a result may have: stage keys, format
/// candidates, coverage names. A road has three stages; a card five formats.
pub const LIST_LIMIT: usize = 16;

/// The longest name (a stage key, a device, a format, a reason) a result may use.
pub const NAME_LIMIT: usize = 64;

/// The widest pool a result may set: the most workers an owner may give a stage.
pub const WIDTH_LIMIT: u64 = bunko_core::generations::MAX_STAGE_WORKERS as u64;

/// The longest explanation of a format pick kept.
const WHY_LIMIT: usize = 512;

/// The best trial's numbers the library keeps (each a finite number, or absent).
const BEST_NUMBERS: [&str; 11] = [
    "trial",
    "pages_per_second",
    "seconds_per_page",
    "speedup",
    "window_seconds",
    "pages_measured",
    "passes",
    "first_emission_at",
    "last_emission_at",
    "gpu_busy_pct",
    "cpu_busy_pct",
];

/// What the library asked for: the benchmark id and mode it sent, the row as it was
/// sent (`spec`, serialized), and that row parsed.
pub struct Asked<'a> {
    pub bid: &'a str,
    pub precision_only: bool,
    pub spec: &'a Value,
    pub row: &'a Generation,
}

/// What the processor said: its `bench_done`, this attempt's `bench_ready` (where the
/// row's stages run), and whether anything it said was over the bounds (then never
/// stored).
pub struct Heard<'a> {
    pub done: &'a Map<String, Value>,
    pub ready: Option<&'a Map<String, Value>>,
    pub oversized: bool,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// The answer to the request, complete by the processor's account, in a shape the
    /// library reads.
    Complete(Box<Accepted>),
    /// The processor says its search stopped short (its reason).
    Incomplete(String),
    /// Not accepted (why): an older processor, an answer to another request, or a
    /// result the library cannot read within its bounds.
    Unverified(String),
}

/// An accepted result: what a stored or applied table is built from.
#[derive(Debug, PartialEq)]
pub struct Accepted {
    /// The best trial's numbers (no tables: [`tables`] builds those).
    pub best: Map<String, Value>,
    /// Its widths that differ from the derivation, by stage.
    pub widths: Map<String, Value>,
    /// The stages it moved, and where.
    pub moved: Map<String, Value>,
    /// Where the row's stages ran (`bench_ready`): a device pin the machine did not
    /// honour is replaced by it ([`tables`]).
    pub placed: Map<String, Value>,
    /// The pools the result names as searched: only those may change.
    pub searched: BTreeSet<String>,
    /// The precision the search settled on (rows with a precision only), its mode, the
    /// format contest as measured and why.
    pub precision: Option<String>,
    pub precision_mode: Option<String>,
    pub precision_trials: Option<Value>,
    pub precision_why: String,
}

/// `verify(asked, heard)`: the verdict on a finished benchmark.
pub fn verify(asked: &Asked<'_>, heard: &Heard<'_>) -> Verdict {
    match check(asked, heard) {
        Ok(Some(accepted)) => Verdict::Complete(Box::new(accepted)),
        Ok(None) => Verdict::Incomplete(
            name(heard.done.get("reason"))
                .unwrap_or(evidence::NOT_REACHED)
                .to_string(),
        ),
        Err(why) => Verdict::Unverified(why),
    }
}

fn check(asked: &Asked<'_>, heard: &Heard<'_>) -> Result<Option<Accepted>, String> {
    let done = heard.done;
    if heard.oversized || serialized_len(done) > DONE_BYTES {
        return Err(
            "the processor said more than a benchmark ever says, so none of it is kept".into(),
        );
    }
    match done.get("evidence").and_then(Value::as_u64).unwrap_or(0) {
        v if v == u64::from(bunko_proto::BENCH_EVIDENCE) => {}
        0 => {
            return Err(
                "the processor does not say what its search covered (an older version): the numbers are shown, nothing is kept"
                    .into(),
            );
        }
        v if v < u64::from(bunko_proto::BENCH_EVIDENCE) => {
            // An older processor: it may have timed a GPU while its library was still
            // doing its one-time work, and stored a choice that makes the machine slower.
            return Err(
                "the processor is older than this library (its search may time a GPU on its first pass): the numbers are shown, nothing is kept; update the processor"
                    .into(),
            );
        }
        _ => {
            return Err(
                "the processor's evidence is a version this library does not know: the numbers are shown, nothing is kept"
                    .into(),
            );
        }
    }
    let request = done
        .get("request")
        .and_then(Value::as_object)
        .ok_or("the result does not say which request it answers")?;
    // The full search is asked with no mode: an answer that names one (in its echo, its
    // `bench_done` or its ready) answers another kind of benchmark.
    let moded = |m: Option<&Map<String, Value>>| {
        m.and_then(|m| m.get("mode")).is_some_and(|v| !v.is_null())
    };
    if request.get("bid").and_then(Value::as_str) != Some(asked.bid)
        || request.get("precision_only").and_then(Value::as_bool) != Some(asked.precision_only)
        || request.get("spec") != Some(asked.spec)
        || moded(Some(request))
        || moded(Some(done))
        || moded(heard.ready)
    {
        return Err("the result answers another request than the one sent".into());
    }
    match done.get("outcome").and_then(Value::as_str) {
        Some(evidence::COMPLETE) => {}
        Some(evidence::INCOMPLETE) => return Ok(None),
        _ => return Err("the result does not say whether its search finished".into()),
    }
    let Some(ready) = heard.ready else {
        return Err("the processor never said it was ready for this benchmark".into());
    };
    let row = asked.row;
    let best = done
        .get("best")
        .and_then(Value::as_object)
        .ok_or("the result has no best trial")?;
    let mut numbers = Map::new();
    for k in BEST_NUMBERS {
        match best.get(k) {
            None | Some(Value::Null) => {}
            Some(v) if v.as_f64().is_some_and(f64::is_finite) => {
                numbers.insert(k.into(), v.clone());
            }
            Some(_) => return Err(format!("the best trial's {k} is not a number")),
        }
    }
    if let Some(v) = best.get("short_window") {
        numbers.insert(
            "short_window".into(),
            Value::Bool(
                v.as_bool()
                    .ok_or("the best trial's short_window is not a flag")?,
            ),
        );
    }
    if !numbers
        .get("pages_per_second")
        .and_then(Value::as_f64)
        .is_some_and(|r| r > 0.0)
    {
        return Err("the best trial has no rate".into());
    }
    let device_id = |v: &Value| v.as_str().filter(|d| device(d)).map(Value::from);
    let widths = table(
        best.get("stage_workers"),
        "the best trial's stage_workers",
        row.stage_keys(),
        |v| {
            v.as_u64()
                .filter(|w| (1..=WIDTH_LIMIT).contains(w))
                .map(Value::from)
        },
    )?;
    let moved = table(
        best.get("stage_device"),
        "the best trial's stage_device",
        row.device_stage_keys(),
        device_id,
    )?;
    let placed = table(
        ready.get("stage_device"),
        "bench_ready's stage_device",
        row.device_stage_keys(),
        device_id,
    )?;
    let searched: BTreeSet<String> = if asked.precision_only {
        BTreeSet::new()
    } else {
        let keys = done
            .get("coverage")
            .and_then(|c| c.get(evidence::WIDTH))
            .and_then(|w| w.get("searched_keys"))
            .and_then(Value::as_array)
            .ok_or("the result does not say which pools it searched")?;
        if keys.len() > LIST_LIMIT {
            return Err("the result names more searched pools than a road has".into());
        }
        let mut out = BTreeSet::new();
        for k in keys {
            match k.as_str() {
                Some(k) if row.stage_keys().contains(&k) => {
                    out.insert(k.to_string());
                }
                _ => {
                    return Err(format!(
                        "the result names a pool {k} this row does not have"
                    ));
                }
            }
        }
        out
    };
    let (mut precision, mut precision_mode, mut precision_trials, mut precision_why) =
        (None, None, None, String::new());
    if row.precision_applies() {
        let p = name(done.get("precision"))
            .filter(|p| policy::is_format(p))
            .ok_or("the result does not say which precision it settled on")?;
        precision = Some(p.to_string());
        precision_mode = match done.get("precision_mode") {
            None | Some(Value::Null) => None,
            Some(m) => Some(
                name(Some(m))
                    .and_then(|m| policy::normalize_mode(Some(m)))
                    .ok_or("the result's precision mode is not one the library knows")?
                    .to_string(),
            ),
        };
        if let Some(tried) = done.get("precision_trials") {
            precision_trials = Some(
                format_contest(tried, true)
                    .ok_or("the result's format contest is not one the library reads")?,
            );
            precision_why = done
                .get("precision_why")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(WHY_LIMIT)
                .collect();
        }
    }
    Ok(Some(Accepted {
        best: numbers,
        widths,
        moved,
        placed,
        searched,
        precision,
        precision_mode,
        precision_trials,
        precision_why,
    }))
}

/// A short string (a name, a reason).
fn name(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= NAME_LIMIT)
}

/// A device id as the processors say them: `cpu`, or `gpu:<n>`.
fn device(d: &str) -> bool {
    d == "cpu"
        || d.strip_prefix("gpu:")
            .is_some_and(|n| !n.is_empty() && n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// A table (`what`, absent: empty) over `keys` (the row's stages) whose every value
/// `value` reads.
fn table(
    t: Option<&Value>,
    what: &str,
    keys: &[&str],
    value: impl Fn(&Value) -> Option<Value>,
) -> Result<Map<String, Value>, String> {
    let Some(t) = t else {
        return Ok(Map::new());
    };
    let t = t
        .as_object()
        .filter(|t| t.len() <= LIST_LIMIT)
        .ok_or_else(|| format!("{what} is not a table the library reads"))?;
    let mut out = Map::new();
    for (k, v) in t {
        if !keys.contains(&k.as_str()) {
            return Err(format!("{what} names a stage {k} this row does not have"));
        }
        let v = value(v).ok_or_else(|| format!("{what} of {k} is {v}"))?;
        out.insert(k.clone(), v);
    }
    Ok(out)
}

/// The format contest as the library keeps it: at most [`LIST_LIMIT`] entries, each a
/// format, its rate, whether it was chosen and its trial; `chosen` false throughout
/// unless `keep` (a result something is taken from). None: not a list of such entries.
fn format_contest(tried: &Value, keep: bool) -> Option<Value> {
    let list = tried.as_array().filter(|l| l.len() <= LIST_LIMIT)?;
    let mut out = Vec::with_capacity(list.len());
    for t in list {
        let fmt = name(t.get("precision")).filter(|p| policy::is_format(p))?;
        let rate = t
            .get("pages_per_second")
            .and_then(Value::as_f64)
            .filter(|r| r.is_finite() && *r >= 0.0)?;
        let chosen = t.get("chosen").and_then(Value::as_bool)? && keep;
        let mut entry = json!({"precision": fmt, "pages_per_second": rate, "chosen": chosen});
        if let Some(n) = t.get("trial").and_then(Value::as_u64) {
            entry["trial"] = json!(n);
        }
        // A challenger not warm in time: its zero is no rate, and is said so.
        if t.get("not_adopted").and_then(Value::as_bool) == Some(true) {
            entry["not_adopted"] = json!(true);
        }
        out.push(entry);
    }
    Some(Value::Array(out))
}

/// What the panel may show of a result nothing is taken from: the best trial's numbers
/// and the format contest with nothing chosen, read within the bounds (whatever does
/// not read is left out).
pub fn display(done: &Map<String, Value>) -> (Map<String, Value>, Option<Value>) {
    if serialized_len(done) > DONE_BYTES {
        return (Map::new(), None);
    }
    let tried = done
        .get("precision_trials")
        .and_then(|t| format_contest(t, false));
    (numbers(done.get("best")), tried)
}

/// A trial's (the best's, the baseline's) numbers and its short-window flag, whichever
/// of them read; nothing else.
pub fn numbers(trial: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(t) = trial.and_then(Value::as_object) else {
        return out;
    };
    for k in BEST_NUMBERS {
        if let Some(v) = t.get(k).filter(|v| v.as_f64().is_some_and(f64::is_finite)) {
            out.insert(k.into(), v.clone());
        }
    }
    if let Some(v) = t.get("short_window").filter(|v| v.is_boolean()) {
        out.insert("short_window".into(), v.clone());
    }
    out
}

/// A processor's message, serialized: its size against the bounds.
pub fn serialized_len(v: &impl serde::Serialize) -> usize {
    serde_json::to_vec(v).map_or(usize::MAX, |b| b.len())
}

/// The pool tables an accepted result applies. A pool changes only where the result
/// names it as searched: to the width it measured best, or back to `auto` when the
/// derivation won. Every pool it does not name keeps what the row has (a pin, or
/// nothing). Every queue pin is kept. The device pins (an unhonoured one replaced by
/// where the row ran, [`Accepted::placed`]), then the stages the result moved.
pub fn tables(
    row: &Generation,
    accepted: &Accepted,
) -> (Map<String, Value>, Map<String, Value>, Map<String, Value>) {
    let auto = crate::ocr::profiles::POOL_AUTO;
    let mut workers: Map<String, Value> = row
        .pools
        .stage_workers
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(*v)))
        .collect();
    for k in &accepted.searched {
        match accepted.widths.get(k) {
            Some(w) => {
                workers.insert(k.clone(), w.clone());
            }
            // The derivation won: a pin goes back to auto; with no pin, nothing to write.
            None if row.pools.stage_workers.contains_key(k) => {
                workers.insert(k.clone(), Value::from(auto));
            }
            None => {}
        }
    }
    let capacity: Map<String, Value> = row
        .pools
        .queue_capacity
        .iter()
        .map(|(k, v)| (k.clone(), Value::from(*v)))
        .collect();
    let moved = Value::Object(accepted.moved.clone());
    let placed = Value::Object(accepted.placed.clone());
    let devices =
        super::bench::placement_to_apply(&row.pools.stage_device, Some(&placed), Some(&moved));
    (workers, capacity, devices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Generation {
        let mut r = bunko_core::generations::default_generation("g-1");
        r.engine = "hayai-nova".into();
        r.precision = "auto-balanced".into();
        r
    }

    fn accepted(searched: &[&str], widths: Value) -> Accepted {
        Accepted {
            best: Map::new(),
            widths: widths.as_object().cloned().unwrap(),
            moved: Map::new(),
            placed: Map::new(),
            searched: searched.iter().map(|s| s.to_string()).collect(),
            precision: None,
            precision_mode: None,
            precision_trials: None,
            precision_why: String::new(),
        }
    }

    /// The pin-erasure defect of the first version of this check (`cb58e5c8`): a pool
    /// the result does not name as searched keeps the row's value, whatever width the
    /// best trial shows for it; a searched one takes the measured width, or `auto` when
    /// the derivation won.
    #[test]
    fn only_a_searched_pool_changes() {
        let mut r = row();
        r.pools.stage_workers.insert("detect".into(), 3);
        r.pools.stage_workers.insert("engine".into(), 2);
        r.pools.stage_workers.insert("post".into(), 2);
        r.pools.queue_capacity.insert("post".into(), 8);
        let (workers, capacity, _) = tables(
            &r,
            &accepted(&["detect", "engine"], json!({"detect": 4, "post": 1})),
        );
        assert_eq!(
            Value::Object(workers),
            json!({"detect": 4, "engine": "auto", "post": 2})
        );
        assert_eq!(Value::Object(capacity), json!({"post": 8}));

        // Nothing pinned, the derivation won: nothing written.
        let (workers, _, _) = tables(&row(), &accepted(&["engine"], json!({})));
        assert!(workers.is_empty(), "{workers:?}");
    }

    #[test]
    fn device_ids_are_read_strictly() {
        for ok in ["cpu", "gpu:0", "gpu:12"] {
            assert!(device(ok), "{ok}");
        }
        for bad in ["", "gpu:", "gpu:x", "gpu:123456", "vulkan:0", "cpu "] {
            assert!(!device(bad), "{bad}");
        }
    }
}

/// What a quick first estimate was asked as ([`verify_estimate`]).
#[derive(Debug, Clone, Copy)]
pub struct QuickAsked<'a> {
    /// The id this attempt was sent with.
    pub bid: &'a str,
    /// The row exactly as sent: as the machine runs it now.
    pub spec: &'a Value,
}

/// A quick first estimate's `bench_done`, checked: the estimate as the library keeps it
/// in memory (its rate, its window, the pages it rests on and the format that ran), or
/// why there is none, in plain words. An estimate is never a result: nothing of it is
/// stored, applied or counted as the row's benchmark, whatever this says. The check is
/// the same in kind as [`verify`]'s: the answer to this request, in bounds, and its
/// numbers consistent with each other; then it is believed.
pub fn verify_estimate(
    asked: &QuickAsked<'_>,
    done: &Map<String, Value>,
    ready: Option<&Map<String, Value>>,
    oversized: bool,
) -> Result<Map<String, Value>, String> {
    use bunko_sched::quick::reason;
    verify_quick_answer(asked, done, ready, oversized)?;
    let Some(estimate) = done.get("estimate").and_then(Value::as_object) else {
        return Err(match done.get("reason").and_then(Value::as_str) {
            Some(reason::UNSTABLE) => "its speed did not settle within the window",
            Some(reason::SPARSE) => "too few pages came out within the window",
            Some(reason::SHORT_WINDOW) => "the sample ran out before the window",
            Some(reason::FAILED_PAGES) => "a page failed while it was measured",
            Some(reason::UNVERIFIED) => "another runtime read than the one asked",
            Some(evidence::DEADLINE) => "it ran out of time",
            _ => "no estimate was measured",
        }
        .into());
    };
    verify_estimate_numbers(estimate, done)
}

/// A quick `bench_done`'s identity, rate aside: in bounds, at an evidence version this
/// library reads, the answer to this very request, a first estimate (with a rate or
/// without one), from a processor that said it was ready for it. Passing it says which
/// evidence that processor version gives, whether or not it measured a rate.
pub fn verify_quick_answer(
    asked: &QuickAsked<'_>,
    done: &Map<String, Value>,
    ready: Option<&Map<String, Value>>,
    oversized: bool,
) -> Result<(), String> {
    use bunko_sched::quick::{ESTIMATE, QUICK};
    if oversized || serialized_len(done) > DONE_BYTES {
        return Err("the processor said more than a benchmark ever says".into());
    }
    // An estimate decides nothing: an older processor's is read as well (version 1 is
    // the first that says one).
    if !done
        .get("evidence")
        .and_then(Value::as_u64)
        .is_some_and(|v| (1..=u64::from(bunko_proto::BENCH_EVIDENCE)).contains(&v))
    {
        return Err(
            "the processor did not say what it measured in a form this library reads".into(),
        );
    }
    let request = done
        .get("request")
        .and_then(Value::as_object)
        .ok_or("the result does not say which request it answers")?;
    if request.get("bid").and_then(Value::as_str) != Some(asked.bid)
        || request.get("precision_only").and_then(Value::as_bool) != Some(false)
        || request.get("mode").and_then(Value::as_str) != Some(QUICK)
        || done.get("mode").and_then(Value::as_str) != Some(QUICK)
        || request.get("spec") != Some(asked.spec)
    {
        return Err("the result answers another request than the one sent".into());
    }
    if done.get("outcome").and_then(Value::as_str) != Some(ESTIMATE) {
        return Err("the result is not a first estimate".into());
    }
    let Some(ready) = ready else {
        return Err("the processor never said it was ready".into());
    };
    if ready.get("mode").is_some_and(|m| m.as_str() != Some(QUICK)) {
        return Err("the processor said it was ready for another kind of benchmark".into());
    }
    Ok(())
}

/// The rest of [`verify_estimate`]: the estimate's numbers, in bounds and consistent.
fn verify_estimate_numbers(
    estimate: &Map<String, Value>,
    done: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    use bunko_sched::quick::{QUICK_MIN_PAGES, QUICK_TARGET_SECONDS};
    let number = |key: &str| {
        estimate
            .get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
    };
    let rate = number("pages_per_second").filter(|r| *r > 0.0);
    let window = number("window_seconds");
    let pages = estimate.get("pages_measured").and_then(Value::as_u64);
    let (Some(rate), Some(window), Some(pages)) = (rate, window, pages) else {
        return Err("the estimate is missing its rate, window or pages".into());
    };
    let limit = bunko_sched::bench::BENCH_MIN_WINDOW_SECONDS;
    // Rounded on the wire to a millisecond.
    if !(QUICK_TARGET_SECONDS - 1e-3..=limit + 1e-3).contains(&window)
        || pages < QUICK_MIN_PAGES as u64
    {
        return Err("the estimate's window is not one a first estimate rests on".into());
    }
    // The pauses between passes over the sample (feed boundaries) are no part of the
    // rate: it is the window's intervals inside feeds over their seconds. The two
    // fields come together or not at all (an older processor: none); seconds with no
    // boundary, or boundaries with no field for their seconds, are no summary.
    let malformed = || Err("the estimate's feed boundaries are not its window's".to_string());
    let (boundaries, boundary_seconds) =
        match (estimate.get("boundaries"), estimate.get("boundary_seconds")) {
            (None, None) => (0, 0.0),
            (Some(b), Some(_)) => {
                let b = b.as_u64().filter(|b| *b < pages - 1);
                // Up to the whole window: both are rounded to a millisecond, so a
                // window that is nearly all refill can read as equal to its boundaries.
                let t = number("boundary_seconds").filter(|t| (0.0..=window).contains(t));
                match (b, t) {
                    (Some(0), Some(0.0)) => (0, 0.0),
                    (Some(b), Some(t)) if b > 0 => (b, t),
                    _ => return malformed(),
                }
            }
            _ => return malformed(),
        };
    // Feeds: at least one, no more than a window may take, one more than its
    // boundaries at least.
    let feeds = match done.get("feeds") {
        None => None,
        Some(f) => match f.as_u64().filter(|f| {
            (1..=bunko_sched::bench::BENCH_MAX_PASSES as u64).contains(f) && *f > boundaries
        }) {
            Some(f) => Some(f),
            None => return malformed(),
        },
    };
    let intervals = (pages - 1 - boundaries) as f64;
    // The rate is the processor's own division, sent with four decimals: it is checked
    // against that division to within the rounding of the figure as sent, and nothing
    // wider.
    let rate_lo = rate - RATE_ROUNDING;
    let rate_hi = rate + RATE_ROUNDING;
    let rested = window - boundary_seconds;
    let consistent = match estimate.get("in_feed_seconds") {
        // The seconds the processor divided by, as measured: the same division. They
        // must be the window less its boundaries (both rounded to a millisecond).
        Some(_) => match number("in_feed_seconds") {
            Some(t) if t > 0.0 && (t - rested).abs() <= 0.0011 => {
                (rate_lo..=rate_hi).contains(&(intervals / t))
            }
            _ => false,
        },
        // Older (round three) processors: the two durations are each rounded to a
        // millisecond, so the in-feed seconds lie within a millisecond of their
        // difference, either way, and are more than none. Some seconds in that range
        // must give a rate that rounds to the one sent.
        None => {
            let t_hi = rested + 0.001;
            let t_lo = (rested - 0.001).max(0.0);
            // Seconds in (t_lo, t_hi] give rates from intervals / t_hi up (without
            // bound when t_lo is none).
            t_hi > 0.0
                && intervals / t_hi <= rate_hi
                && (t_lo <= 0.0 || intervals / t_lo >= rate_lo)
        }
    };
    if !consistent {
        return Err("the estimate's rate is not its window's".into());
    }
    let precision = done
        .get("precision")
        .and_then(Value::as_str)
        .filter(|p| p.len() <= 64);
    let mut kept = Map::new();
    kept.insert("pages_per_second".into(), json!(rate));
    kept.insert("window_seconds".into(), json!(window));
    kept.insert("pages_measured".into(), json!(pages));
    kept.insert("boundaries".into(), json!(boundaries));
    kept.insert("boundary_seconds".into(), json!(boundary_seconds));
    kept.insert("feeds".into(), json!(feeds));
    kept.insert("precision".into(), json!(precision));
    Ok(kept)
}
