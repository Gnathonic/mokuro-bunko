//! The order generations run in (`ocr::sched::run_order`): an active preset's layers
//! run fastest first once every one of them is measured, from one snapshot of measured
//! rates; the configuration, the files and the reader keep the configured order.
//!
//! Driven like the rest of the scheduler: a manual clock, inline helper work, fake
//! processors on channels. Rates are written where the scheduler reads them (each
//! machine's profile), except where a test proves a real benchmark writes them.

// Fixtures are set up and checked with std::fs on purpose.
#![allow(clippy::disallowed_methods)]

mod ocr_common;

use std::collections::HashSet;

use bunko_core::generations::Generation;
use bunko_core::presets::{self, RunOrderReason};
use bunko_proto::Op;
use bunko_server::admin::ocr::RateBasis;
use bunko_server::ocr::profiles::profile_key;
use bunko_server::ocr::sched::bench_verify::VERIFIED_BY;
use bunko_server::ocr::sched::{Msg, Scheduler};
use bunko_server::ocr::types::Job;
use ocr_common::*;
use serde_json::{Value, json};

/// A legacy two-layer preset the harness's processors run: hayai-nova (g-1, the
/// primary) and ppocr-manga (g-2).
const PAIR: &str = "light-pair";

fn pair() -> Vec<Generation> {
    vec![
        primary(),
        presets::layer_row("ppocr-manga", "g-2", "ppocr-manga", false),
    ]
}

fn pair_harness() -> H {
    let mut h = harness(pair());
    assert!(presets::list_matches(
        presets::preset(PAIR).unwrap(),
        &h.s.settings.rows
    ));
    h.run(|s| s.set_preset(PAIR.into()));
    h
}

/// A benchmark of row `id` on `machine` as a proven, complete result of this release is
/// stored, at `pps` pages a second; `spoil` changes it before it is written.
fn bench_with(h: &mut H, machine: &str, id: &str, pps: f64, spoil: fn(&mut Value)) {
    let (machine, id) = (machine.to_string(), id.to_string());
    h.run(move |s| {
        let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
        let mut bench = json!({
            "pages_per_second": pps,
            "precision": "fp32",
            "verified_by": VERIFIED_BY,
            "outcome": "complete",
            "hardware": s.bench_hardware(&machine),
            "at": "2026-12-01T00:00:00Z",
        });
        spoil(&mut bench);
        s.profiles.set_bench(
            profile_key(&machine),
            &id,
            bench.as_object().unwrap(),
            Some(&row.output_affecting()),
        );
        s.run_order_changed();
    });
}

fn bench(h: &mut H, machine: &str, id: &str, pps: f64) {
    bench_with(h, machine, id, pps, |_| {});
}

fn order(h: &H) -> (Vec<String>, RunOrderReason) {
    (h.s.run_order.ids.clone(), h.s.run_order_reason())
}

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The rate of `id` on `machine` in the snapshot, with its basis.
fn rate_of(s: &Scheduler, machine: &str, id: &str) -> Option<(f64, RateBasis)> {
    s.rate_snapshot()
        .iter()
        .find(|m| m.machine == machine)
        .and_then(|m| m.rates.get(id))
        .map(|r| (r.pages_per_second, r.basis))
}

/// `(generation id, archive)` of the jobs as the queue would offer them now.
fn queue(h: &mut H) -> Vec<(String, String)> {
    h.s.candidates(&HashSet::new(), false)
        .iter()
        .map(|j| (j.gid.to_string(), j.rel.to_string()))
        .collect()
}

fn jobs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(g, r)| (g.to_string(), r.to_string()))
        .collect()
}

