//! Searching again (`ocr::sched::search_again`): automatic settings that can no longer
//! be relied on ask for the automatic full search again, by itself: when the machine's
//! lanes changed, when an older benchmark decided them (once per processor version),
//! and, on an idle machine only and at most once a day, when they are old.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use bunko_core::generations::Generation;
use bunko_proto::Op;
use bunko_server::ocr::profiles::Profiles;
use bunko_server::ocr::sched::Msg;
use ocr_common::*;
use serde_json::{Map, Value, json};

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

/// A search with a width trial that wins: detect at `detect`.
fn widths_search(row: &Generation, detect: u32) -> Said {
    search(
        row,
        on(row.device_stage_keys(), json!("cpu")),
        &[(json!({}), 4.0), (json!({"detect": detect}), 5.0)],
        1,
    )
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

/// Automatic settings as an earlier search left them in the machine's profile: `pools`
/// marked automatic with `record` (`{}`: written before a record was kept), and, when
/// given, a `bench` summary.
fn earlier_settings(h: &H, machine: &str, row: &Generation, record: Value, pools: Value) {
    let prof = Profiles::new(&h.storage());
    let recipe = row.output_affecting();
    let bench = json!({"pages_per_second": 0.4, "precision": "fp32"});
    prof.set_bench(machine, &row.id, bench.as_object().unwrap(), Some(&recipe));
    marked(h, machine, row, record, pools);
}

/// Only the marked pools and their record (no `bench`: precision clean-up deleted it).
fn marked(h: &H, machine: &str, row: &Generation, record: Value, pools: Value) {
    let prof = Profiles::new(&h.storage());
    let mut tables = json!({"stage_workers": {}, "queue_capacity": {}, "stage_device": {}});
    for (k, v) in pools.as_object().unwrap() {
        tables[k] = v.clone();
    }
    let record: Map<String, Value> = record.as_object().unwrap().clone();
    prof.set_pools_marked(
        machine,
        &row.id,
        tables.as_object().unwrap(),
        Some(&row.output_affecting()),
        false,
        Some(&record),
    );
}

/// A record as an automatic search of this release on a one-lane machine keeps it,
/// `age` seconds ago.
fn record(h: &H, age: f64) -> Value {
    json!({"evidence": bunko_proto::BENCH_EVIDENCE, "lanes": 1, "at": h.t0 - age})
}

fn detect(h: &H, machine: &str, row: &Generation) -> Option<u32> {
    h.s.row_spec(machine, row)
        .pools
        .stage_workers
        .get("detect")
        .copied()
}

/// Run every volume the machine is given until it has none, then let the session end:
/// the benchmark ops it was sent meanwhile.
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

/// Rule 1: settings searched under another lane count are searched again, and the
/// widths found are not used meanwhile (nor shown as in force); a width the owner set
/// stays.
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
    h.say(&p, &op, &widths_search(&row, 2));
    assert_eq!(stored(&h, "box", &row).auto_search["lanes"], 1);
    assert_eq!(detect(&h, "box", &row), Some(2));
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
    h.say(&p, &op, &widths_search(&row, 3));
    assert_eq!(stored(&h, "box", &row).auto_search["lanes"], 2);
    h.at(102.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "current again: {ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    assert_eq!(detect(&h, "box", &row), Some(3));
    // Automatic benchmarks off: no search, and the stored widths stand as today.
    h.s.settings.autobench = false;
    let _ = h.connect("box", 1);
    assert_eq!(detect(&h, "box", &row), Some(3));
}

/// Rule 1 on the admin page: where the marked widths are left out, the tables shown
/// (what the editor saves back) are the ones in force.
#[test]
fn the_admin_page_shows_the_tables_in_force_after_a_lanes_change() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.at(0.0);
    marked(
        &h,
        "box",
        &row,
        record(&h, DAY),
        json!({"stage_workers": {"detect": 2}, "stage_device": {"engine": "cpu"}}),
    );
    let _p = h.connect("box", 2);
    let left = h.s.widths_left_out_on(&row);
    assert!(left.contains("box"), "{left:?}");
    let _p = h.connect("box", 1);
    assert!(h.s.widths_left_out_on(&row).is_empty());
}

