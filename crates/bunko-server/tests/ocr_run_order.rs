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
use bunko_proto::{BenchOp, Event, Op};
use bunko_server::admin::ocr::RateBasis;
use bunko_server::ocr::profiles::profile_key;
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

/// A benchmark of row `id` on `machine` at `pps` pages a second is stored in its
/// profile (as a finished benchmark stores one), and the order is decided again.
fn bench(h: &mut H, machine: &str, id: &str, pps: f64) {
    let (machine, id) = (machine.to_string(), id.to_string());
    h.run(move |s| {
        let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
        // As this release stores it: checked against today's evidence, just now.
        let bench = json!({
            "pages_per_second": pps,
            "precision": "fp32",
            "at": bunko_sched::py::iso_utc(s.now()),
            "evidence": bunko_proto::BENCH_EVIDENCE,
        });
        s.profiles.set_bench(
            profile_key(&machine),
            &id,
            bench.as_object().unwrap(),
            Some(&row.output_affecting()),
        );
        s.run_order_changed();
    });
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

/// A benchmark of another recipe (the row was edited since) is no rate of the row.
#[test]
fn a_stale_recipe_is_no_rate() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 1.0);
    h.run(|s| {
        let bench = json!({"pages_per_second": 2.0, "precision": "fp32"});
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

/// Volumes `machine` ran of row `id`, `pages` in `seconds` each, as the queue keeps them
/// (its profile's `runs`).
fn ran(h: &mut H, machine: &str, id: &str, pages: i64, seconds: f64) {
    let (machine, id) = (machine.to_string(), id.to_string());
    h.run(move |s| {
        let row = s.settings.rows.iter().find(|r| r.id == id).unwrap().clone();
        s.profiles.record_run(
            profile_key(&machine),
            &id,
            pages,
            seconds,
            None,
            Some(&row.output_affecting()),
            false,
            100.0,
        );
        s.run_order_changed();
    });
}

/// With no benchmark, what a machine's volumes really ran at is its rate; a benchmark
/// is preferred to it, never added to it.
#[test]
fn volumes_run_are_a_rate_and_a_benchmark_wins() {
    let mut h = pair_harness();
    h.at(0.0);
    let _p = h.connect("box", 1);
    // g-1 at 1 page a second, g-2 at 4.
    ran(&mut h, "box", "g-1", 10, 10.0);
    ran(&mut h, "box", "g-2", 10, 2.5);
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

/// The rates the order is decided from are the speeds the admin panel shows for each
/// model on each machine (`preset_speeds`), unrounded: the same machines, the same rows,
/// a benchmark where the profile accepts one, else real throughput. This server (a
/// benchmark in its own `.ocr-bench.json`, another in its profile), a connected
/// processor, a remembered one, a stale recipe and a disabled row.
#[test]
fn the_order_reads_the_speeds_the_panel_shows() {
    let mut rows = vec![
        primary(),
        presets::layer_row("ppocr-manga", "g-2", "ppocr-manga", false),
        presets::layer_row("paddle-manga", "g-3", "ppocr-manga", false),
    ];
    rows[2].enabled = false;
    let mut h = harness(rows);
    h.at(0.0);
    let mut settings = h.s.settings.clone();
    settings.local_processing = true;
    h.s.handle(Msg::Apply {
        settings: Box::new(settings),
        reply: None,
    });
    // This server: g-1 benchmarked here (the saved full result), g-2 in its profile.
    let storage = h.storage();
    bunko_sched::bench_file::BenchFile::new(&storage)
        .save(
            "g-1",
            json!({"processor": null, "best": {"pages_per_second": 0.7},
                "baseline": {"pages_per_second": 0.5}})
            .as_object()
            .unwrap()
            .clone(),
            &ids(&["g-1", "g-2", "g-3"]),
        )
        .unwrap();
    bench(&mut h, "local", "g-2", 1.3);
    // A processor connected now: a benchmark of g-1, volumes of g-2, both of g-3 (off).
    let _p = h.connect("box", 1);
    bench(&mut h, "box", "g-1", 2.25);
    ran(&mut h, "box", "g-2", 7, 3.0);
    ran(&mut h, "box", "g-3", 5, 2.0);
    bench(&mut h, "box", "g-3", 0.9);
    // One remembered: volumes of g-1, and a benchmark of g-2 for another recipe.
    remember(&mut h, "attic");
    ran(&mut h, "attic", "g-1", 11, 7.0);
    h.run(|s| {
        let bench = json!({"pages_per_second": 9.0, "precision": "fp32"});
        let other = ("paddle-manga".to_string(), "ppocr-manga".to_string(), None);
        s.profiles
            .set_bench("attic", "g-2", bench.as_object().unwrap(), Some(&other));
        s.run_order_changed();
    });
    h.run(|s| s.settle_run_order());
    let shown = h.s.preset_speeds();
    let snapshot = h.s.rate_snapshot();
    let machines = |v: &[Value]| -> Vec<String> {
        v.iter()
            .map(|m| m["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        machines(&shown),
        snapshot
            .iter()
            .map(|m| m.machine.clone())
            .collect::<Vec<_>>()
    );
    let mut compared = 0;
    for (m, rates) in shown.iter().zip(snapshot.iter()) {
        let layers = m["layers"].as_array().unwrap();
        assert_eq!(layers.len(), rates.rates.len(), "{}", rates.machine);
        for layer in layers {
            let id = layer["generation_id"].as_str().unwrap();
            let rate = rates.rates[id];
            let (shown_ppm, basis) = match layer["bench_pages_per_minute"].as_f64() {
                Some(b) => (b, RateBasis::Benchmark),
                None => (
                    layer["pages_per_minute"].as_f64().unwrap(),
                    RateBasis::Processing,
                ),
            };
            assert_eq!(rate.basis, basis, "{} {id}", rates.machine);
            assert_eq!(
                (rate.pages_per_second * 600.0).round() / 10.0,
                shown_ppm,
                "{} {id}",
                rates.machine
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 6, "{shown:?}");
    // Exactly, unrounded, for the ones set here.
    assert_eq!(
        rate_of(&h.s, "local", "g-1"),
        Some((0.7, RateBasis::Benchmark))
    );
    assert_eq!(
        rate_of(&h.s, "box", "g-2"),
        Some((7.0 / 3.0, RateBasis::Processing))
    );
    assert_eq!(rate_of(&h.s, "attic", "g-2"), None, "another recipe");
    assert_eq!(
        rate_of(&h.s, "attic", "g-1"),
        Some((11.0 / 7.0, RateBasis::Processing))
    );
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

/// This server's OCR, connected as `local` (its processor's channel as a [`Proc`]).
fn local_up(h: &mut H) -> Proc {
    let (tx, ops) = tokio::sync::mpsc::unbounded_channel();
    h.s.handle(Msg::LocalUp {
        ops: tx,
        catalog: serde_json::from_value(catalog()).unwrap(),
        host: serde_json::from_value(host()).unwrap(),
    });
    Proc {
        pid: "local".into(),
        name: "local".into(),
        ops,
    }
}

/// This server's volume `claim` is answered done, with stage statistics (what its
/// congestion history keeps), and its result is collected on a helper thread: the
/// collection's answer is handed back, not handled.
fn local_done_collected_later(
    h: &mut H,
    p: &Proc,
    sid: &str,
    claim: &str,
    body: &[u8],
    pages: u32,
    seconds: f64,
) -> Msg {
    let dir = h.storage().join(".processing").join(sid).join(claim);
    std::fs::create_dir_all(&dir).unwrap();
    let stored = dir.join(bunko_proto::RESULT_FILE);
    std::fs::write(&stored, body).unwrap();
    let sha = bunko_server::ocr::collect::sha256_file(&stored).unwrap();
    h.s.handle(Msg::ResultStored {
        pid: p.pid.clone(),
        sid: sid.into(),
        claim: claim.into(),
        name: "V1.mokuro".into(),
        sha256: sha.clone(),
    });
    let (tx, rx) = std::sync::mpsc::channel();
    h.s.deps.exec = bunko_server::ocr::sched::Exec::Threads(tx);
    h.event(
        p,
        bunko_proto::Event::VolumeDone {
            sid: sid.into(),
            id: claim.into(),
            pages,
            failed_pages: 0,
            seconds,
            stats: json!({"stages": [{"name": "rec", "busy_pct": 50.0}]}),
            cpu_pressure: None,
            other_cpu: None,
            sidecar_sha256: Some(sha),
        },
    );
    h.s.deps.exec = bunko_server::ocr::sched::Exec::Inline;
    loop {
        let msg = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the result is collected");
        if matches!(msg, Msg::Collected(_)) {
            return msg;
        }
        h.s.handle(msg);
    }
}

/// The row the claim `claim` is for.
fn claimed_row(h: &H, claim: &str) -> String {
    h.s.claims
        .values()
        .find(|c| c.claim.as_deref() == Some(claim))
        .map(|c| c.row.id.clone())
        .unwrap()
}

/// This server's rate of a row comes from its volumes once they are installed, which a
/// helper thread does after the volume's answer: the order is decided again when the
/// installed volume's record lands, before the next completion, and the next job
/// offered follows it. A volume that fails to install leaves no rate.
#[test]
fn this_servers_installed_volume_decides_the_order_again() {
    for installs in [true, false] {
        let mut h = pair_harness();
        h.s.settings.local_processing = true;
        for series in ["A", "B", "C", "D"] {
            h.add(&format!("{series}/V1.cbz"), 2);
        }
        h.at(0.0);
        // g-2 is measured here, g-1 (configured first) is not yet.
        bench(&mut h, "local", "g-2", 2.0);
        let mut p = local_up(&mut h);
        assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
        let ops = p.drain();
        let sid = opened(&ops)[0].clone();
        let (_, claim, _) = volumes(&ops)[0].clone();
        assert_eq!(claimed_row(&h, &claim), "g-1");
        h.event(&p, ready(&sid));
        h.event(&p, started(&sid, &claim, 2));
        let body: &[u8] = if installs {
            br#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#
        } else {
            b"not a sidecar"
        };
        // Two pages in two seconds: one a second, slower than g-2's benchmark.
        let collected = local_done_collected_later(&mut h, &p, &sid, &claim, body, 2, 2.0);
        assert_eq!(rate_of(&h.s, "local", "g-1"), None, "not installed yet");
        assert_eq!(order(&h).1, RunOrderReason::Waiting);
        // The next job offered (the claim's order) is still g-1's.
        assert_eq!(queue(&mut h)[0].0, "g-1");
        p.drain();
        h.s.handle(collected);
        let next = queue(&mut h)[0].0.clone();
        if !installs {
            assert_eq!(
                h.s.failures.len(),
                1,
                "the install failed: {:?}",
                h.s.failures
            );
            assert_eq!(rate_of(&h.s, "local", "g-1"), None, "nothing installed");
            assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
            assert_eq!(next, "g-1");
            continue;
        }
        assert_eq!(
            rate_of(&h.s, "local", "g-1"),
            Some((1.0, RateBasis::Processing))
        );
        assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
        // The next job offered is g-2's, before any other volume finishes.
        assert_eq!(next, "g-2");
        // Nothing new went out for g-1 meanwhile.
        assert!(volumes(&p.drain()).is_empty());
    }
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

/// A real benchmark: what it stores is a rate, and its arrival decides the order
/// again.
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
    /// The benchmark ops sent, not yet answered.
    benches: Vec<BenchOp>,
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
                    Op::Bench(b) => self.benches.push(b),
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
/// the end every job runs once, in the run order, each generation's series in turn:
/// the primary's turns go on from where the order turned (C before A), not from the
/// start.
#[test]
fn a_warm_session_takes_no_slower_job_once_the_order_turns() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz", "C/V1.cbz"] {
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
            ("g-2", "C/V1.cbz"),
            ("g-2", "A/V2.cbz"),
            ("g-1", "C/V1.cbz"),
            ("g-1", "A/V2.cbz"),
        ])
    );
    let unique: HashSet<&(String, String)> = w.sent.iter().collect();
    assert_eq!(unique.len(), w.sent.len(), "no job twice");
    assert!(queue(&mut h).is_empty(), "every job ran");
}

/// An earlier job done meanwhile drains nothing: the faster layer's last missing file
/// lands (an owner's upload) after the walk and before the warm session's next refill.
/// The order turns, but the session goes on with its own row instead of draining and
/// reopening for a job that is no longer owed.
#[test]
fn an_earlier_job_done_meanwhile_drains_nothing() {
    let mut h = pair_harness();
    for rel in ["A/V1.cbz", "A/V2.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    // g-2's layer is there already for the A volumes: it owes only B/V1.
    for rel in ["A/V1.ppocr-manga.mokuro", "A/V2.ppocr-manga.mokuro"] {
        std::fs::write(
            h.library().join(rel),
            r#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
        )
        .unwrap();
    }
    h.at(0.0);
    let mut p = h.connect("box", 1);
    bench(&mut h, "box", "g-2", 2.0);
    let mut w = Worker::default();
    w.take(&mut h, &mut p);
    assert_eq!(w.sent, jobs(&[("g-1", "A/V1.cbz"), ("g-1", "B/V1.cbz")]));
    assert!(queue(&mut h).contains(&("g-2".to_string(), "B/V1.cbz".to_string())));
    // B/V1's g-2 layer arrives from elsewhere; the queue has not looked again.
    std::fs::write(
        h.library().join("B/V1.ppocr-manga.mokuro"),
        r#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
    )
    .unwrap();
    // One a second, slower than g-2's 2: g-2 now runs first.
    w.finish_next(&mut h, &mut p, 2.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    let sid = w.waiting[0].sid.clone();
    assert_eq!(h.s.sessions[&sid].draining, None, "nothing earlier is owed");
    assert_eq!(
        w.sent,
        jobs(&[
            ("g-1", "A/V1.cbz"),
            ("g-1", "B/V1.cbz"),
            ("g-1", "A/V2.cbz")
        ])
    );
}

/// Earlier jobs this machine cannot take drain nothing: one it cannot read (its release
/// predates the volume's page format) and one it reads but gave back. The session keeps
/// taking its own row rather than drain and reopen for a job it will never be given.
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
    // And one it reads but gave back: its main file is there, it owes only g-2.
    h.add("C/V1.cbz", 2);
    std::fs::write(
        h.library().join("C/V1.mokuro"),
        r#"{"version":"0.2.5","title":"x","volume":"y","pages":[]}"#,
    )
    .unwrap();
    h.at(0.0);
    let mut p = h.connect_version("box", 1, "0.7.4");
    let returned =
        h.s.candidates(&HashSet::new(), false)
            .into_iter()
            .find(|j| &*j.gid == "g-2" && &*j.rel == "C/V1.cbz")
            .expect("C/V1 owes g-2");
    h.s.returned_by
        .entry(returned)
        .or_default()
        .insert(p.pid.clone());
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
    assert!(
        queue(&mut h).contains(&("g-2".to_string(), "C/V1.cbz".to_string())),
        "and the one it gave back, for another machine"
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

// --- the quick first estimate (`ocr::sched::quick`) ------------------------------------

/// A processor that runs the quick first estimate (it says so as it registers).
fn connect_quick(h: &mut H, name: &str) -> Proc {
    let host = json!({"cpu": "Test CPU (8 cores)", "backend": "cpu",
        "version": env!("CARGO_PKG_VERSION"), "bench_modes": ["quick"]});
    h.connect_host(name, 1, catalog(), host)
}

/// The processor answers a quick estimate: `pps` pages a second over a 5 s window.
fn estimate(h: &mut H, p: &Proc, op: &BenchOp, pps: f64) {
    assert_eq!(op.mode.as_deref(), Some("quick"), "{op:?}");
    let detail = |v: Value| v.as_object().unwrap().clone();
    h.event(
        p,
        Event::BenchReady {
            bid: op.bid.clone(),
            detail: detail(
                json!({"startup_seconds": 1.0, "pages": 32, "tunable": false,
                "stage_device": {"engine": "cpu"}, "stage_workers": {"engine": 1},
                "mode": "quick"}),
            ),
        },
    );
    h.event(
        p,
        Event::BenchDone {
            bid: op.bid.clone(),
            detail: detail(json!({
                "evidence": 1, "mode": "quick", "outcome": "estimate", "reason": null,
                "estimate": {"pages_per_second": pps, "window_seconds": 5.0,
                             "pages_measured": (pps * 5.0).round() as u64 + 1},
                "precision": "fp32", "best": null, "baseline": null,
                "request": {"bid": op.bid, "precision_only": false,
                            "spec": serde_json::to_value(&op.spec).unwrap(), "mode": "quick"},
            })),
        },
    );
}

/// The processor answers a full search of row `gid` with a result that is kept, at `pps`
/// (its tables over the row's own stages).
fn full_search(h: &mut H, p: &Proc, op: &BenchOp, gid: &str, pps: f64) {
    assert_eq!(op.mode, None, "the full search: {op:?}");
    let row = h.s.row(gid).unwrap().clone();
    let on = |keys: &[&str], v: Value| -> Value {
        Value::Object(keys.iter().map(|k| (k.to_string(), v.clone())).collect())
    };
    let mut said = Said::new(
        on(row.device_stage_keys(), json!("cpu")),
        on(row.stage_keys(), json!(1)),
    );
    let best = said.trial("auto", Some("fp32"), json!({}), json!({}), pps);
    said.done(best, Some("fp32"), "auto-accuracy");
    h.say(p, op, &said);
}

/// Finish volumes until a benchmark op is sent: the one sent.
fn finish_until_bench(h: &mut H, p: &mut Proc, w: &mut Worker) -> BenchOp {
    while w.benches.is_empty() {
        w.finish_next(h, p, 1.0);
    }
    w.benches.remove(0)
}

/// Whether the oldest volume waiting is of row `gid`.
fn next_is(w: &Worker, gid: &str) -> bool {
    w.waiting.front().is_some_and(|v| w.row_of[&v.sid] == gid)
}

/// A quick first estimate is never a speed for the order. The machine has a finished
/// benchmark of one layer and only an estimate of the other: the order waits for
/// measurements, and the estimate is in no snapshot. Once the full search that follows
/// it is kept, the layer is measured and the preset runs fastest first. (No volume of
/// the estimated layer finishes meanwhile: its processing speed would count, as the
/// panel's speeds do.)
#[test]
fn a_first_estimate_is_no_speed_for_the_order() {
    let mut h = pair_harness();
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "B/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    // g-1's finished benchmark is in the machine's profile before it connects.
    bench(&mut h, "box", "g-1", 1.0);
    let mut p = connect_quick(&mut h, "box");
    let mut w = Worker::default();
    h.at(0.0);
    w.take(&mut h, &mut p);
    // g-1 runs (measured); g-2's estimate is asked for and waits for what is out.
    let est = finish_until_bench(&mut h, &mut p, &mut w);
    assert_eq!(est.spec.id, "g-2", "{est:?}");
    // A volume arrives while it measures: g-1 has a job again, which the configured
    // order runs before g-2's.
    let arrived = h.add("E/V1.cbz", 2);
    h.s.handle(Msg::ArchiveArrived(arrived));
    w.take(&mut h, &mut p);
    // Far faster than g-1's benchmark: were it a speed, g-2 would lead.
    estimate(&mut h, &p, &est, 50.0);
    w.take(&mut h, &mut p);
    assert_eq!(
        h.s.bench_get("g-2", "box")["quick_estimate"]["state"],
        "estimate"
    );
    let view = h.s.run_order_view();
    assert_eq!(view.reason, RunOrderReason::Waiting);
    assert_eq!(rate_of(&h.s, "box", "g-2"), None, "an estimate is no rate");
    assert_eq!(
        rate_of(&h.s, "box", "g-1"),
        Some((1.0, RateBasis::Benchmark))
    );
    assert_eq!(order(&h), (ids(&["g-1", "g-2"]), RunOrderReason::Waiting));
    // Released: the configured order runs, g-1 first. Its volume finishing is the
    // machine's first since the estimate: g-2's full search is asked for and waits for
    // what is out.
    assert!(next_is(&w, "g-1"), "{:?}", w.sent);
    w.finish_next(&mut h, &mut p, 1.0);
    let full = finish_until_bench(&mut h, &mut p, &mut w);
    assert!(
        w.sent.iter().all(|(g, _)| g == "g-1"),
        "no g-2 volume was sent: {:?}",
        w.sent
    );
    assert_eq!(
        w.sent.last(),
        Some(&("g-1".to_string(), "E/V1.cbz".to_string()))
    );
    assert_eq!(rate_of(&h.s, "box", "g-2"), None);
    assert_eq!(order(&h).1, RunOrderReason::Waiting);
    assert_eq!(full.spec.id, "g-2", "{full:?}");
    full_search(&mut h, &p, &full, "g-2", 4.0);
    let got = h.s.bench_get("g-2", "box");
    assert_eq!(got["status"], "verified", "{got:#}");
    assert_eq!(
        rate_of(&h.s, "box", "g-2"),
        Some((4.0, RateBasis::Benchmark)),
        "the kept full search is the rate, not the estimate"
    );
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
}

/// Where the run order and the configured order differ, a new machine's first estimates
/// are asked as its lane walks the rows (the run order), and the full searches that
/// follow them queue in the configured order of the rows (`follow_up_order`).
#[test]
fn full_searches_after_estimates_queue_in_the_configured_order() {
    let mut h = pair_harness();
    h.s.settings.autobench = true;
    for rel in ["A/V1.cbz", "B/V1.cbz", "C/V1.cbz", "D/V1.cbz"] {
        h.add(rel, 2);
    }
    h.at(0.0);
    remember(&mut h, "fast");
    bench(&mut h, "fast", "g-1", 1.0);
    bench(&mut h, "fast", "g-2", 2.0);
    h.at(0.0);
    assert_eq!(order(&h), (ids(&["g-2", "g-1"]), RunOrderReason::Measured));
    let mut p = connect_quick(&mut h, "box");
    let mut w = Worker::default();
    h.at(0.0);
    w.take(&mut h, &mut p);
    let mut asked = Vec::new();
    while let Some(op) = w.benches.pop() {
        asked.push(op.spec.id.clone());
        estimate(&mut h, &p, &op, 3.0);
        w.take(&mut h, &mut p);
    }
    assert_eq!(asked, ids(&["g-2", "g-1"]), "estimates in the run order");
    assert_eq!(order(&h).1, RunOrderReason::Measured, "box adds nothing");
    assert!(next_is(&w, "g-2"), "the run order: {:?}", w.sent);
    w.finish_next(&mut h, &mut p, 1.0);
    let lined: Vec<(String, bool)> = h.s.bench.lines["box"]
        .iter()
        .map(|r| (r.key.clone(), r.quick))
        .collect();
    assert_eq!(
        lined,
        vec![("g-1".to_string(), false), ("g-2".to_string(), false)],
        "the full searches, in the configured order"
    );
}