/// The primary at 1 page a second, the other layer at 2: the configured order while
/// only one is measured, fastest first with both; a second machine taking the primary's
/// total above 2 puts it first again; a tie keeps the configured order.
#[test]
fn a_preset_runs_fastest_first_once_every_layer_is_measured() {
    let mut h = pair_harness();
    h.at(0.0);
    let _box = h.connect("box", 1);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
    bench(&mut h, "box", "g-1", 1.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert_eq!(
        h.s.order_rank(),
        [
            ("g-2", 0),
            ("g-2\u{1}upgrade", 1),
            ("g-1", 2),
            ("g-1\u{1}upgrade", 3)
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), *v))
        .collect(),
        "each generation's upgrades stay right after its missing files"
    );
    let _attic = h.connect("attic", 1);
    bench(&mut h, "attic", "g-1", 1.5);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    bench(&mut h, "attic", "g-1", 1.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    assert_eq!(
        rate_of(&h.s, "box", "g-1"),
        Some((1.0, RateBasis::Benchmark))
    );
}

/// Custom, or a list that no longer holds its preset, runs as configured whatever is
/// measured; switching changes no row.
#[test]
fn custom_runs_as_configured() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    let rows = h.s.settings.rows.clone();
    h.run(|s| s.set_preset(presets::CUSTOM.into()));
    assert_eq!(
        order(&h),
        (ids(&["g-1", "g-2"]), RunOrderReason::Configured)
    );
    assert_eq!(h.s.settings.rows, rows);
    h.run(|s| s.set_preset(PAIR.into()));
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    // A third row added by hand: the list is no preset's any more.
    let mut more = rows.clone();
    more.push(layer("g-3", "extra"));
    let mut settings = h.s.settings.clone();
    settings.rows = more;
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    assert_eq!(
        order(&h),
        (ids(&["g-1", "g-2", "g-3"]), RunOrderReason::Configured)
    );
}

/// Only a confirmed benchmark counts as one: proven by this release's rules, complete,
/// of the row's recipe and mode, on the machine as it is. Anything else is no rate (and
/// a row with no rate keeps the order configured).
#[test]
fn only_a_confirmed_benchmark_is_a_rate() {
    type Spoil = (&'static str, fn(&mut Value));
    let spoiled: [Spoil; 7] = [
        ("an older release's result", |b| {
            b.as_object_mut().unwrap().remove("verified_by");
        }),
        ("other rules", |b| b["verified_by"] = json!(VERIFIED_BY + 1)),
        ("an incomplete search", |b| {
            b["outcome"] = json!("incomplete")
        }),
        ("an estimate", |b| b["outcome"] = json!("estimate")),
        ("no outcome", |b| {
            b.as_object_mut().unwrap().remove("outcome");
        }),
        ("other hardware", |b| {
            b["hardware"]["host"]["gpu"] = json!("Another GPU")
        }),
        ("another precision mode", |b| {
            b["precision_mode"] = json!("auto-speed")
        }),
    ];
    for (what, spoil) in spoiled {
        // On hayai-nova (g-1), whose precision mode a result is judged by.
        let mut h = pair_harness();
        h.at(0.0);
        let _p = h.connect("box", 1);
        bench(&mut h, "box", "g-2", 2.0);
        bench_with(&mut h, "box", "g-1", 1.0, spoil);
        assert_eq!(rate_of(&h.s, "box", "g-1"), None, "{what}");
        assert_eq!(
            order(&h),
            (ids(&["g-1", "g-2"]), RunOrderReason::Waiting),
            "{what}"
        );
    }
    // A broken rate is no rate.
    for pps in [0.0, -1.0] {
        let mut h = pair_harness();
        h.at(0.0);
        let _p = h.connect("box", 1);
        bench(&mut h, "box", "g-1", 1.0);
        bench(&mut h, "box", "g-2", pps);
        assert_eq!(order(&h).1, RunOrderReason::Waiting, "{pps}");
    }
}

/// A benchmark of another recipe (the row was edited since) is no rate of the row.
#[test]
fn a_stale_recipe_is_no_rate() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    h.run(|s| {
        let bench = json!({"pages_per_second": 2.0, "verified_by": VERIFIED_BY,
            "outcome": "complete", "hardware": s.bench_hardware("box")});
        let other = ("paddle-manga".to_string(), "ppocr-manga".to_string(), None);
        s.profiles
            .set_bench("box", "g-2", bench.as_object().unwrap(), Some(&other));
        s.run_order_changed();
    });
    assert_eq!(rate_of(&h.s, "box", "g-2"), None);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
}