/// A completed search does not stop the next one owed for a new reason: the machine
/// comes back with other lanes while the scan is still going.
#[test]
fn a_lanes_change_during_a_scan_asks_again_after_a_completed_search() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &widths_search(&row, 2));
    h.at(1.0);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    // At once, the scan not over: it comes back with two lanes.
    let mut p = h.connect("box", 2);
    h.at(2.0);
    let ops = p.drain();
    assert_eq!(
        bench_ops(&ops).len(),
        1,
        "asked again for the new lanes: {ops:?}"
    );
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "lanes");
}

/// Rule 2: settings an older benchmark decided (marked, no record, as 0.8.0-beta.2 left
/// them) are searched again once; the device choice stays until the new result is
/// kept, which then removes it.
#[test]
fn an_older_benchmarks_result_is_asked_again_once_and_its_device_choice_goes() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.add("A/V2.cbz", 2);
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        json!({}),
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
    assert_eq!(after.auto_search["evidence"], bunko_proto::BENCH_EVIDENCE);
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

/// Rule 2 through precision clean-up: marked settings whose `bench` is gone still owe
/// the search (the obligation is in their record, not in the summary).
#[test]
fn marked_settings_without_a_summary_are_still_owed() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    marked(
        &h,
        "box",
        &row,
        json!({}),
        json!({"stage_device": {"engine": "cpu"}}),
    );
    assert!(stored(&h, "box", &row).bench.is_none());
    let mut p = h.connect("box", 1);
    h.at(1.0);
    let ops = p.drain();
    assert!(opened(&ops).is_empty(), "{ops:?}");
    one_bench(&ops);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "evidence");
}

/// A verified benchmark by hand leaves the automatic settings' record as it is: it
/// cannot make old automatic settings current.
#[test]
fn a_benchmark_by_hand_does_not_make_automatic_settings_current() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    marked(
        &h,
        "box",
        &row,
        json!({}),
        json!({"stage_device": {"engine": "cpu"}}),
    );
    // Automatic benchmarks off for now: the volume runs.
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    run_out(&mut h, &mut p, ops);
    h.at(1.0);
    let req = bunko_server::ocr::sched::BenchRequest {
        key: row.id.clone(),
        processor: "box".into(),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(2.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &widths_search(&row, 2));
    let after = stored(&h, "box", &row);
    assert!(after.bench.is_some(), "the result is kept");
    assert!(after.auto_search.is_empty(), "{:?}", after.auto_search);
    // Automatic benchmarks on, a volume arrives: the automatic search is still owed.
    h.s.settings.autobench = true;
    let arrived = h.add("A/V2.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(40.0);
    let ops = p.drain();
    assert!(opened(&ops).is_empty(), "{ops:?}");
    one_bench(&ops);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "evidence");
}

/// Rule 2, a processor that cannot give the evidence: after its unverified answer it is
/// not asked again (even after a restart, with work waiting), the old settings stay,
/// and a newer processor is asked again.
#[test]
fn an_unverifiable_answer_is_asked_once_per_processor_version() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        json!({}),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &unverifiable(widths_search(&row, 3)));
    let after = stored(&h, "box", &row);
    assert_eq!(
        after.evidence_asked,
        Some(json!({"evidence": bunko_proto::BENCH_EVIDENCE, "version": "0.8.0-old"}))
    );
    assert_eq!(after.pools["stage_workers"], json!({"detect": 2}), "kept");
    // Past every backoff, on a new scheduler: the same version is asked nothing; its
    // volumes run.
    h.at(7.0 * 3600.0);
    restart(&mut h);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(7.0 * 3600.0 + 1.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "not twice: {ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    // The processor updates: asked once more.
    let mut p = h.connect_version("box", 1, "0.8.1-new");
    h.at(7.0 * 3600.0 + 2.0);
    let ops = p.drain();
    assert_eq!(bench_ops(&ops).len(), 1, "{ops:?}");
}

/// The same search answered at older evidence than this server asks for (a processor
/// that can give version 1 only).
fn older_evidence(mut said: Said) -> Said {
    said.done
        .insert("evidence".into(), json!(bunko_proto::BENCH_EVIDENCE - 1));
    said
}

