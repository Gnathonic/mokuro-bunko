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

/// The host and catalog [`H::connect`] registers a processor with.
fn host() -> Value {
    json!({"cpu": "Test CPU (8 cores)", "gpu": "Test GPU", "backend": "cuda"})
}

fn catalog() -> Value {
    json!({"engines": ENGINES, "detectors": ["ppocr-manga"],
        "devices": [{"id": "cpu", "label": "CPU"}],
        "engine_revisions": current_revisions(ENGINES)})
}

/// `machine` registered once (as [`H::connect`] would) and is not connected now: its
/// profile holds the hardware it last registered.
fn remember(h: &mut H, machine: &str) {
    let machine = machine.to_string();
    h.run(move |s| {
        s.profiles
            .set_identity(profile_key(&machine), &host(), &catalog());
    });
}

/// A benchmark of row `id` on `machine` as a proven, complete result of this release is
/// stored, at `pps` pages a second, measured as the machine runs the row now; `spoil`
/// changes it before it is written.
fn bench_with(h: &mut H, machine: &str, id: &str, pps: f64, spoil: fn(&mut Value)) {
    let (machine, id) = (machine.to_string(), id.to_string());
    h.run(move |s| {
        let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
        let identity = s.order_identity_of(&machine, &row);
        assert!(identity.is_some(), "{machine} has registered its hardware");
        let mut bench = json!({
            "pages_per_second": pps,
            "precision": "fp32",
            "verified_by": VERIFIED_BY,
            "outcome": "complete",
            "hardware": s.bench_hardware(&machine),
            "identity": identity,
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
/// measured as the machine runs the row now (recipe, precision mode, hardware,
/// placement). Anything else is no rate (and a row with no rate keeps the order
/// configured).
#[test]
fn only_a_confirmed_benchmark_is_a_rate() {
    type Spoil = (&'static str, fn(&mut Value));
    let spoiled: [Spoil; 9] = [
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
        ("a summary that does not say what it measured", |b| {
            b.as_object_mut().unwrap().remove("identity");
        }),
        ("other hardware", |b| {
            b["identity"]["hardware"]["host"]["gpu"] = json!("Another GPU")
        }),
        ("another precision mode", |b| {
            b["identity"]["mode"] = json!("auto-speed")
        }),
        ("another placement", |b| {
            b["identity"]["placement"] = json!({"engine": "gpu:0"})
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

/// Volumes `machine` ran of row `id`, `pages` each in `seconds`, as they are kept for
/// the run order: `as_now` with what the machine runs the row as now, else spoiled.
fn ran(h: &mut H, machine: &str, id: &str, pages: i64, seconds: f64, spoil: fn(&mut Value)) {
    let (machine, id) = (machine.to_string(), id.to_string());
    h.run(move |s| {
        let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
        let mut identity = s.order_identity_of(&machine, &row).unwrap();
        spoil(&mut identity);
        s.profiles.record_order_run(
            profile_key(&machine),
            &id,
            Some(&row.output_affecting()),
            &identity,
            pages,
            seconds,
            100.0,
        );
        s.run_order_changed();
    });
}

/// With no benchmark, what a machine's volumes really ran at is its rate; a confirmed
/// benchmark is preferred to it, never added to it. The queue's own record of volumes
/// (`runs`, read by its estimates) says nothing about how they ran, and is no rate of
/// the order.
#[test]
fn volumes_run_are_a_rate_and_a_benchmark_wins() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    h.run(|s| {
        for row in s.settings.rows.clone() {
            s.profiles.record_run(
                "box",
                &row.id,
                10,
                1.0,
                None,
                Some(&row.output_affecting()),
                false,
                100.0,
            );
        }
        s.run_order_changed();
    });
    assert_eq!(rate_of(&h.s, "box", "g-1"), None);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
    // g-1 at 1 page a second, g-2 at 4.
    ran(&mut h, "box", "g-1", 10, 10.0, |_| {});
    ran(&mut h, "box", "g-2", 10, 2.5, |_| {});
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

/// Volumes that ran as anything other than the machine runs the row now (another
/// precision mode, other hardware, another placement) are no rate; a volume that runs
/// otherwise starts the record again rather than mix with it.
#[test]
fn volumes_run_otherwise_are_no_rate() {
    type Spoil = (&'static str, fn(&mut Value));
    let spoiled: [Spoil; 3] = [
        ("another precision mode", |i| {
            i["mode"] = json!("auto-speed")
        }),
        ("other hardware", |i| {
            i["hardware"]["host"]["cpu"] = json!("Another CPU")
        }),
        ("another placement", |i| {
            i["placement"] = json!({"engine": "gpu:0"})
        }),
    ];
    for (what, spoil) in spoiled {
        let mut h = pair_harness();
        h.at(0.0);
        let _p = h.connect("box", 1);
        bench(&mut h, "box", "g-2", 2.0);
        ran(&mut h, "box", "g-1", 10, 1.0, spoil);
        assert_eq!(rate_of(&h.s, "box", "g-1"), None, "{what}");
        assert_eq!(order(&h).1, RunOrderReason::Waiting, "{what}");
        // Ten pages in ten seconds as it runs now: only these count.
        ran(&mut h, "box", "g-1", 10, 10.0, |_| {});
        assert_eq!(
            rate_of(&h.s, "box", "g-1"),
            Some((1.0, RateBasis::Processing)),
            "{what}"
        );
        // And the other way back: the window starts again, the 1 a second is gone.
        ran(&mut h, "box", "g-1", 10, 1.0, spoil);
        assert_eq!(rate_of(&h.s, "box", "g-1"), None, "{what}");
    }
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
    remember(&mut h, "local");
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
    // g-1 now 5% faster than g-2: within a tenth, the order in force stays.
    bench(&mut h, "box", "g-1", 2.1);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "restart".into(),
    });
    // A new scheduler from settings as read at start, sharing nothing with this one
    // but the storage: no order is in force there, so it is decided strictly.
    let mut fresh = settings(pair());
    fresh.preset = PAIR.into();
    let again = Scheduler::new(h.s.deps.clone(), fresh);
    assert_eq!(again.run_order.ids, ids(&["g-1", "g-2"]));
    assert_eq!(again.run_order_reason(), RunOrderReason::Measured);
    assert_eq!(again.settings.rows, pair());
    assert!(
        again
            .rate_snapshot()
            .iter()
            .any(|m| m.machine == "box" && m.remembered)
    );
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
    remember(&mut h, "attic");
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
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
    remember(&mut h, "attic");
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

/// One processor's side of the work, run a volume at a time in the order it was sent.
#[derive(Default)]
struct Worker {
    row_of: std::collections::HashMap<String, String>,
    ready: HashSet<String>,
    waiting: std::collections::VecDeque<bunko_proto::VolumeOp>,
    /// `(generation id, archive)` of every volume op, in the order it was sent.
    sent: Vec<(String, String)>,
}

impl Worker {
    /// Take what the processor was sent: sessions, volumes, and closes (answered with
    /// the session's exit).
    fn take(&mut self, h: &mut H, p: &mut Proc) {
        loop {
            let ops = p.drain();
            if ops.is_empty() {
                return;
            }
            for op in ops {
                match op {
                    Op::OpenSession { sid, generation } => {
                        self.row_of.insert(sid, generation.id);
                    }
                    Op::Volume(v) => {
                        let rel = v.archive.trim_start_matches("/mokuro-reader/").to_string();
                        self.sent.push((self.row_of[&v.sid].clone(), rel));
                        self.waiting.push_back(v);
                    }
                    Op::CloseSession { sid } => h.event(p, exit(&sid, Some(0))),
                    _ => {}
                }
            }
        }
    }

    /// Finish the oldest volume sent: two pages in `seconds`.
    fn finish_next(&mut self, h: &mut H, p: &mut Proc, seconds: f64) {
        let v = self.waiting.pop_front().expect("a volume is waiting");
        if self.ready.insert(v.sid.clone()) {
            h.event(p, ready(&v.sid));
        }
        h.event(p, started(&v.sid, &v.claim, 2));
        h.done(p, &v.sid, &v.claim, &v.sidecar_name, 2, seconds);
        self.take(h, p);
    }
}

/// By generation, one lane: the primary's first volume makes it measured and slower
/// than the other layer. The warm session takes none of the primary's other volumes
/// after that: it drains with what it holds, and the faster layer runs next. Through to
/// the end every job runs once, in the run order, each generation's series in turn.
#[test]
fn a_warm_session_takes_no_slower_job_once_the_order_turns() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    bench(&mut h, "box", "g-2", 2.0);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
    assert_eq!(w.sent, jobs(&[("g-1", "A/V1.cbz"), ("g-1", "B/V1.cbz")]));
    // Two pages in two seconds: 1 a second, slower than g-2's 2.
    w.finish_next(&mut h, &mut p, 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert_eq!(
        w.sent.len(),
        2,
        "no other g-1 volume once g-2 runs first: {:?}",
        w.sent
    );
    let sid = w.waiting[0].sid.clone();
    assert_eq!(
        h.s.sessions[&sid].draining.as_deref(),
        Some("an earlier generation has work")
    );
    // The slot it freed is the faster layer's, once the session has drained.
    w.finish_next(&mut h, &mut p, 2.0);
    assert_eq!(w.sent[2], ("g-2".to_string(), "A/V1.cbz".to_string()));
    while !w.waiting.is_empty() {
        let seconds = if w.waiting[0].sid == sid { 2.0 } else { 0.5 };
        w.finish_next(&mut h, &mut p, seconds);
        h.at(0.0);
        w.take(&mut h, &mut p);
    }
    assert_eq!(
        w.sent,
        jobs(&[
            ("g-1", "A/V1.cbz"),
            ("g-1", "B/V1.cbz"),
            ("g-2", "A/V1.cbz"),
            ("g-2", "B/V1.cbz"),
            ("g-2", "A/V2.cbz"),
            ("g-1", "A/V2.cbz"),
        ])
    );
    let unique: HashSet<&(String, String)> = w.sent.iter().collect();
    assert_eq!(unique.len(), w.sent.len(), "no job twice");
    assert!(queue(&mut h).is_empty(), "every job ran");
}

/// An earlier job this machine cannot read (its release predates the volume's page
/// format) drains nothing: the session keeps taking its own row rather than drain and
/// reopen for a job it will never be given.
#[test]
fn an_earlier_job_the_machine_cannot_read_drains_nothing() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
        // Their layer is there already: g-2 owes only B/J1.
        let layer = rel.replace(".cbz", ".ppocr-manga.mokuro");
        std::fs::write(
            h.library().join(layer),
            r#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
        )
        .unwrap();
    }
    h.add_jxl("B/J1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.7.4");
    bench(&mut h, "box", "g-2", 2.0);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    assert_eq!(w.sent, jobs(&[("g-1", "A/V1.cbz"), ("g-1", "A/V2.cbz")]));
    w.finish_next(&mut h, &mut p, 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert!(
        queue(&mut h).contains(&("g-2".to_string(), "B/J1.cbz".to_string())),
        "the earlier job is there, for a machine that reads it"
    );
    let sid = w.waiting[0].sid.clone();
    assert_eq!(h.s.sessions[&sid].draining, None);
    assert_eq!(
        w.sent,
        jobs(&[
            ("g-1", "A/V1.cbz"),
            ("g-1", "A/V2.cbz"),
            ("g-1", "A/V3.cbz")
        ])
    );
}

/// An earlier job this machine may not try again (its release failed it; another
/// release may) drains nothing either: the warm session runs on.
#[test]
fn an_earlier_job_the_machine_may_not_retry_drains_nothing() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "A/V3.cbz"] {
        h.add(rel, 2);
        let layer = rel.replace(".cbz", ".ppocr-manga.mokuro");
        std::fs::write(
            h.library().join(layer),
            r#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
        )
        .unwrap();
    }
    h.add("B/V1.cbz", 2);
    h.at(0.0);
    // Release 0.7.4 failed g-2's B/V1 just now; a machine of another release (registered
    // here, not connected) may still try it, so the job stays in the queue.
    let row =
        h.s.settings
            .rows
            .iter()
            .find(|r| r.id == "g-2")
            .unwrap()
            .clone();
    let key = bunko_sched::failures::failure_key("B/V1.cbz", row.primary, &row.name);
    h.s.failures.insert(
        key,
        json!({"series": "B", "volume": "V1", "generation": row.name, "engine": row.engine,
            "error": "unknown error", "attempts": 9, "last_attempt_at": 4.0e9,
            "library_version": h.s.deps.version, "tried_by": ["0.7.4"]}),
    );
    register_as(&mut h, "spare", "Test CPU (8 cores)");
    let mut p = h.connect_version("box", 1, "0.7.4");
    bench(&mut h, "box", "g-2", 2.0);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    assert_eq!(w.sent, jobs(&[("g-1", "A/V1.cbz"), ("g-1", "B/V1.cbz")]));
    w.finish_next(&mut h, &mut p, 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    assert!(
        queue(&mut h).contains(&("g-2".to_string(), "B/V1.cbz".to_string())),
        "the earlier job is there, for a machine that may try it"
    );
    let sid = w.waiting[0].sid.clone();
    assert_eq!(h.s.sessions[&sid].draining, None);
    assert_eq!(
        w.sent,
        jobs(&[
            ("g-1", "A/V1.cbz"),
            ("g-1", "B/V1.cbz"),
            ("g-1", "A/V2.cbz")
        ])
    );
}

/// A volume run on a busy host is no rate for the order: its time says nothing of how
/// fast the machine runs the row.
#[test]
fn a_volume_run_on_a_busy_host_is_no_rate() {
    let mut h = pair_harness();
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    let mut p = h.connect("box", 1);
    bench(&mut h, "box", "g-2", 2.0);
    let ops = p.drain();
    let sid = opened(&ops)[0].clone();
    let claim = volumes(&ops)[0].1.clone();
    h.event(&p, ready(&sid));
    h.event(&p, started(&sid, &claim, 2));
    let dir = h.storage().join(".processing").join(&sid).join(&claim);
    std::fs::create_dir_all(&dir).unwrap();
    let stored = dir.join(bunko_proto::RESULT_FILE);
    std::fs::write(
        &stored,
        br#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
    )
    .unwrap();
    let sha = bunko_server::ocr::collect::sha256_file(&stored).unwrap();
    h.s.handle(Msg::ResultStored {
        pid: p.pid.clone(),
        sid: sid.clone(),
        claim: claim.clone(),
        name: "V1.mokuro".into(),
        sha256: sha.clone(),
    });
    h.event(
        &p,
        bunko_proto::Event::VolumeDone {
            sid: sid.clone(),
            id: claim.clone(),
            pages: 2,
            failed_pages: 0,
            seconds: 2.0,
            stats: Value::Null,
            cpu_pressure: Some(0.9),
            other_cpu: None,
            sidecar_sha256: Some(sha),
        },
    );
    assert_eq!(rate_of(&h.s, "box", "g-1"), None);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
}

/// Register `name` with another processor than [`host`] says, without opening its
/// socket: registered, not connected.
fn register_as(h: &mut H, name: &str, cpu: &str) -> String {
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    let mut host = host();
    host["cpu"] = json!(cpu);
    let body = json!({"protocol": 3, "name": name, "host": host, "catalog": catalog(),
        "max_sessions": 1});
    h.s.handle(Msg::Register {
        input: bunko_server::ocr::sched::RegisterInput {
            username: format!("acct-{name}"),
            body,
            account_stamp: None,
        },
        reply,
    });
    match rx.try_recv().unwrap() {
        bunko_server::ocr::sched::RegisterOutcome::Ok(r) => r.processor_id,
        other => panic!("register refused: {other:?}"),
    }
}

/// A processor replaced under the same name by another machine: what the old one
/// measured is no rate, whether the new one is registered, connected, gone again or the
/// server restarted. Back as it was, it counts again.
#[test]
fn a_replaced_processor_keeps_no_old_rate() {
    let mut h = pair_harness();
    h.at(0.0);
    let p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    h.s.handle(Msg::Drop {
        pid: p.pid.clone(),
        reason: "replaced".into(),
    });
    assert_eq!(
        order(&h).1,
        RunOrderReason::Measured,
        "remembered as it was"
    );
    let pid = register_as(&mut h, "box", "Another CPU");
    assert_eq!(order(&h).1, RunOrderReason::Waiting, "registered");
    let (tx, _ops) = tokio::sync::mpsc::unbounded_channel();
    let (reply, mut rx) = tokio::sync::oneshot::channel();
    h.s.handle(Msg::SocketOpen {
        pid: pid.clone(),
        username: "acct-box".into(),
        ops: tx,
        reply,
    });
    rx.try_recv().unwrap().unwrap();
    assert_eq!(order(&h).1, RunOrderReason::Waiting, "connected");
    h.s.handle(Msg::Drop {
        pid,
        reason: "gone".into(),
    });
    assert_eq!(
        order(&h).1,
        RunOrderReason::Waiting,
        "remembered as replaced"
    );
    assert_eq!(rate_of(&h.s, "box", "g-1"), None);
    let mut fresh = settings(pair());
    fresh.preset = PAIR.into();
    let again = Scheduler::new(h.s.deps.clone(), fresh.clone());
    assert_eq!(
        again.run_order_reason(),
        RunOrderReason::Waiting,
        "restarted"
    );
    // The old machine back: its measurements describe it again.
    let _p = h.connect("box", 1);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// A precision mode changed in the settings: a rate measured at the old one is no rate
/// of the row, even on a machine whose device computes in one format whatever the mode.
#[test]
fn a_changed_precision_mode_is_measured_again() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    let mut settings = h.s.settings.clone();
    settings.rows[0].precision = "auto-speed".into();
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    assert_eq!(rate_of(&h.s, "box", "g-1"), None);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
}

/// A device placement saved for one processor: what was measured at the old placement
/// is no rate there.
#[test]
fn a_placement_saved_for_a_processor_is_measured_again() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h).1, RunOrderReason::Measured);
    h.run(|s| {
        let row = s.row("g-1").unwrap().clone();
        let pools = json!({"stage_workers": {}, "queue_capacity": {},
            "stage_device": {"engine": "cpu"}});
        s.profiles.set_pools(
            "box",
            "g-1",
            pools.as_object().unwrap(),
            Some(&row.output_affecting()),
            false,
            false,
        );
        s.run_order_changed();
    });
    assert_eq!(rate_of(&h.s, "box", "g-1"), None);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
}

/// This server's result as an earlier release stored it: a profile summary that does
/// not say what it measured, and the full result in `.ocr-bench.json`, which does.
fn saved_result(h: &mut H, id: &str, pps: f64, spoil: fn(&mut Value)) {
    let id = id.to_string();
    h.run(move |s| {
        let row = s.row(&id).unwrap().clone();
        let summary = json!({"pages_per_second": pps, "precision": "fp32",
            "at": "2026-12-01T00:00:00Z"});
        s.profiles.set_bench(
            profile_key("local"),
            &id,
            summary.as_object().unwrap(),
            Some(&row.output_affecting()),
        );
        let hardware = s.order_identity_of("local", &row).unwrap()["hardware"].clone();
        let mut full = json!({
            "state": "done",
            "key": id,
            "generation": id,
            "processor": "local",
            "autobench": false,
            "precision_only": false,
            "spec": row.to_value(),
            "hardware": hardware,
            "outcome": "complete",
            "verified_by": VERIFIED_BY,
            "best": {"pages_per_second": pps, "stage_workers": {}, "queue_capacity": {},
                "stage_device": {}},
        });
        spoil(&mut full);
        let ids: Vec<String> = s.settings.rows.iter().map(|r| r.id.clone()).collect();
        bunko_sched::bench_file::BenchFile::new(&s.storage())
            .save(&id, full.as_object().unwrap().clone(), &ids)
            .unwrap();
        s.run_order_changed();
    });
}

fn local_pair() -> H {
    let mut h = pair_harness();
    h.at(0.0);
    remember(&mut h, "local");
    let mut settings = h.s.settings.clone();
    settings.local_processing = true;
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    h
}

/// Upgraded from a release whose profile summary did not say what it measured: this
/// server's full result counts when it proves what it measured, as this server runs
/// the row now. One that does not is left out; a current summary is used, never added
/// to the full result.
#[test]
fn this_servers_saved_result_counts_when_it_proves_what_it_measured() {
    let mut h = local_pair();
    saved_result(&mut h, "g-1", 1.0, |_| {});
    saved_result(&mut h, "g-2", 2.0, |_| {});
    assert_eq!(
        rate_of(&h.s, "local", "g-1"),
        Some((1.0, RateBasis::Benchmark))
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));

    type Spoil = (&'static str, fn(&mut Value));
    let stale: [Spoil; 7] = [
        ("measured on other hardware", |d| {
            d["hardware"]["host"]["cpu"] = json!("Another CPU")
        }),
        ("another recipe", |d| {
            d["spec"]["engine"] = json!("paddle-manga")
        }),
        ("another precision mode", |d| {
            d["spec"]["precision"] = json!("auto-speed")
        }),
        ("another placement", |d| {
            d["best"]["stage_device"] = json!({"engine": "gpu:0"})
        }),
        ("unproven", |d| d["outcome"] = json!("unverified")),
        ("proven by other rules", |d| {
            d["verified_by"] = json!(VERIFIED_BY - 1)
        }),
        ("not kept", |d| d["superseded"] = json!("the row changed")),
    ];
    for (what, spoil) in stale {
        let mut h = local_pair();
        saved_result(&mut h, "g-1", 1.0, spoil);
        saved_result(&mut h, "g-2", 2.0, |_| {});
        assert_eq!(rate_of(&h.s, "local", "g-1"), None, "{what}");
        assert_eq!(order(&h).1, RunOrderReason::Waiting, "{what}");
    }

    // Both current: the summary's rate, once.
    let mut h = local_pair();
    saved_result(&mut h, "g-1", 3.0, |_| {});
    saved_result(&mut h, "g-2", 2.0, |_| {});
    bench(&mut h, "local", "g-1", 1.0);
    assert_eq!(
        rate_of(&h.s, "local", "g-1"),
        Some((1.0, RateBasis::Benchmark))
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// Measured speeds that wander within a tenth of each other keep the order in force:
/// no new order, no cache invalidated, no session drained. A 15% lead decides it again.
#[test]
fn speeds_within_a_tenth_keep_the_order() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    remember(&mut h, "attic");
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    let mut p = h.connect("box", 1);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    assert_eq!(w.sent, jobs(&[("g-2", "A/V1.cbz"), ("g-2", "B/V1.cbz")]));
    // Two pages a second on box: g-2 is at 4 a second in all. Its session holds one
    // volume and asks for more at every message from here on.
    w.finish_next(&mut h, &mut p, 1.0);
    assert_eq!(rate_of(&h.s, "box", "g-2").map(|r| r.0), Some(2.0));
    let sid = w.waiting[0].sid.clone();
    let versions = |h: &H| (h.s.queue_generation, h.s.page_version);
    // The session asks for more once a poll interval has passed since it last found
    // nothing: each speed is given that time to drain it.
    let mut t = 0.0;
    for pps in [4.2, 3.8, 4.2, 3.9, 4.1] {
        let before = versions(&h);
        bench(&mut h, "attic", "g-1", pps);
        assert_eq!(order(&h).0, ids(&["g-2", "g-1"]), "{pps}");
        assert_eq!(versions(&h), before, "{pps}");
        t += 31.0;
        h.at(t);
        assert_eq!(h.s.sessions[&sid].draining, None, "{pps}");
    }
    let before = versions(&h);
    bench(&mut h, "attic", "g-1", 4.6);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    assert!(versions(&h).0 > before.0 && versions(&h).1 > before.1);
    h.at(t + 31.0);
    assert_eq!(
        h.s.sessions[&sid].draining.as_deref(),
        Some("an earlier generation has work")
    );
}

/// A settings change or a preset chosen again leaves no order in force to keep: the
/// next one is strictly fastest first, even between speeds within a tenth.
#[test]
fn a_settings_or_preset_change_decides_strictly() {
    let mut h = pair_harness();
    h.at(0.0);
    remember(&mut h, "attic");
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
    assert_eq!(order(&h).0, ids(&["g-2", "g-1"]));
    bench(&mut h, "attic", "g-1", 2.1);
    assert_eq!(order(&h).0, ids(&["g-2", "g-1"]), "kept: within a tenth");
    let same = h.s.settings.clone();
    h.run(move |s| s.apply_settings(same));
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    bench(&mut h, "attic", "g-2", 2.2);
    assert_eq!(order(&h).0, ids(&["g-1", "g-2"]), "kept: within a tenth");
    h.run(|s| s.set_preset(presets::CUSTOM.into()));
    assert_eq!(
        order(&h),
        (ids(&["g-1", "g-2"]), RunOrderReason::Configured)
    );
    h.run(|s| s.set_preset(PAIR.into()));
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// Going offline changes no sum: machines are added in name order, so three that tie
/// with the other layer exactly still do when one of them disconnects.
#[test]
fn going_offline_breaks_no_tie() {
    let mut h = pair_harness();
    h.at(0.0);
    let a = h.connect("a", 1);
    let _b = h.connect("b", 1);
    let _c = h.connect("c", 1);
    bench(&mut h, "a", "g-1", 0.1);
    bench(&mut h, "b", "g-1", 0.2);
    bench(&mut h, "c", "g-1", 0.7);
    bench(&mut h, "a", "g-2", 1.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    let sum =
        |h: &H| bunko_server::ocr::sched::run_order::combined_rates(&h.s.rate_snapshot())["g-1"];
    let connected = sum(&h);
    h.s.handle(Msg::Drop {
        pid: a.pid.clone(),
        reason: "offline".into(),
    });
    assert!(
        h.s.rate_snapshot()
            .iter()
            .any(|m| m.machine == "a" && m.remembered)
    );
    assert_eq!(sum(&h).to_bits(), connected.to_bits());
    // And from no order in force, too.
    h.run(|s| s.decide_run_order_afresh());
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
}

/// The queue's caches follow a changed order: the pending list is built again (its
/// estimates in the new order) and the page is told; a refresh that changes nothing
/// leaves both alone.
#[test]
fn the_queue_caches_follow_a_new_order_and_only_a_new_one() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "B/V1.cbz", "C/V1.cbz", "D/V1.cbz"] {
        h.add(rel, 4);
    }
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    bench(&mut h, "box", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    let pending = |h: &mut H| -> Vec<(String, String, Value)> {
        h.s.raw_status()["pending_ocr"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["generation_id"].as_str().unwrap().to_string(),
                    e["series"].as_str().unwrap().to_string(),
                    e["eta_seconds"].clone(),
                )
            })
            .collect()
    };
    let eta_of = |list: &[(String, String, Value)], g: &str, series: &str| -> f64 {
        list.iter()
            .find(|(gid, s, _)| gid == g && s == series)
            .and_then(|e| e.2.as_f64())
            .unwrap_or_else(|| panic!("{g} {series} has an estimate: {list:?}"))
    };
    let before = pending(&mut h);
    assert_eq!(before[0].0, "g-2", "{before:?}");
    assert!(h.s.pending_cache.is_some(), "primed");
    let versions = (h.s.queue_generation, h.s.page_version);
    // g-1 at 3 a second: now the faster by half.
    bench(&mut h, "box", "g-1", 3.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    assert!(h.s.queue_generation > versions.0 && h.s.page_version > versions.1);
    let after = pending(&mut h);
    assert_eq!(after[0].0, "g-1", "{after:?}");
    // The estimates come in the new order: g-1's last volume ended after g-2's, and
    // now ends before g-2's first.
    assert!(
        eta_of(&before, "g-1", "D") > eta_of(&before, "g-2", "D"),
        "{before:?}"
    );
    assert!(
        eta_of(&after, "g-1", "D") < eta_of(&after, "g-2", "A"),
        "{after:?}"
    );
    // Nothing changed: nothing is invalidated.
    let versions = (h.s.queue_generation, h.s.page_version);
    h.run(|s| s.run_order_changed());
    assert_eq!((h.s.queue_generation, h.s.page_version), versions);
    assert!(h.s.pending_cache.is_some());
    assert_eq!(pending(&mut h), after);
}

fn holders(h: &H, rel: &str) -> Vec<String> {
    h.s.volume_owners
        .get(rel)
        .into_iter()
        .flatten()
        .map(|o| o.pid.clone())
        .collect()
}

/// By volume, two machines each running one of the two layers: a volume they both hold
/// keeps its holders when the order turns, the next holder owns it once the owner
/// leaves, and through to the end every job runs once, each volume's in the run order
/// it had when the volume started.
#[test]
fn by_volume_holders_stay_through_a_new_order_and_an_owner_leaving() {
    let mut h = pair_harness();
    h.s.settings.by_volume = true;
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    remember(&mut h, "attic");
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    // `b` runs only ppocr-manga (g-2), `a` only hayai-nova (g-1).
    let mut b = h.connect_with("b", 1, json!(["ppocr-manga"]));
    let mut wb = Worker::default();
    wb.take(&mut h, &mut b);
    assert_eq!(wb.sent, jobs(&[("g-2", "A/V1.cbz"), ("g-2", "B/V1.cbz")]));
    let mut a = h.connect_with("a", 1, json!(["hayai-nova"]));
    let mut wa = Worker::default();
    wa.take(&mut h, &mut a);
    assert_eq!(
        wa.sent,
        jobs(&[("g-1", "A/V1.cbz"), ("g-1", "B/V1.cbz")]),
        "the jobs their owner cannot run"
    );
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        assert_eq!(holders(&h, rel), [b.pid.clone(), a.pid.clone()], "{rel}");
    }
    // The order turns: nobody's hold on A/V1 moves.
    bench(&mut h, "attic", "g-1", 5.0);
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Measured));
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        assert_eq!(holders(&h, rel), [b.pid.clone(), a.pid.clone()], "{rel}");
    }
    // The owner leaves with its job unfinished: the next holder owns the volume, and
    // the job goes back to the queue for a machine that runs it.
    h.s.handle(Msg::Drop {
        pid: b.pid.clone(),
        reason: "gone".into(),
    });
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        assert_eq!(holders(&h, rel), [a.pid.clone()], "{rel}");
    }
    let mut b2 = h.connect_with("b2", 1, json!(["ppocr-manga"]));
    let mut wb2 = Worker::default();
    wb2.take(&mut h, &mut b2);
    // Run everything to the end, a's and b2's in turn.
    for _ in 0..8 {
        if !wa.waiting.is_empty() {
            wa.finish_next(&mut h, &mut a, 1.0);
        }
        if !wb2.waiting.is_empty() {
            wb2.finish_next(&mut h, &mut b2, 1.0);
        }
        h.at(0.0);
        wa.take(&mut h, &mut a);
        wb2.take(&mut h, &mut b2);
    }
    assert!(queue(&mut h).is_empty(), "every job ran");
    // Each job ran once: a's as it took them, b's two again on b2, in volume order.
    assert_eq!(wa.sent, jobs(&[("g-1", "A/V1.cbz"), ("g-1", "B/V1.cbz")]));
    assert_eq!(wb2.sent, jobs(&[("g-2", "A/V1.cbz"), ("g-2", "B/V1.cbz")]));
    assert!(h.s.volume_owners.is_empty(), "{:?}", h.s.volume_owners);
}

/// A saved preset with two extra layers, read back from its file, measured in the
/// reverse of its configured order: the layers run fastest first, and nothing that names
/// a file moves. The file is the same bytes, the layers keep their names and suffixes,
/// the manifest lists them as configured, and every file of the volume carries the one
/// volume id however the layers finished.
#[test]
fn a_reversed_run_order_moves_no_file_or_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let mut config = bunko_core::config::Config::default();
    config.set_preset("open-licences").unwrap();
    bunko_core::config::save_config(&config, Some(&path)).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let saved = bunko_core::config::load_config(Some(&path)).unwrap();
    let rows = saved.ocr.generations.clone();
    let configured: Vec<(String, String, bool, String)> = rows
        .iter()
        .filter(|r| r.runnable())
        .map(|r| {
            (
                r.id.clone(),
                r.engine.clone(),
                r.primary,
                r.sidecar_suffix(),
            )
        })
        .collect();
    let engines: Vec<&str> = configured.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(engines, ["hayai-nova", "ppocr-manga", "paddle-manga"]);
    assert!(configured[0].2, "hayai-nova writes the main file");
    let id_of = |engine: &str| configured.iter().find(|r| r.1 == engine).unwrap().0.clone();
    let mut h = harness(rows.clone());
    h.run(|s| s.set_preset("open-licences".into()));
    h.add("A/V1.cbz", 2);
    h.at(0.0);
    remember(&mut h, "attic");
    for (engine, pps) in [
        ("hayai-nova", 1.0),
        ("ppocr-manga", 2.0),
        ("paddle-manga", 3.0),
    ] {
        bench(&mut h, "attic", &id_of(engine), pps);
    }
    let reversed = vec![
        id_of("paddle-manga"),
        id_of("ppocr-manga"),
        id_of("hayai-nova"),
    ];
    assert_eq!(order(&h), (reversed.clone(), RunOrderReason::Measured));
    let mut p = h.connect("box", 1);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    while !w.waiting.is_empty() {
        w.finish_next(&mut h, &mut p, 1.0);
        h.at(0.0);
        w.take(&mut h, &mut p);
    }
    let ran: Vec<String> = w.sent.iter().map(|(g, _)| g.clone()).collect();
    assert_eq!(ran, reversed, "fastest first");
    // The configuration is untouched, on disk and as read back.
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let again = bunko_core::config::load_config(Some(&path)).unwrap();
    assert_eq!(again.ocr.generations, rows);
    assert_eq!(again.ocr.preset, "open-licences");
    // The manifest's layers, as the server lists them: the configured extra layers.
    let manifest: Vec<String> = again
        .ocr
        .generations
        .iter()
        .filter(|g| g.runnable() && !g.primary)
        .map(|g| g.name.clone())
        .collect();
    let names: Vec<String> = rows
        .iter()
        .filter(|r| r.runnable() && !r.primary)
        .map(|r| r.name.clone())
        .collect();
    assert_eq!(manifest, names);
    let enabled: Vec<String> = h.s.enabled_rows().into_iter().map(|r| r.id).collect();
    assert_eq!(
        enabled,
        configured.iter().map(|r| r.0.clone()).collect::<Vec<_>>()
    );
    // One file per layer under its configured suffix, one volume id in all of them.
    let mut uuids = HashSet::new();
    for (_, _, _, suffix) in &configured {
        let file = h.library().join(format!("A/V1{suffix}"));
        let text =
            std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let doc: Value = serde_json::from_str(&text).unwrap();
        uuids.insert(doc["volume_uuid"].as_str().unwrap().to_string());
    }
    assert_eq!(uuids.len(), 1, "{uuids:?}");
}