/// A processor that went away is remembered: what it measured still counts, marked
/// as remembered.
#[test]
fn a_remembered_processor_still_counts() {
    let mut h = pair_harness();
    h.at(0.0);
    let p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "gone".into(),
    });
    let snapshot = h.s.rate_snapshot();
    let remembered = snapshot.iter().find(|m| m.machine == "box").unwrap();
    assert!(remembered.remembered);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// A slow rate is a rate: one page an hour (0.0 pages a minute to one decimal) still
/// counts.
#[test]
fn a_slow_rate_counts() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0 / 3600.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert_eq!(
        rate_of(&h.s, "box", "g-1"),
        Some((1.0 / 3600.0, RateBasis::Benchmark))
    );
}

/// With no benchmark, what a machine's volumes really ran at is its rate; a confirmed
/// benchmark is preferred to it, never added to it.
#[test]
fn volumes_run_are_a_rate_and_a_benchmark_wins() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    h.run(|s| {
        for row in s.settings.rows.clone() {
            // g-1 at 1 page a second, g-2 at 4.
            let seconds = if row.id == "g-1" { 10.0 } else { 2.5 };
            s.profiles.record_run(
                "box",
                &row.id,
                10,
                seconds,
                None,
                Some(&row.output_affecting()),
                false,
                100.0,
            );
        }
        s.run_order_changed();
    });
    assert_eq!(
        rate_of(&h.s, "box", "g-2"),
        Some((4.0, RateBasis::Processing))
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    bench(&mut h, "box", "g-1", 5.0);
    assert_eq!(
        rate_of(&h.s, "box", "g-1"),
        Some((5.0, RateBasis::Benchmark))
    );
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
}