/// An older processor's answer to a first search (no settings stored yet) is shown and
/// not kept, and it is no failure: no backoff, no retry. Nothing more is asked of that
/// processor version while its volumes run untuned, past every backoff and across
/// reconnects; a benchmark by hand still runs. One attempt per server start; another
/// processor version is asked again.
#[test]
fn an_older_processors_answer_is_no_failure_and_nothing_more_is_asked_of_it() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &older_evidence(widths_search(&row, 3)));
    let got = h.s.bench_get(&row.id, "box");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert!(
        got["reason"]
            .as_str()
            .is_some_and(|r| r.contains("update the processor")),
        "{got:#}"
    );
    assert!(
        h.s.autobench.failed.is_empty(),
        "no failure: {:?}",
        h.s.autobench.failed
    );
    assert!(h.s.evidence_unavailable("box"));
    assert_eq!(h.s.autobench_kind(&p.pid, &row), None);
    // Its volumes run untuned.
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "{ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    // Past every backoff, back after a dropped connection: asked nothing.
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    h.at(7.0 * 3600.0);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(7.0 * 3600.0 + 1.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "asked again: {ops:?}");
    assert_eq!(h.s.autobench_kind(&p.pid, &row), None);
    // A new server start remembers nothing: one attempt more, then the same.
    restart(&mut h);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(7.0 * 3600.0 + 2.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &older_evidence(widths_search(&row, 3)));
    assert!(h.s.autobench.failed.is_empty());
    assert_eq!(h.s.autobench_kind(&p.pid, &row), None);
    // By hand it still runs (its result is shown, not kept).
    let req = bunko_server::ocr::sched::BenchRequest {
        key: row.id.clone(),
        processor: "box".into(),
        ..Default::default()
    };
    h.s.bench_enqueue(req)
        .expect("a benchmark by hand is queued");
    // The processor updates: asked again.
    let p = h.connect_version("box", 1, "0.8.1-new");
    assert!(!h.s.evidence_unavailable("box"));
    assert_eq!(h.s.autobench_kind(&p.pid, &row), Some("full"));
}

/// The older processor's answer gates every automatic search on its machine, whatever
/// the pair would be owed: a second row with settings already stored (here a search
/// its balanced pick needs) is asked nothing either, until the processor registers with
/// another version.
#[test]
fn an_older_processor_is_asked_nothing_for_any_row() {
    let mut hayai = primary();
    hayai.id = "g-2".into();
    hayai.engine = "hayai-nova".into();
    hayai.precision = "auto-balanced".into();
    let row = primary();
    let mut h = harness(vec![row.clone(), hayai.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let catalog = json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    });
    let host = |v: &str| json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda", "version": v});
    // Settings stored for the hayai row, with no pick.
    let prof = Profiles::new(&h.storage());
    let bench = json!({"pages_per_second": 2.0});
    prof.set_bench(
        "box",
        &hayai.id,
        bench.as_object().unwrap(),
        Some(&hayai.output_affecting()),
    );
    marked(&h, "box", &hayai, record(&h, 0.0), json!({}));
    let mut p = h.connect_host("box", 1, catalog.clone(), host("0.8.0-old"));
    let owed = h.s.autobench_kind(&p.pid, &hayai);
    assert!(owed.is_some(), "the stored settings owe a search");
    h.at(1.0);
    // Whichever search it is sent first, answered at older evidence.
    let op = one_bench(&p.drain());
    let asked = if op.spec.engine == hayai.engine {
        &hayai
    } else {
        &row
    };
    h.say(&p, &op, &older_evidence(widths_search(asked, 3)));
    assert!(h.s.evidence_unavailable("box"));
    assert_eq!(h.s.autobench_kind(&p.pid, &hayai), None);
    assert_eq!(h.s.autobench_kind(&p.pid, &row), None);
    let p = h.connect_host("box", 1, catalog, host("0.8.1-new"));
    assert_eq!(h.s.autobench_kind(&p.pid, &hayai), owed);
}

