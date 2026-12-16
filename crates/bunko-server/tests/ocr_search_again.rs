//! Searching again (`ocr::sched::search_again`): a stored automatic benchmark result that
//! can no longer be relied on asks for the automatic full search again, by itself: when
//! the machine's lanes changed, when an older benchmark made it (once), and, on an idle
//! machine only, when it is old.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use bunko_core::generations::Generation;
use bunko_proto::Op;
use bunko_server::ocr::profiles::Profiles;
use bunko_server::ocr::sched::Msg;
use bunko_server::ocr::sched::search_again::{REFRESH_AFTER_SECONDS, REFRESH_CHECK_SECONDS};
use ocr_common::*;
use serde_json::{Value, json};

const DAY: f64 = 86_400.0;

fn bench_ops(ops: &[Op]) -> Vec<bunko_proto::BenchOp> {
    ops.iter()
        .filter_map(|o| match o {
            Op::Bench(b) => Some(b.clone()),
            _ => None,
        })
        .collect()
}

fn one_bench(ops: &[Op]) -> bunko_proto::BenchOp {
    let b = bench_ops(ops);
    assert_eq!(b.len(), 1, "one benchmark op: {ops:?}");
    b[0].clone()
}

fn on(keys: &[&str], v: Value) -> Value {
    Value::Object(keys.iter().map(|k| (k.to_string(), v.clone())).collect())
}

/// A full search of `row` as this release's processor says it: the first load on
/// `devices`, each trial a width change over the row's own widths, the best one `best`.
fn search(row: &Generation, devices: Value, trials: &[(Value, f64)], best: usize) -> Said {
    let mut widths = on(row.stage_keys(), json!(1));
    for (k, v) in &row.pools.stage_workers {
        widths[k] = json!(v);
    }
    let mut said = Said::new(devices, widths);
    let mut numbers = Vec::new();
    for (i, (workers, pps)) in trials.iter().enumerate() {
        numbers.push(said.trial(
            &format!("trial {i}"),
            Some("fp32"),
            workers.clone(),
            json!({}),
            *pps,
        ));
    }
    said.done(numbers[best], Some("fp32"), "auto-accuracy");
    said
}

/// The same search, its `bench_done` from a processor that predates the evidence check.
fn unverifiable(mut said: Said) -> Said {
    said.done.remove("evidence");
    said
}

fn stored(h: &H, machine: &str, row: &Generation) -> bunko_server::ocr::profiles::RowProfile {
    Profiles::new(&h.storage())
        .row(machine, &row.id, Some(&row.output_affecting()))
        .expect("a profile row")
}

/// A result as an earlier release left it in the machine's profile: `bench` (with the
/// extra fields given), and `pools` an automatic benchmark wrote (marked).
fn earlier_result(h: &H, machine: &str, row: &Generation, bench: Value, pools: Value) {
    let prof = Profiles::new(&h.storage());
    let recipe = row.output_affecting();
    let mut b = json!({"pages_per_second": 0.4, "precision": "fp32"});
    for (k, v) in bench.as_object().unwrap() {
        b[k] = v.clone();
    }
    prof.set_bench(machine, &row.id, b.as_object().unwrap(), Some(&recipe));
    let mut tables = json!({"stage_workers": {}, "queue_capacity": {}, "stage_device": {}});
    for (k, v) in pools.as_object().unwrap() {
        tables[k] = v.clone();
    }
    prof.set_pools(
        machine,
        &row.id,
        tables.as_object().unwrap(),
        Some(&recipe),
        false,
        true,
    );
}

/// Run every volume the machine is given until it has none, then let the session end:
/// the benchmark ops it was sent meanwhile (a refresh starts the moment it is idle).
fn run_out(h: &mut H, p: &mut Proc, mut ops: Vec<Op>) -> Vec<bunko_proto::BenchOp> {
    let mut benches = Vec::new();
    loop {
        benches.extend(bench_ops(&ops));
        let sids = opened(&ops);
        for sid in &sids {
            h.event(p, ready(sid));
        }
        let vols = volumes(&ops);
        if vols.is_empty() && sids.is_empty() {
            break;
        }
        for (sid, claim, archive) in vols {
            let stem = archive.rsplit('/').next().unwrap().trim_end_matches(".cbz");
            h.event(p, started(&sid, &claim, 2));
            h.done(p, &sid, &claim, &format!("{stem}.mokuro"), 2, 1.0);
        }
        ops = p.drain();
        for o in &ops {
            if let Op::CloseSession { sid } = o {
                h.event(p, exit(sid, Some(0)));
            }
        }
        ops.extend(p.drain());
    }
    assert!(h.s.claims.is_empty(), "the machine has nothing out");
    benches
}