/// A volume finishing gives its machine a rate of the row, and the order is decided
/// again then.
#[test]
fn a_finished_volume_decides_the_order_again() {
    let mut h = pair_harness();
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    assert!(h.s.claims.keys().all(|j| &*j.gid == "g-1"));
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    // Two pages in two seconds: one a second, slower than g-2's benchmark.
    h.done(&p, &sid, &claim, "V1.mokuro", 2, 2.0);
    assert_eq!(
        rate_of(&h.s, "box", "g-1").map(|r| r.1),
        Some(RateBasis::Processing)
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// This server's own results count only while it runs OCR of its own.
#[test]
fn local_results_count_only_with_local_processing() {
    let mut h = pair_harness();
    h.at(0.0);
    bench(&mut h, "local", "g-1", 1.0);
    bench(&mut h, "local", "g-2", 2.0);
    assert!(h.s.rate_snapshot().is_empty());
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
    let mut settings = h.s.settings.clone();
    settings.local_processing = true;
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    let snapshot = h.s.rate_snapshot();
    assert!(snapshot[0].local && !snapshot[0].remembered);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// A disabled row's rate is kept for the preset picker but neither ordered nor waited
/// for; a list holding a disabled extra row is still the preset's.
#[test]
fn a_disabled_row_is_not_ordered() {
    let mut rows = pair();
    let mut off = layer("g-3", "old");
    off.enabled = false;
    rows.push(off);
    let mut h = harness(rows);
    h.run(|s| s.set_preset(PAIR.into()));
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-3", 9.0);
    bench(&mut h, "box", "g-1", 1.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert_eq!(rate_of(&h.s, "box", "g-3").map(|r| r.0), Some(9.0));
}

/// A real benchmark: what it stores is a confirmed rate, and its arrival decides the
/// order again.
#[test]
fn a_finished_benchmark_decides_the_order() {
    let mut h = pair_harness();
    h.add("A/V1.cbz", 4);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    bench(&mut h, "box", "g-2", 2.0);
    let req = bunko_server::ocr::sched::BenchRequest {
        key: "g-1".into(),
        processor: "box".into(),
        ..Default::default()
    };
    h.s.bench_enqueue(req).expect("bench queued");
    h.at(0.0);
    let op = p
        .drain()
        .into_iter()
        .find_map(|o| match o {
            Op::Bench(b) => Some(b),
            _ => None,
        })
        .expect("the bench op was sent");
    let mut said = Said::new(
        json!({"engine": "cpu"}),
        json!({"detect": 1, "engine": 1, "post": 1}),
    );
    let best = said.trial("auto", Some("fp32"), json!({}), json!({}), 1.0);
    said.done(best, Some("fp32"), "auto-accuracy");
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
    h.say(&p, &op, &said);
    let got = h.s.bench_get("g-1", "box");
    assert_eq!(got["status"], "verified", "{got}");
    assert_eq!(
        rate_of(&h.s, "box", "g-1"),
        Some((1.0, RateBasis::Benchmark))
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// The order is decided again at start from what was stored.
#[test]
fn a_restart_finds_the_same_order() {
    let mut h = pair_harness();
    h.at(0.0);
    let p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "restart".into(),
    });
    let settings = h.s.settings.clone();
    let deps = h.s.deps.clone();
    let again = Scheduler::new(deps, settings);
    assert_eq!(again.run_order.ids, ids(&["g-2", "g-1"]));
    assert_eq!(again.run_order_reason(), RunOrderReason::Measured);
    assert_eq!(again.settings.rows, pair());
}

/// By generation: every volume's faster layer is offered first, series taking turns;
/// the primary's after. Nothing about identity follows the run order: the owed rows,
/// the board and the series queue keep the primary first in configured order.
#[test]
fn claims_follow_the_run_order_identity_does_not() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let configured = jobs(&[
        ("g-1", "A/V1.cbz"),
        ("g-1", "B/V1.cbz"),
        ("g-1", "A/V2.cbz"),
        ("g-2", "A/V1.cbz"),
        ("g-2", "B/V1.cbz"),
        ("g-2", "A/V2.cbz"),
    ]);
    assert_eq!(queue(&mut h), configured);
    // Measured on a machine that is not connected (remembered): nothing is claimed.
    h.run(|s| {
        for (id, pps) in [("g-1", 1.0), ("g-2", 2.0)] {
            let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
            let bench = json!({"pages_per_second": pps, "precision": "fp32",
                "verified_by": VERIFIED_BY, "outcome": "complete"});
            s.profiles.set_bench(
                "attic",
                id,
                bench.as_object().unwrap(),
                Some(&row.output_affecting()),
            );
        }
        s.run_order_changed();
    });
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    let measured = jobs(&[
        ("g-2", "A/V1.cbz"),
        ("g-2", "B/V1.cbz"),
        ("g-2", "A/V2.cbz"),
        ("g-1", "A/V1.cbz"),
        ("g-1", "B/V1.cbz"),
        ("g-1", "A/V2.cbz"),
    ]);
    assert_eq!(queue(&mut h), measured);
    // The queue page says the same.
    let raw = h.s.raw_status();
    let names: Vec<&str> = raw["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["id"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["g-2", "g-1"]);
    assert_eq!(raw["run_order"], "measured");
    let pending: Vec<(String, String)> = raw["pending_ocr"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["generation_id"].as_str().unwrap().to_string(),
                format!(
                    "{}/{}.cbz",
                    e["series"].as_str().unwrap(),
                    e["volume"].as_str().unwrap()
                ),
            )
        })
        .collect();
    assert_eq!(pending, measured);
    // Identity keeps the configured order, primary first.
    let owed: Vec<String> =
        h.s.owed_rows("A/V1.cbz")
            .into_iter()
            .map(|r| r.id)
            .collect();
    assert_eq!(owed, ["g-1", "g-2"]);
    let enabled: Vec<String> = h.s.enabled_rows().into_iter().map(|r| r.id).collect();
    assert_eq!(enabled, ["g-1", "g-2"]);
    let snapshot = h.s.series_queue_snapshot();
    let kinds: Vec<&str> = snapshot.rows.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, ["ocr", "layer"]);
    // A processor connecting now takes the faster layer first.
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let row = ops
        .iter()
        .find_map(|o| match o {
            Op::OpenSession { generation, .. } => Some(generation.id.clone()),
            _ => None,
        })
        .expect("a session opened");
    assert_eq!(row, "g-2");
    let taken: Vec<String> = volumes(&ops).into_iter().map(|v| v.2).collect();
    assert_eq!(
        taken,
        ["/mokuro-reader/A/V1.cbz", "/mokuro-reader/B/V1.cbz"],
        "series take turns"
    );
}

/// The order changing while a job runs: the running job and its claim stay (nothing is
/// cancelled), and what is offered next follows the new order.
#[test]
fn a_change_while_a_job_runs_stops_nothing() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claimed: Vec<Job> = h.s.claims.keys().cloned().collect();
    assert!(claimed.iter().all(|j| &*j.gid == "g-1"), "{claimed:?}");
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &volumes(&ops)[0].1, 2));
    let at_fixed_clock = |h: &mut H| {
        let c = h.s.raw_status()["current"].clone();
        (
            c["generation_id"].clone(),
            c["series"].clone(),
            c["volume"].clone(),
            c["started_at"].clone(),
            c["eta_seconds"].clone(),
        )
    };
    let running = at_fixed_clock(&mut h);
    assert_eq!(running.0, "g-1");
    assert!(running.4.is_null(), "no rate yet: {running:?}");
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    let ops = p.drain();
    assert!(
        !ops.iter()
            .any(|o| matches!(o, Op::Cancel { claim: Some(_), .. })),
        "a reorder cancels nothing: {ops:?}"
    );
    let now: Vec<Job> = h.s.claims.keys().cloned().collect();
    for j in &claimed {
        assert!(now.contains(j), "{j:?} still claimed");
    }
    // The same job, its estimate now from the benchmark: 2 pages at 1 a second.
    let after = at_fixed_clock(&mut h);
    assert_eq!(
        (&after.0, &after.1, &after.2, &after.3),
        (&running.0, &running.1, &running.2, &running.3)
    );
    assert_eq!(after.4, 2);
    // What is not claimed comes in the new order.
    let rest = h.s.candidates(&now.iter().cloned().collect(), false);
    assert!(rest.iter().take(2).all(|j| &*j.gid == "g-2"), "{rest:?}");
}