/// A failed automatic search, then its retry answered at older evidence: the row's
/// unpicked mode says it waits for a processor update, not that its benchmark
/// failed (no retry is asked of that version).
#[test]
fn an_update_needed_wins_over_an_earlier_failure_on_the_row() {
    let mut hayai = primary();
    hayai.engine = "hayai-nova".into();
    hayai.precision = "auto-balanced".into();
    let mut h = harness(vec![hayai.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let catalog = json!({
        "engines": ocr_common::ENGINES,
        "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"},
                    {"id": "gpu:0", "label": "GPU 0", "formats": ["fp32", "fp16"], "provider": "cuda", "arch": "sm_89"}],
        "engine_revisions": ocr_common::current_revisions(ocr_common::ENGINES),
    });
    let host = json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda", "version": "0.8.0-old"});
    let mut p = h.connect_host("box", 1, catalog, host);
    h.at(1.0);
    let op = one_bench(&p.drain());
    h.event(
        &p,
        bunko_proto::Event::Fatal {
            sid: op.bid.clone(),
            error: "could not load".into(),
        },
    );
    h.event(&p, exit(&op.bid, Some(1)));
    assert_eq!(h.s.autobench.failed.len(), 1);
    // The mode a benchmark picks for (auto-speed among this GPU's formats), unpicked.
    let mode = |h: &H| h.s.precision_on(&hayai)["box"]["auto-speed"]["bench"].clone();
    assert_eq!(mode(&h), "failed");
    // Its volumes run meanwhile; past the backoff, with a new volume, it is asked again.
    h.at(2.0);
    let ops = p.drain();
    assert!(run_out(&mut h, &mut p, ops).is_empty());
    h.at(bunko_server::ocr::sched::AUTOBENCH_RETRY_SECONDS + 10.0);
    let arrived = h.add("A/V3.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    let op = one_bench(&p.drain());
    h.say(&p, &op, &older_evidence(widths_search(&hayai, 3)));
    assert!(h.s.evidence_unavailable("box"));
    assert_eq!(
        h.s.autobench.failed.len(),
        1,
        "the failure is still on record"
    );
    assert_eq!(mode(&h), "update_needed");
}

/// The older answer is a fact about the machine and its processor version, whatever
/// recipe it measured: a benchmark by hand of an unsaved edit of the saved row, and an
/// automatic search whose row was saved with another recipe while it ran, both record
/// it. The automatic one is no failure either. Nothing of either is kept.
#[test]
fn an_older_answer_to_an_edited_recipe_still_marks_the_version() {
    let edit = |row: &Generation| {
        let mut b = row.clone();
        b.engine = "paddle-manga".into();
        b
    };
    // By hand, an unsaved edit under the saved id.
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    p.drain();
    let req = bunko_server::ocr::sched::BenchRequest {
        key: row.id.clone(),
        spec: Some(edit(&row).to_value()),
        processor: "box".into(),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("queued");
    h.at(2.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &older_evidence(widths_search(&edit(&row), 3)));
    let got = h.s.bench_get(&row.id, "box");
    assert_eq!(got["outcome"], "unverified", "{got:#}");
    assert!(h.s.evidence_unavailable("box"), "by hand, unsaved edit");

    // Automatically, the row saved with another recipe while its search ran.
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    let op = one_bench(&p.drain());
    h.s.settings.rows[0] = edit(&row);
    h.say(&p, &op, &older_evidence(widths_search(&row, 3)));
    assert!(
        h.s.evidence_unavailable("box"),
        "automatic, recipe saved meanwhile"
    );
    assert!(
        h.s.autobench.failed.is_empty(),
        "no failure: {:?}",
        h.s.autobench.failed
    );
    assert_eq!(h.s.autobench_kind(&p.pid, &edit(&row)), None);
}

/// The once-per-version guard holds whatever the reason: an unverified answer to a
/// lanes search stops further searches of that version too; the old widths stay left
/// out.
#[test]
fn an_unverifiable_answer_to_a_lanes_search_is_not_asked_again() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect_version("box", 2, "0.8.0-old");
    h.at(1.0);
    let op = one_bench(&p.drain());
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "lanes");
    h.say(&p, &op, &unverifiable(widths_search(&row, 3)));
    h.at(7.0 * 3600.0);
    restart(&mut h);
    let mut p = h.connect_version("box", 2, "0.8.0-old");
    h.at(7.0 * 3600.0 + 1.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "not again: {ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    assert_eq!(detect(&h, "box", &row), None, "the old widths stay out");
}

/// Rule 3: settings 31 days old are searched again once the machine is idle (never
/// while a claim is out), as the ordinary automatic search: it holds the machine's
/// queue, and work arriving meanwhile waits for it. Settings 29 days old are not.
#[test]
fn a_refresh_is_the_automatic_search_asked_when_idle_and_old() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 29.0 * DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "current: it runs at once: {ops:?}");
    let mut benches = run_out(&mut h, &mut p, ops);
    // Idle, 29 days old: nothing.
    benches.extend(bench_ops(&idle_to(&mut h, &mut p, 0.0, 300.0)));
    assert!(benches.is_empty(), "{benches:?}");
    // 31 days old, and a volume arrives: it runs first, and while its claim is out no
    // refresh is asked.
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 31.0 * DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let arrived = h.add("A/V2.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(301.0);
    let ops = p.drain();
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
    let busy = idle_to(&mut h, &mut p, 301.0, 420.0);
    assert!(bench_ops(&busy).is_empty(), "{busy:?}");
    assert_eq!(
        h.s.bench_get(&row.id, "box")["state"],
        "idle",
        "nothing queued"
    );
    assert!(!h.s.held("box"));
    let mut ops = ops;
    ops.extend(busy);
    // Idle again: the refresh.
    let mut benches = run_out(&mut h, &mut p, ops);
    benches.extend(bench_ops(&idle_to(&mut h, &mut p, 420.0, 540.0)));
    assert_eq!(benches.len(), 1, "{benches:?}");
    let op = benches.remove(0);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "refresh");
    assert!(
        h.s.held("box"),
        "it holds the queue as any automatic search"
    );
    // Work arrives: it waits for the search; nothing is cancelled.
    let arrived = h.add("B/V1.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    h.at(541.0);
    let ops = p.drain();
    assert!(opened(&ops).is_empty(), "{ops:?}");
    assert!(
        !ops.iter().any(|o| matches!(o, Op::Cancel { .. })),
        "{ops:?}"
    );
    // The old settings are in force until a verified result replaces them.
    assert_eq!(detect(&h, "box", &row), Some(2));
    h.say(&p, &op, &widths_search(&row, 3));
    assert_eq!(detect(&h, "box", &row), Some(3));
    h.at(542.0);
    assert_eq!(opened(&p.drain()).len(), 1, "the volume runs after it");
}