/// Rule 1: a result searched under another lane count is searched again, and the widths
/// it found are not used meanwhile; a width the owner set stays.
#[test]
fn a_lanes_change_asks_again_and_drops_the_searched_widths() {
    let mut row = primary();
    row.pools.stage_workers.insert("post".into(), 2);
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let op = one_bench(&p.drain());
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0), (json!({"detect": 2}), 5.0)],
        1,
    );
    h.say(&p, &op, &said);
    assert_eq!(stored(&h, "box", &row).bench.unwrap()["lanes"], 1);
    let spec = h.s.row_spec("box", &row);
    assert_eq!(spec.pools.stage_workers.get("detect"), Some(&2));
    h.at(1.0);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    run_out(&mut h, &mut p, ops);
    // Later the processor comes back with two lanes, and a volume arrives.
    h.at(100.0);
    let mut p = h.connect("box", 2);
    let arrived = h.add("A/V2.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(101.0);
    let ops = p.drain();
    assert!(opened(&ops).is_empty(), "owed: no volume first: {ops:?}");
    let op = one_bench(&ops);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "lanes");
    // Meanwhile: the plan's widths, with the owner's own.
    let spec = h.s.row_spec("box", &row);
    assert_eq!(spec.pools.stage_workers.get("detect"), None, "{spec:?}");
    assert_eq!(spec.pools.stage_workers.get("post"), Some(&2), "{spec:?}");
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0), (json!({"detect": 3}), 5.0)],
        1,
    );
    h.say(&p, &op, &said);
    assert_eq!(stored(&h, "box", &row).bench.unwrap()["lanes"], 2);
    h.at(102.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "current again: {ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    let spec = h.s.row_spec("box", &row);
    assert_eq!(spec.pools.stage_workers.get("detect"), Some(&3));
    // Automatic benchmarks off: no search, and the stored widths stand as today.
    h.s.settings.autobench = false;
    let _ = h.connect("box", 1);
    let spec = h.s.row_spec("box", &row);
    assert_eq!(spec.pools.stage_workers.get("detect"), Some(&3));
}

/// Rule 2: a result made by an older benchmark (no evidence recorded, as 0.8.0-beta.2
/// stored them) is searched again once; its device choice stays until the new result is
/// kept, which then removes it.
#[test]
fn an_older_benchmarks_result_is_asked_again_once_and_its_device_choice_goes() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.add("A/V2.cbz", 2);
    h.at(0.0);
    let day_ago = bunko_sched::py::iso_utc(h.t0 - DAY);
    earlier_result(
        &h,
        "box",
        &row,
        json!({"at": day_ago}),
        json!({"stage_device": {"engine": "cpu"}}),
    );
    let mut p = h.connect_gpu("box", &["fp32"]);
    h.at(1.0);
    let ops = p.drain();
    assert!(opened(&ops).is_empty(), "owed: no volume first: {ops:?}");
    let op = one_bench(&ops);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "evidence");
    // Its stored choice stays in force until a verified result replaces it.
    assert_eq!(
        h.s.row_spec("box", &row).pools.stage_device.get("engine"),
        Some(&"cpu".to_string())
    );
    // The search finds the row's own placement best (the card).
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("gpu:0")),
        &[(json!({}), 14.0)],
        0,
    );
    h.say(&p, &op, &said);
    let after = stored(&h, "box", &row);
    assert_eq!(
        after.bench.unwrap()["evidence"],
        bunko_proto::BENCH_EVIDENCE
    );
    assert!(
        after.pools.is_empty(),
        "the old choice is gone: {:?}",
        after.pools
    );
    assert_eq!(
        h.s.row_spec("box", &row).pools.stage_device.get("engine"),
        None
    );
    // Asked once, not twice.
    h.at(2.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "{ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
}

/// Rule 2, a processor that cannot give the evidence: asked once for its version, the
/// old result stays, and a newer processor is asked again.
#[test]
fn an_unverifiable_answer_is_asked_once_per_processor_version() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let day_ago = bunko_sched::py::iso_utc(h.t0 - DAY);
    earlier_result(
        &h,
        "box",
        &row,
        json!({"at": day_ago}),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    let op = one_bench(&p.drain());
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0)],
        0,
    );
    h.say(&p, &op, &unverifiable(said));
    let after = stored(&h, "box", &row);
    assert_eq!(
        after.evidence_asked,
        Some(json!({"evidence": bunko_proto::BENCH_EVIDENCE, "version": "0.8.0-old"}))
    );
    assert_eq!(after.pools["stage_workers"], json!({"detect": 2}), "kept");
    // Past every backoff: not asked again of this processor; its volumes run.
    h.at(7.0 * 3600.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "not twice: {ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    // The processor updates: asked once more.
    let mut p = h.connect_version("box", 1, "0.8.1-new");
    h.at(7.0 * 3600.0 + 1.0);
    let ops = p.drain();
    assert_eq!(bench_ops(&ops).len(), 1, "{ops:?}");
}