/// An old main file to replace (an upgrade job) beside missing files: once the order
/// turns, the faster layer's missing files come first, then the primary's missing
/// files, then its upgrade, each generation's series in turn, and a processor is sent
/// exactly those, once each, through to the end.
#[test]
fn upgrades_stay_behind_their_generations_missing_files_in_the_run_order() {
    let upgrade = bunko_core::config::UpgradeConfig {
        enabled: true,
        replace: vec!["mokuro-legacy".into(), "mokuro".into()],
    };
    let mut h = harness_full(
        pair(),
        std::sync::Arc::new(bunko_server::ocr::types::FileFacts),
        Some(upgrade),
    );
    h.run(|s| s.set_preset(PAIR.into()));
    h.add("A/V1.cbz", 3);
    h.add("B/V1.cbz", 3);
    std::fs::write(
        h.library().join("A/V1.mokuro"),
        r#"{"version": "0.2.1", "title": "A", "volume": "V1", "pages": [{"img_path": "001.jpg", "blocks": []}, {"img_path": "002.jpg", "blocks": []}, {"img_path": "003.jpg", "blocks": []}]}"#,
    )
    .unwrap();
    h.at(0.0);
    let offered = |h: &mut H| -> Vec<(String, String, bool)> {
        h.s.candidates(&HashSet::new(), false)
            .into_iter()
            .map(|j| (j.gid.to_string(), j.rel.to_string(), j.upgrade))
            .collect()
    };
    let job = |g: &str, rel: &str, up: bool| (g.to_string(), rel.to_string(), up);
    assert_eq!(
        offered(&mut h),
        [
            job("g-1", "B/V1.cbz", false),
            job("g-1", "A/V1.cbz", true),
            job("g-2", "A/V1.cbz", false),
            job("g-2", "B/V1.cbz", false),
        ]
    );
    remember(&mut h, "attic");
    bench(&mut h, "attic", "g-1", 1.0);
    bench(&mut h, "attic", "g-2", 2.0);
    assert_eq!(order(&h).0, ids(&["g-2", "g-1"]));
    assert_eq!(
        offered(&mut h),
        [
            job("g-2", "A/V1.cbz", false),
            job("g-2", "B/V1.cbz", false),
            job("g-1", "B/V1.cbz", false),
            job("g-1", "A/V1.cbz", true),
        ]
    );
    let mut p = h.connect("box", 1);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    while !w.waiting.is_empty() {
        w.finish_next(&mut h, &mut p, 1.0);
        h.at(0.0);
        w.take(&mut h, &mut p);
    }
    assert_eq!(
        w.sent,
        jobs(&[
            ("g-2", "A/V1.cbz"),
            ("g-2", "B/V1.cbz"),
            ("g-1", "B/V1.cbz"),
            ("g-1", "A/V1.cbz"),
        ])
    );
    assert!(
        offered(&mut h).is_empty(),
        "every job ran: {:?}",
        offered(&mut h)
    );
}