/// Rule 3: no refresh while another row on the machine is backing off from a failed
/// search (it still owes one).
#[test]
fn no_refresh_while_another_row_backs_off_from_its_search() {
    let row = primary();
    let other = layer("g-2", "fast");
    let mut h = harness(vec![row.clone(), other.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 31.0 * DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let mut benches = run_out(&mut h, &mut p, ops);
    assert_eq!(
        benches.len(),
        1,
        "the other row's first search: {benches:?}"
    );
    let op = benches.remove(0);
    assert_eq!(h.s.bench_get(&other.id, "box")["state"], "running");
    h.say(&p, &op, &unverifiable(widths_search(&other, 2)));
    let ops = p.drain();
    run_out(&mut h, &mut p, ops);
    // Within its backoff, idle: no refresh of the first row.
    let ops = idle_to(&mut h, &mut p, 0.0, 300.0);
    assert!(bench_ops(&ops).is_empty(), "{:?}", bench_ops(&ops));
    assert_eq!(h.s.bench_get(&row.id, "box")["state"], "idle");
}

/// Rule 3, not more than once a day: a refresh cut short by a restart changes nothing
/// and is not asked again before a day has passed; then it is, and a verified result
/// makes the settings current. An unverified answer to it is not asked again of that
/// processor version.
#[test]
fn a_refresh_is_asked_at_most_once_a_day() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 31.0 * DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let mut benches = run_out(&mut h, &mut p, ops);
    benches.extend(bench_ops(&idle_to(&mut h, &mut p, 0.0, 120.0)));
    assert_eq!(benches.len(), 1, "{benches:?}");
    // The server restarts while it runs: nothing was kept.
    restart(&mut h);
    let kept = stored(&h, "box", &row);
    assert_eq!(
        kept.pools["stage_workers"],
        json!({"detect": 2}),
        "unchanged"
    );
    let mut p = h.connect("box", 1);
    let ops = idle_to(&mut h, &mut p, 120.0, 0.9 * DAY);
    assert!(
        bench_ops(&ops).is_empty(),
        "not within the day: {:?}",
        bench_ops(&ops)
    );
    let op = one_bench(&idle_to(&mut h, &mut p, 0.9 * DAY, 1.0 * DAY + 600.0));
    h.say(&p, &op, &widths_search(&row, 3));
    assert_eq!(detect(&h, "box", &row), Some(3));
    restart(&mut h);
    let mut p = h.connect("box", 1);
    let ops = idle_to(&mut h, &mut p, 1.0 * DAY + 600.0, 3.0 * DAY);
    assert!(
        bench_ops(&ops).is_empty(),
        "fresh settings are not refreshed"
    );
    // Thirty-one days old, its answer unverified: not asked again of this version.
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 31.0 * DAY),
        json!({"stage_workers": {"detect": 3}}),
    );
    let t = 3.0 * DAY;
    let op = one_bench(&idle_to(&mut h, &mut p, t, t + 120.0));
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "refresh");
    h.say(&p, &op, &unverifiable(widths_search(&row, 4)));
    let ops = idle_to(&mut h, &mut p, t + 120.0, t + 3.0 * DAY);
    assert!(bench_ops(&ops).is_empty(), "{:?}", bench_ops(&ops));
    assert_eq!(detect(&h, "box", &row), Some(3));
}