/// Rule 3: an old current result is searched again only on an idle machine: never while
/// a claim is out or work is queued, it holds nothing while it runs, and work arriving
/// cancels it.
#[test]
fn a_refresh_waits_for_idle_holds_nothing_and_gives_way_to_work() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let old = bunko_sched::py::iso_utc(h.t0 - REFRESH_AFTER_SECONDS - DAY);
    earlier_result(
        &h,
        "box",
        &row,
        json!({"at": old, "evidence": bunko_proto::BENCH_EVIDENCE, "lanes": 1}),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "current: it runs at once: {ops:?}");
    // A claim is out: no refresh, however long.
    h.at(2.0 * REFRESH_CHECK_SECONDS);
    assert!(bench_ops(&p.drain()).is_empty());
    let mut benches = run_out(&mut h, &mut p, ops);
    // Idle now: the refresh, which holds nothing.
    let t = 4.0 * REFRESH_CHECK_SECONDS;
    h.at(t);
    benches.extend(bench_ops(&p.drain()));
    assert_eq!(benches.len(), 1, "{benches:?}");
    let op = benches.remove(0);
    let got = h.s.bench_get(&row.id, "box");
    assert_eq!(got["search_reason"], "refresh");
    assert!(!h.s.held("box"), "a refresh holds no queue");
    assert!(h.s.paused_for_benchmark().is_none());
    // Work arrives: the refresh is cancelled and the volume runs.
    let arrived = h.add("B/V1.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(t + 1.0);
    let ops = p.drain();
    assert!(
        ops.iter()
            .any(|o| matches!(o, Op::Cancel { bid: Some(b), .. } if *b == op.bid)),
        "{ops:?}"
    );
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    assert_eq!(h.s.bench_get(&row.id, "box")["state"], "cancelled");
    // Unchanged: the old result is still the one in force.
    assert_eq!(
        h.s.row_spec("box", &row).pools.stage_workers.get("detect"),
        Some(&2)
    );
}

/// Rule 3: an unproven refresh changes nothing; a restart does not ask again at once; a
/// verified one replaces the result, and after another restart nothing is asked.
#[test]
fn a_refresh_keeps_the_old_result_until_a_verified_one_and_survives_a_restart() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let old = bunko_sched::py::iso_utc(h.t0 - REFRESH_AFTER_SECONDS - DAY);
    earlier_result(
        &h,
        "box",
        &row,
        json!({"at": old, "evidence": bunko_proto::BENCH_EVIDENCE, "lanes": 1}),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let mut benches = run_out(&mut h, &mut p, ops);
    h.at(2.0 * REFRESH_CHECK_SECONDS);
    benches.extend(bench_ops(&p.drain()));
    assert_eq!(benches.len(), 1, "{benches:?}");
    let op = benches.remove(0);
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0), (json!({"detect": 3}), 5.0)],
        1,
    );
    h.say(&p, &op, &unverifiable(said));
    let kept = stored(&h, "box", &row);
    assert_eq!(
        kept.bench.as_ref().unwrap()["at"],
        old,
        "unproven: unchanged"
    );
    assert_eq!(kept.pools["stage_workers"], json!({"detect": 2}));
    // A restart forgets the backoff; the profile remembers the ask.
    restart(&mut h);
    let mut p = h.connect("box", 1);
    h.at(3.0 * REFRESH_CHECK_SECONDS);
    assert!(bench_ops(&p.drain()).is_empty(), "not again at once");
    // Past the backoff's first step (10 min after the ask): asked again, and this time
    // verified.
    let ops = idle_to(
        &mut h,
        &mut p,
        3.0 * REFRESH_CHECK_SECONDS,
        2.0 * REFRESH_CHECK_SECONDS + 700.0,
    );
    let op = one_bench(&ops);
    let said = search(
        &row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0), (json!({"detect": 3}), 5.0)],
        1,
    );
    h.say(&p, &op, &said);
    let fresh = stored(&h, "box", &row);
    assert_ne!(fresh.bench.as_ref().unwrap()["at"], old);
    assert_eq!(
        h.s.row_spec("box", &row).pools.stage_workers.get("detect"),
        Some(&3)
    );
    restart(&mut h);
    h.at(3.0 * DAY);
    let mut p = h.connect("box", 1);
    h.at(3.0 * DAY + 2.0 * REFRESH_CHECK_SECONDS);
    assert!(
        bench_ops(&p.drain()).is_empty(),
        "a fresh result is not refreshed"
    );
}

/// The clock moves on to `to` a minute at a time, the processor alive (it says something
/// each minute): what it was sent meanwhile.
fn idle_to(h: &mut H, p: &mut Proc, from: f64, to: f64) -> Vec<Op> {
    let mut ops = Vec::new();
    let mut t = from;
    while t < to {
        t = (t + 60.0).min(to);
        h.s.handle(Msg::Seen { pid: p.pid.clone() });
        h.at(t);
        ops.extend(p.drain());
    }
    ops
}

/// A new scheduler on the same storage and clock: what lives in memory is gone.
fn restart(h: &mut H) {
    let deps = h.s.deps.clone();
    let settings = h.s.settings.clone();
    h.s = bunko_server::ocr::sched::Scheduler::new(deps, settings);
    h.at(h.clock_now() - h.t0);
}

trait ClockNow {
    fn clock_now(&self) -> f64;
}

impl ClockNow for H {
    fn clock_now(&self) -> f64 {
        use bunko_sched::rate::Clock;
        self.clock.time()
    }
}