/// By volume: a volume's jobs run in the run order, the volume's owner and the volume
/// order unchanged; every job is offered once.
#[test]
fn by_volume_a_volume_runs_its_faster_layer_first() {
    let mut h = pair_harness();
    let mut settings = h.s.settings.clone();
    settings.by_volume = true;
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let gids = |jobs: Vec<Job>| -> Vec<String> { jobs.iter().map(|j| j.gid.to_string()).collect() };
    assert_eq!(gids(h.s.volume_jobs("A/V1.cbz")), ["g-1", "g-2"]);
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    assert_eq!(gids(h.s.volume_jobs("A/V1.cbz")), ["g-2", "g-1"]);
    let all = queue(&mut h);
    assert_eq!(
        all,
        jobs(&[
            ("g-2", "A/V1.cbz"),
            ("g-1", "A/V1.cbz"),
            ("g-2", "B/V1.cbz"),
            ("g-1", "B/V1.cbz"),
        ])
    );
    let unique: HashSet<&(String, String)> = all.iter().collect();
    assert_eq!(unique.len(), all.len(), "no job twice");
    // A processor takes the first volume and runs its faster layer first.
    let mut p = h.connect("box", 1);
    let ops = p.drain();
    let row = ops
        .iter()
        .find_map(|o| match o {
            Op::OpenSession { generation, .. } => Some(generation.id.clone()),
            _ => None,
        })
        .expect("a session opened");
    assert_eq!(row, "g-2");
    assert!(h.s.volume_owners.contains_key("A/V1.cbz"));
    // The order turning back keeps the owner and what it holds.
    let owner = h.s.volume_owners["A/V1.cbz"]
        .iter()
        .map(|o| o.pid.clone())
        .collect::<Vec<_>>();
    let held: HashSet<Job> = h.s.claims.keys().cloned().collect();
    bench(&mut h, "attic", "g-1", 3.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    assert_eq!(
        h.s.volume_owners["A/V1.cbz"]
            .iter()
            .map(|o| o.pid.clone())
            .collect::<Vec<_>>(),
        owner
    );
    let now: HashSet<Job> = h.s.claims.keys().cloned().collect();
    assert!(held.is_subset(&now));
}