/// The row's own width on that machine, as a session there opens with it.
fn width(h: &H, machine: &str, row: &Generation, stage: &str) -> Option<u32> {
    h.s.row_spec(machine, row)
        .pools
        .stage_workers
        .get(stage)
        .copied()
}

/// A value set on the row wins over an automatically found one, key by key, on a
/// processor and on this server; the automatic values the row does not set stay.
#[test]
fn a_width_set_on_the_row_wins_over_an_automatic_table() {
    let mut row = primary();
    row.pools.stage_workers.insert("detect".into(), 3);
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.at(0.0);
    for machine in ["box", bunko_server::ocr::profiles::LOCAL_PROFILE] {
        marked(
            &h,
            machine,
            &row,
            record(&h, DAY),
            json!({"stage_workers": {"detect": 2, "post": 2}}),
        );
    }
    let _p = h.connect("box", 1);
    for machine in ["box", "local"] {
        assert_eq!(width(&h, machine, &row, "detect"), Some(3), "{machine}");
        assert_eq!(width(&h, machine, &row, "post"), Some(2), "{machine}");
    }
    // A field cleared on the row is no value set: the automatic one applies.
    let mut cleared = row.clone();
    cleared.pools.stage_workers.remove("detect");
    assert_eq!(width(&h, "box", &cleared, "detect"), Some(2));
}

/// An edit of the row made while the automatic search runs wins once its result is
/// stored.
#[test]
fn an_edit_made_while_a_search_runs_wins_after_its_result_is_stored() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    h.at(0.0);
    let op = one_bench(&p.drain());
    // Meanwhile the owner sets detect on the row.
    h.s.settings.rows[0]
        .pools
        .stage_workers
        .insert("detect".into(), 5);
    let edited = h.s.settings.rows[0].clone();
    h.say(&p, &op, &widths_search(&row, 2));
    let after = stored(&h, "box", &row);
    assert!(after.autobench);
    assert_eq!(
        after.pools["stage_workers"]["detect"], 2,
        "the result is stored"
    );
    assert_eq!(
        width(&h, "box", &edited, "detect"),
        Some(5),
        "the edit is in force"
    );
}

/// Somebody's "Save for" (an unmarked table) still wins whole, and with automatic
/// benchmarks off, or with no marker, the tables are exactly trunk's.
#[test]
fn unmarked_tables_and_autobench_off_keep_the_whole_table_rule() {
    use bunko_server::ocr::profiles::{machine_pools, runner_pools};
    let mut row = primary();
    row.pools.stage_workers.insert("detect".into(), 3);
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.at(0.0);
    let prof = Profiles::new(&h.storage());
    let saved = json!({"stage_workers": {"post": 2}, "queue_capacity": {}, "stage_device": {}});
    prof.set_pools(
        "box",
        &row.id,
        saved.as_object().unwrap(),
        Some(&row.output_affecting()),
        false,
        false,
    );
    let _p = h.connect("box", 1);
    assert_eq!(
        width(&h, "box", &row, "detect"),
        None,
        "the saved table wins whole"
    );
    let trunk = |stored: &Value| {
        runner_pools(&machine_pools(
            stored.as_object().unwrap(),
            &row.pools.to_value(),
        ))
    };
    assert_eq!(h.s.machine_row_pools("box", &row), trunk(&saved));
    // Marked, automatic benchmarks off: trunk's whole-table rule.
    marked(
        &h,
        "box",
        &row,
        record(&h, DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    h.s.settings.autobench = false;
    let marked_tables =
        json!({"stage_workers": {"detect": 2}, "queue_capacity": {}, "stage_device": {}});
    assert_eq!(h.s.machine_row_pools("box", &row), trunk(&marked_tables));
    assert_eq!(width(&h, "box", &row, "detect"), Some(2));
}

/// The row pins a stage to another device than the automatic search placed it on: the
/// widths found for the old placement are not sent with the new one.
#[test]
fn a_device_set_on_the_row_drops_widths_found_for_another_device() {
    let mut row = primary();
    row.pools
        .stage_device
        .insert("engine".into(), "gpu:0".into());
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.at(0.0);
    marked(
        &h,
        "box",
        &row,
        record(&h, DAY),
        json!({
            "stage_device": {"engine": "cpu", "detect": "cpu"},
            "stage_workers": {"engine": 20, "detect": 4},
            "queue_capacity": {"engine": 9}
        }),
    );
    let _p = h.connect_gpu("box", &["fp32"]);
    let spec = h.s.row_spec("box", &row);
    assert_eq!(
        spec.pools.stage_device.get("engine").map(String::as_str),
        Some("gpu:0")
    );
    assert!(spec.pools.stage_workers.is_empty(), "{spec:?}");
    assert!(spec.pools.queue_capacity.is_empty(), "{spec:?}");
    // On the device the search chose, its widths apply.
    let mut same = row.clone();
    same.pools
        .stage_device
        .insert("engine".into(), "cpu".into());
    let spec = h.s.row_spec("box", &same);
    assert_eq!(spec.pools.stage_workers.get("engine"), Some(&20));
}

/// The once-per-version answer holds for a marked pair even with no summary and no
/// pools left (a winner equal to the row, its summary cleaned up): no full search.
#[test]
fn the_once_per_version_answer_holds_with_nothing_else_stored() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    marked(&h, "box", &row, record(&h, DAY), json!({}));
    Profiles::new(&h.storage()).set_marked_row_value(
        "box",
        &row.id,
        &row.output_affecting(),
        "evidence_asked",
        json!({"evidence": bunko_proto::BENCH_EVIDENCE, "version": "0.8.0-old"}),
    );
    let after = stored(&h, "box", &row);
    assert!(after.bench.is_none() && after.pools.is_empty(), "{after:?}");
    let mut p = h.connect_version("box", 1, "0.8.0-old");
    h.at(1.0);
    let ops = p.drain();
    assert!(bench_ops(&ops).is_empty(), "{ops:?}");
    assert_eq!(opened(&ops).len(), 1, "{ops:?}");
}

/// A refresh discarded for good while parked (cancelled, or its machine away past the
/// park) is no longer owed: back the same day, the machine runs its volumes.
#[test]
fn a_discarded_parked_refresh_is_not_owed_again() {
    for expire in [false, true] {
        let row = primary();
        let mut h = harness(vec![row.clone()]);
        h.s.settings.autobench = true;
        h.add("A/V1.cbz", 2);
        h.at(0.0);
        earlier_settings(
            &h,
            "box",
            &row,
            record(&h, 31.0 * DAY),
            json!({"stage_workers": {"detect": 2}}),
        );
        let mut p = h.connect("box", 1);
        let ops = p.drain();
        let mut benches = run_out(&mut h, &mut p, ops);
        benches.extend(bench_ops(&idle_to(&mut h, &mut p, 0.0, 120.0)));
        assert_eq!(benches.len(), 1, "{benches:?}");
        h.s.handle(Msg::Drop {
            pid: p.pid.clone(),
            reason: "the socket closed".into(),
        });
        assert_eq!(h.s.bench_get(&row.id, "box")["waiting_for_machine"], true);
        let back = if expire {
            h.at(1200.0);
            1200.0
        } else {
            h.s.bench_cancel(&row.id, "box").expect("cancelled");
            121.0
        };
        assert!(h.s.bench.parked.is_empty(), "expire={expire}");
        let arrived = h.add("B/V1.cbz", 2);
        h.s.handle(Msg::ArchiveArrived(arrived));
        let mut p = h.connect("box", 1);
        h.at(back + 1.0);
        let ops = p.drain();
        assert!(bench_ops(&ops).is_empty(), "expire={expire}: {ops:?}");
        assert_eq!(opened(&ops).len(), 1, "expire={expire}: {ops:?}");
    }
}

/// On a processor that offers quick estimates, an idle refresh is the full search
/// itself: no estimate first.
#[test]
fn a_refresh_sends_the_full_search_even_where_estimates_are_offered() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    earlier_settings(
        &h,
        "box",
        &row,
        record(&h, 31.0 * DAY),
        json!({"stage_workers": {"detect": 2}}),
    );
    let catalog = json!({"engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": current_revisions(ENGINES)});
    let host = json!({"cpu": "Test CPU (8 cores)", "backend": "cpu",
        "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
    let mut p = h.connect_host("box", 1, catalog, host);
    let ops = p.drain();
    let mut benches = run_out(&mut h, &mut p, ops);
    benches.extend(bench_ops(&idle_to(&mut h, &mut p, 0.0, 120.0)));
    assert_eq!(benches.len(), 1, "{benches:?}");
    assert_eq!(benches[0].mode, None, "{:?}", benches[0]);
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "refresh");
}

/// A run restored after a reconnect asks for the machine as it came back: a later lane
/// change in the same scan is asked for again.
#[test]
fn a_restored_run_is_stamped_with_the_lanes_it_came_back_with() {
    let row = primary();
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let p = h.connect("box", 1);
    h.at(0.0);
    let mut p = p;
    one_bench(&p.drain());
    // It drops off and comes back with two lanes: the parked run is sent again.
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "the socket closed".into(),
    });
    let mut p = h.connect("box", 2);
    h.at(1.0);
    let op = one_bench(&p.drain());
    h.say(&p, &op, &widths_search(&row, 2));
    assert_eq!(stored(&h, "box", &row).auto_search["lanes"], 2);
    // Back to one lane, the scan still going: asked again.
    let mut p = h.connect("box", 1);
    h.at(2.0);
    let ops = p.drain();
    assert_eq!(bench_ops(&ops).len(), 1, "{ops:?}");
    assert_eq!(h.s.bench_get(&row.id, "box")["search_reason"], "lanes");
}

/// The device guard is conservative: the row sets a device for a stage the automatic
/// table names no device for, so none of its widths or queue sizes are used; its
/// device choice for the other stage still is.
#[test]
fn a_device_set_for_a_stage_the_automatic_table_does_not_name_drops_its_widths() {
    let mut row = primary();
    row.pools.stage_device.insert("detect".into(), "cpu".into());
    let mut h = harness(vec![row.clone()]);
    h.s.settings.autobench = true;
    h.at(0.0);
    marked(
        &h,
        "box",
        &row,
        record(&h, DAY),
        json!({
            "stage_device": {"engine": "cpu"},
            "stage_workers": {"engine": 2, "detect": 4},
            "queue_capacity": {"detect": 9}
        }),
    );
    let _p = h.connect_gpu("box", &["fp32"]);
    let spec = h.s.row_spec("box", &row);
    assert!(spec.pools.stage_workers.is_empty(), "{spec:?}");
    assert!(spec.pools.queue_capacity.is_empty(), "{spec:?}");
    assert_eq!(
        spec.pools.stage_device.get("engine").map(String::as_str),
        Some("cpu")
    );
    assert_eq!(
        spec.pools.stage_device.get("detect").map(String::as_str),
        Some("cpu")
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
