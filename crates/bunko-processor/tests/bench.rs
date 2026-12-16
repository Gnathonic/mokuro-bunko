//! Benchmarks through the local link over the fake pipeline: the event stream, the
//! width search, the precision phase, precision-only runs, cancels and failures.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bunko_processor::{
    BenchConfig, FakeConfig, FakePipeline, LocalConfig, LocalLink, LocalProcessor,
};
use bunko_proto::{BenchOp, Event, Op, RowSpec};
use bunko_sched::bench::WindowRules;
use common::{next_event, row, until_exit};
use serde_json::{Map, Value, json};

fn quick() -> BenchConfig {
    BenchConfig {
        budget: Duration::from_secs(60),
        progress_interval: Duration::from_millis(20),
        sample_interval: Duration::from_millis(10),
        rules: WindowRules {
            // A trial's window is this long at least: a late timer or a pause at its end
            // moves its rate by that much over this many seconds, so the longer the
            // steadier.
            min_window_seconds: 0.6,
            short_window_seconds: 0.3,
            ..WindowRules::default()
        },
        workers_budget: Some(3),
        ..BenchConfig::default()
    }
}

/// A stored sample of `n` pages named the way the library names them.
fn sample(dir: &Path, n: usize) -> PathBuf {
    let pages: Vec<(String, Vec<u8>)> = (0..n)
        .map(|i| (format!("{i:04}_Vol_01.jpg"), vec![i as u8; 64]))
        .collect();
    let refs: Vec<(&str, &[u8])> = pages
        .iter()
        .map(|(n, d)| (n.as_str(), d.as_slice()))
        .collect();
    let path = dir.join("bench-x.cbz");
    std::fs::write(&path, common::stored_zip(&refs)).unwrap();
    path
}

fn start(config: FakeConfig, dir: &Path) -> (LocalLink, FakePipeline) {
    let fake = FakePipeline::new(config);
    let link = LocalProcessor::spawn_with(
        std::sync::Arc::new(fake.clone()),
        LocalConfig {
            results_dir: dir.join("results"),
        },
        quick(),
    );
    (link, fake)
}

fn bench_op(bid: &str, spec: RowSpec, sample: &Path, precision_only: bool) -> Op {
    Op::Bench(BenchOp {
        bid: bid.into(),
        spec,
        sample: sample.to_string_lossy().into_owned(),
        pages: 16,
        precision_only,
        budget_seconds: None,
        evidence: bunko_proto::BENCH_EVIDENCE,
        mode: None,
    })
}

fn spec(engine: &str, precision: &str, workers: &[(&str, u32)]) -> RowSpec {
    let mut s = row(engine);
    s.precision = precision.into();
    s.pools.stage_workers = workers.iter().map(|(k, v)| (k.to_string(), *v)).collect();
    s
}

#[derive(Default, Debug)]
struct Seen {
    ready: Option<Map<String, Value>>,
    progress: Vec<Map<String, Value>>,
    /// The phases said after `bench_ready` (`loading`, `measuring`), in order.
    phases: Vec<String>,
    trials: Vec<Map<String, Value>>,
    done: Option<Map<String, Value>>,
    fatal: Option<String>,
    exit: Option<Option<i32>>,
}

fn sort(events: Vec<Event>, bid: &str) -> Seen {
    let mut seen = Seen::default();
    for e in events {
        match e {
            Event::BenchReady { bid: b, detail } if b == bid => seen.ready = Some(detail),
            Event::BenchProgress { bid: b, detail } if b == bid => match detail.get("phase") {
                Some(phase) => seen
                    .phases
                    .push(phase.as_str().unwrap_or_default().to_string()),
                None => seen.progress.push(detail),
            },
            Event::BenchTrial { bid: b, detail } if b == bid => seen.trials.push(detail),
            Event::BenchDone { bid: b, detail } if b == bid => seen.done = Some(detail),
            Event::Fatal { sid, error } if sid == bid => seen.fatal = Some(error),
            Event::Exit { sid, returncode } if sid == bid => seen.exit = Some(returncode),
            other => panic!("unexpected {other:?}"),
        }
    }
    seen
}

/// A stall of the host this long inside a trial's window can turn a ranking (see
/// [`run`]). A runner's pages are otherwise one page time apart to a few milliseconds;
/// a macOS runner's late timers stay well under it.
const STALL: Duration = Duration::from_millis(100);

/// Benchmark one row on the fake: the run's events and the fake it ran on.
///
/// A trial ends at the first page that fills its window, so a stall of the host inside
/// the window is never made up: a trial that had filled `k` page times when the host
/// stopped for `s` reads `k / (k + s)` of its rate. Against a rival `r` times slower,
/// it loses once `s > (r - 1) k` with `k + s` past the window, which a stall of
/// `(r - 1) / r` of the window does at worst: 0.4 s of a 0.6 s window for a 3x gap,
/// and no gap between the fakes' rates gets that past the window's own length. A
/// Windows runner once stalled ~0.7 s between two volumes of a 4 ms GPU trial, and
/// the 12 ms CPU won. So a run in which the fake saw the host stall past [`STALL`]
/// says nothing about the rates the test set, and is run again (twice at most; the
/// last run counts whatever happened in it).
async fn run(config: FakeConfig, spec: RowSpec, precision_only: bool) -> (Seen, FakePipeline) {
    let mut attempt = 1;
    loop {
        let (seen, fake) = run_once(config.clone(), spec.clone(), precision_only).await;
        let stall = fake.worst_stall();
        if stall <= STALL || attempt == 3 {
            return (seen, fake);
        }
        eprintln!("benchmark run {attempt}: the host stalled the fake for {stall:?}; again");
        attempt += 1;
    }
}

async fn run_once(config: FakeConfig, spec: RowSpec, precision_only: bool) -> (Seen, FakePipeline) {
    let dir = tempfile::tempdir().unwrap();
    let path = sample(dir.path(), 16);
    let (mut link, fake) = start(config, dir.path());
    link.ops
        .send(bench_op("bench-1", spec, &path, precision_only))
        .await
        .unwrap();
    let events = until_exit(&mut link.events, "bench-1", 120).await;
    link.shutdown().await;
    assert!(
        !dir.path().join("results").join("bench-1").exists(),
        "the workspace is removed"
    );
    (sort(events, "bench-1"), fake)
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or_else(|| panic!("not a number: {v}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_width_search_widens_what_the_verdict_names_while_it_pays() {
    let config = FakeConfig {
        page_delay: Duration::from_millis(12),
        useful_width: 2,
        ..Default::default()
    };
    // The fake's rate at an engine width (`FakeRunner::page_delay`): the 12 ms page
    // divided by the width up to the useful 2, a quarter slower per worker past it.
    let rate_at = |width: u64| {
        let over = width.saturating_sub(2) as f64;
        width.clamp(1, 2) as f64 / 0.012 / ((4.0 + over) / 4.0)
    };
    // The search decides on measured rates: width 2 (167 p/s) must read >= 1.03 x
    // width 1 (83), and width 3 (133) must not read that against width 2. A host that
    // freezes this process for ~0.1 s at the end of a trial's 0.6 s window (a paused CI
    // VM; the fake makes up lost time with the pages after it, but nothing comes after
    // a window's last page) measures that width slower than it is, and the search then
    // rightly decides otherwise. A run is judged only when every trial measured its
    // width's rate within 10%, near enough that no decision can turn, and is repeated
    // otherwise.
    let mut disturbed = Vec::new();
    let (seen, fake) = loop {
        // The row's own width is NOT what is measured: the search starts from the
        // derivation (1 for the fake).
        let (seen, fake) = run(
            config.clone(),
            spec("fake", "auto-accuracy", &[("engine", 3)]),
            false,
        )
        .await;
        let off: Vec<(u64, f64)> = seen
            .trials
            .iter()
            .filter_map(|t| {
                let width = t["stage_workers"]["engine"].as_u64()?;
                let rate = t["pages_per_second"].as_f64()?;
                ((rate / rate_at(width) - 1.0).abs() > 0.10).then_some((width, rate))
            })
            .collect();
        if off.is_empty() {
            break (seen, fake);
        }
        disturbed.push(off);
        assert!(
            disturbed.len() < 5,
            "no run measured the fake's rates within 10% (width, pages/s): {disturbed:?}"
        );
    };
    assert_eq!(seen.fatal, None);
    assert_eq!(seen.exit, Some(Some(0)));
    let ready = seen.ready.expect("bench_ready");
    assert_eq!(ready["pages"], 16);
    assert_eq!(ready["tunable"], true);
    assert_eq!(ready["max_trials"], 8);
    assert_eq!(ready["stage_keys"], json!(["engine"]));
    assert_eq!(ready["stage_device"], json!({"engine": "cpu"}));
    assert_eq!(ready["min_window_seconds"], 0.6);
    assert!(f(&ready["startup_seconds"]) >= f(&ready["model_load_seconds"]));
    let notes: Vec<(&str, bool)> = seen
        .trials
        .iter()
        .map(|t| (t["note"].as_str().unwrap(), t["accepted"] == true))
        .collect();
    assert_eq!(
        notes,
        [
            ("auto", true),
            ("widen engine to 2", true),
            ("widen engine to 3", false)
        ],
        "{:#?}",
        seen.trials
    );
    let first = &seen.trials[0];
    for key in [
        "n",
        "note",
        "stage_workers",
        "queue_capacity",
        "stage_device",
        "seconds",
        "pages_per_second",
        "window_seconds",
        "pages_measured",
        "passes",
        "short_window",
        "first_emission_at",
        "last_emission_at",
        "accepted",
        "verdict",
        "bottleneck",
        "stages",
        "queues",
        "precision",
        "gpu_busy_pct",
        "cpu_busy_pct",
    ] {
        assert!(first.contains_key(key), "trial lacks {key}: {first:?}");
    }
    assert_eq!(first["stage_workers"], json!({"engine": 1}));
    assert_eq!(
        first["verdict"],
        "engine busy 100% of 1 worker \u{2014} widen engine"
    );
    assert_eq!(first["bottleneck"], "engine");
    assert_eq!(first["stages"][0]["busy_pct"], 100);
    assert_eq!(first["queues"][0]["name"], "engine->out");
    assert!(
        first["window_seconds"].as_f64().unwrap() >= 0.6,
        "the sample is re-fed until the window is long enough: {first:?}"
    );
    assert!(first["passes"].as_u64().unwrap() >= 1);
    // CPU busy (`/proc/stat`) and peak RSS (`getrusage`) are probed on Linux only.
    assert_eq!(
        first["cpu_busy_pct"].is_number(),
        cfg!(target_os = "linux"),
        "{first:?}"
    );
    let done = seen.done.clone().expect("bench_done");
    assert_eq!(done["best"]["trial"], 2);
    assert_eq!(done["best"]["stage_workers"], json!({"engine": 2}));
    assert_eq!(done["best"]["queue_capacity"], json!({}));
    assert_eq!(done["best"]["stage_device"], json!({}));
    let best = f(&done["best"]["pages_per_second"]);
    let baseline = f(&done["baseline"]["pages_per_second"]);
    assert!(
        (f(&done["best"]["speedup"]) - best / baseline).abs() < 1e-3,
        "{done:?}"
    );
    assert!(f(&done["best"]["speedup"]) > 1.5, "{done:?}");
    assert!(baseline > 50.0, "{done:?}");
    assert_eq!(done["precision"], "fp32");
    assert_eq!(done["precision_mode"], "auto-accuracy");
    assert!(!done.contains_key("precision_trials"));
    if cfg!(target_os = "linux") {
        assert!(done["peak_rss_mb"].as_i64().unwrap() > 0);
    } else {
        assert!(done["peak_rss_mb"].is_null());
    }
    assert!(done.contains_key("peak_vram_mb"));
    // Progress came at most every 20 ms, inside trials only.
    assert!(!seen.progress.is_empty());
    assert!(
        seen.progress
            .iter()
            .all(|p| p["trial"].as_u64().unwrap() >= 1)
    );
    // One load for the first runner, one per width tried.
    assert_eq!(fake.opened(), 3);
}

/// The feeds a trial took, from its progress (`pass_index`).
fn feeds_per_trial(seen: &Seen) -> BTreeMap<u64, u64> {
    let mut out = BTreeMap::new();
    for p in &seen.progress {
        let (Some(t), Some(i)) = (p["trial"].as_u64(), p["pass_index"].as_u64()) else {
            continue;
        };
        let e = out.entry(t).or_insert(0);
        *e = (*e).max(i);
    }
    out
}

/// A feed is sized from the measured rate and the next trial starts where the last
/// one ended: no trial creeps towards its window one repeat at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trials_reach_their_window_in_few_feeds() {
    let config = FakeConfig {
        page_delay: Duration::from_millis(12),
        useful_width: 2,
        ..Default::default()
    };
    let (seen, _) = run(config, spec("fake", "auto-accuracy", &[]), false).await;
    assert!(seen.done.is_some(), "{seen:?}");
    let feeds = feeds_per_trial(&seen);
    assert!(feeds.len() >= 2, "{feeds:?}");
    for (trial, n) in &feeds {
        // The first trial: the single pass, then one sized from it (one more when
        // that rate read high). Later ones start at the carried size.
        let most = if *trial == 1 { 3 } else { 2 };
        assert!(*n <= most, "trial {trial} took {n} feeds: {feeds:?}");
    }
    // A feed stops once its window is full.
    for t in &seen.trials {
        assert!(f(&t["window_seconds"]) < 2.0, "{t:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engines_ceiling_bounds_the_search() {
    let config = FakeConfig {
        page_delay: Duration::from_millis(20),
        useful_width: 4,
        width_ceiling: Some(2),
        ..Default::default()
    };
    // Width 2 is twice as fast as width 1 (100 p/s against 50) and must read >= 1.03 x
    // it: it takes a trial measured at under 0.52 x its rate to turn that.
    let (seen, _) = run(config, spec("fake", "auto-accuracy", &[]), false).await;
    let notes: Vec<&str> = seen
        .trials
        .iter()
        .map(|t| t["note"].as_str().unwrap())
        .collect();
    assert_eq!(notes, ["auto", "widen engine to 2"], "{:#?}", seen.trials);
    assert_eq!(
        seen.done.unwrap()["best"]["stage_workers"],
        json!({"engine": 2})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_speed_row_tries_each_candidate_and_keeps_the_fastest() {
    let config = FakeConfig {
        engines: vec!["hayai-nova".into()],
        gpu_formats: Some(vec!["fp32".into(), "fp16".into(), "bf16".into()]),
        precision_page_delay: BTreeMap::from([
            ("bf16".to_string(), Duration::from_millis(10)),
            ("fp16".to_string(), Duration::from_millis(30)),
            ("fp32".to_string(), Duration::from_millis(60)),
        ]),
        // A second worker costs a quarter more per page, so the width search's one
        // trial after the phase is clearly slower, never a near tie.
        useful_width: 1,
        // A second engine worker makes a page 3x slower, not a quarter slower: a stall
        // in the winner's window on a busy runner once let the wider trial read 3% faster.
        crowding: 7,
        ..Default::default()
    };
    // bf16 stays first unless fp16 or fp32 reads 5% faster than it: 3x and 6x slower
    // here, so a trial would have to be measured at a third of its rate (or bf16 at
    // three times its own) to turn the pick.
    let (seen, _) = run(config, spec("hayai-nova", "auto-speed", &[]), false).await;
    assert_eq!(seen.fatal, None);
    let ready = seen.ready.unwrap();
    assert_eq!(ready["max_trials"], 11, "the phase brings its own trials");
    assert_eq!(ready["stage_device"], json!({"engine": "gpu:0"}));
    let notes: Vec<&str> = seen
        .trials
        .iter()
        .map(|t| t["note"].as_str().unwrap())
        .collect();
    assert_eq!(
        &notes[..3],
        ["precision bf16", "precision fp16", "precision fp32"]
    );
    assert_eq!(seen.trials[0]["accepted"], true);
    assert_eq!(seen.trials[1]["accepted"], false);
    assert_eq!(seen.trials[2]["accepted"], false);
    assert_eq!(seen.trials[2]["precision"], "fp32");
    let done = seen.done.unwrap();
    assert_eq!(done["precision"], "bf16");
    assert_eq!(done["precision_mode"], "auto-speed");
    let trials = done["precision_trials"].as_array().unwrap();
    assert_eq!(trials.len(), 3);
    assert_eq!(trials[0]["precision"], "bf16");
    assert_eq!(trials[0]["chosen"], true);
    assert_eq!(trials[2]["chosen"], false);
    assert!(
        done["precision_why"]
            .as_str()
            .unwrap()
            .starts_with("benchmark: bf16 "),
        "{done:?}"
    );
    // The winning precision trial is the width search's baseline.
    assert_eq!(
        done["baseline"]["pages_per_second"],
        trials[0]["pages_per_second"]
    );
    // Every trial after the phase runs at the pick.
    assert!(seen.trials[3..].iter().all(|t| t["precision"] == "bf16"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_that_will_not_load_is_reported_at_zero() {
    let config = FakeConfig {
        engines: vec!["hayai-nova".into()],
        gpu_formats: Some(vec!["fp32".into(), "fp16".into(), "bf16".into()]),
        missing_formats: vec!["fp16".into()],
        precision_page_delay: BTreeMap::from([
            // bf16 is picked unless fp32 reads 5% faster: it is 4x slower.
            ("bf16".to_string(), Duration::from_millis(10)),
            ("fp32".to_string(), Duration::from_millis(40)),
        ]),
        ..Default::default()
    };
    let (seen, _) = run(config, spec("hayai-nova", "auto-speed", &[]), true).await;
    assert_eq!(seen.fatal, None);
    let done = seen.done.unwrap();
    let trials = done["precision_trials"].as_array().unwrap();
    let formats: Vec<&str> = trials
        .iter()
        .map(|t| t["precision"].as_str().unwrap())
        .collect();
    assert_eq!(
        formats,
        ["bf16", "fp16", "fp32"],
        "every candidate, in order"
    );
    assert_eq!(trials[1]["pages_per_second"], 0.0);
    assert_eq!(trials[1]["chosen"], false);
    assert_eq!(done["precision"], "bf16");
    assert_eq!(seen.trials.len(), 2, "no trial for what would not load");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_card_without_native_bf16_tries_no_bf16() {
    // sm_75: bf16 emulated (a package exists, as on RDNA2): balanced has fp32 only.
    let config = FakeConfig {
        engines: vec!["hayai-nova".into()],
        gpu_formats: Some(vec!["fp32".into(), "fp16".into(), "bf16".into()]),
        gpu_arch: Some("sm_75".into()),
        ..Default::default()
    };
    let (seen, _) = run(
        config.clone(),
        spec("hayai-nova", "auto-balanced", &[]),
        false,
    )
    .await;
    let done = seen.done.unwrap();
    assert_eq!(done["precision"], "fp32");
    assert!(!done.contains_key("precision_trials"));
    // auto-speed tries fp16 and fp32, never bf16.
    let (seen, _) = run(config, spec("hayai-nova", "auto-speed", &[]), false).await;
    let done = seen.done.unwrap();
    let tried: Vec<&str> = done["precision_trials"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["precision"].as_str().unwrap())
        .collect();
    assert_eq!(tried, ["fp16", "fp32"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn precision_only_keeps_the_pools_and_tunes_nothing() {
    let config = FakeConfig {
        engines: vec!["paddle-manga".into()],
        gpu_formats: Some(vec!["fp32".into(), "fp16".into(), "bf16".into()]),
        precision_page_delay: BTreeMap::from([
            // At the row's two workers 20 ms and 5 ms a page: fp32 (the later candidate)
            // is picked only when it reads 5% faster than bf16, and it is 4x faster.
            ("bf16".to_string(), Duration::from_millis(40)),
            ("fp32".to_string(), Duration::from_millis(10)),
        ]),
        useful_width: 4,
        ..Default::default()
    };
    let (seen, _) = run(
        config,
        spec("paddle-manga", "auto-balanced", &[("engine", 2)]),
        true,
    )
    .await;
    assert_eq!(seen.fatal, None);
    let ready = seen.ready.unwrap();
    assert_eq!(ready["tunable"], false);
    assert_eq!(ready["max_trials"], 3);
    assert_eq!(seen.trials.len(), 2);
    // The machine's pools exactly as given.
    assert!(
        seen.trials
            .iter()
            .all(|t| t["stage_workers"] == json!({"engine": 2}))
    );
    let done = seen.done.unwrap();
    assert_eq!(done["precision"], "fp32", "fp32 is clearly faster here");
    assert!(
        done["precision_why"]
            .as_str()
            .unwrap()
            .contains("beat bf16"),
        "{done:?}"
    );
    assert_eq!(done["best"]["trial"], 2);
    assert_eq!(done["best"]["stage_workers"], json!({}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_candidate_means_no_phase_and_a_cpu_runs_fp32() {
    let config = FakeConfig {
        engines: vec!["hayai-nova".into()],
        ..Default::default()
    };
    let (seen, _) = run(config, spec("hayai-nova", "auto-speed", &[]), false).await;
    let done = seen.done.unwrap();
    assert_eq!(done["precision"], "fp32");
    assert_eq!(done["precision_mode"], "auto-speed");
    assert!(!done.contains_key("precision_trials"));
    assert_eq!(seen.ready.unwrap()["max_trials"], 8);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_ends_it_with_cancelled_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let path = sample(dir.path(), 16);
    let config = FakeConfig {
        page_delay: Duration::from_millis(20),
        ..Default::default()
    };
    let (mut link, _fake) = start(config, dir.path());
    link.ops
        .send(bench_op("bench-2", row("fake"), &path, false))
        .await
        .unwrap();
    loop {
        if let Event::BenchReady { .. } = next_event(&mut link.events, 10).await {
            break;
        }
    }
    link.ops
        .send(Op::Cancel {
            sid: None,
            claim: None,
            bid: Some("bench-2".into()),
        })
        .await
        .unwrap();
    let rest = until_exit(&mut link.events, "bench-2", 10).await;
    let seen = sort(
        rest.into_iter()
            .filter(|e| !matches!(e, Event::BenchProgress { .. } | Event::BenchTrial { .. }))
            .collect(),
        "bench-2",
    );
    assert_eq!(seen.fatal.as_deref(), Some("cancelled"));
    assert!(seen.done.is_none());
    assert_eq!(seen.exit, Some(Some(1)));
    link.shutdown().await;
}

/// A text-box row the engines put on a GPU: `(seen, opens)` of a benchmark where a page
/// takes `gpu_ms` with the engine on the GPU and `cpu_ms` with it on the CPU.
async fn placement_run(gpu_ms: u64, cpu_ms: u64, spec: RowSpec) -> (Seen, u64) {
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into()]),
        page_delay: Duration::from_millis(gpu_ms),
        cpu_page_delay: Some(Duration::from_millis(cpu_ms)),
        // A wider engine stage is slower, never a hair faster: the width search's
        // trials cannot beat the placement's winner by a slow runner's timing noise.
        useful_width: 1,
        // A second engine worker makes a page 3x slower, not a quarter slower: a stall
        // in the winner's window on a busy runner once let the wider trial read 3% faster.
        crowding: 7,
        ..Default::default()
    };
    let (seen, fake) = run(config, spec, false).await;
    assert_eq!(seen.fatal, None);
    assert_eq!(seen.exit, Some(Some(0)));
    (seen, fake.opened())
}

fn placement_notes(seen: &Seen) -> Vec<(&str, bool, &str)> {
    seen.trials
        .iter()
        .map(|t| {
            (
                t["note"].as_str().unwrap(),
                t["accepted"] == true,
                t["stage_device"]["engine"].as_str().unwrap(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_box_row_on_a_fast_gpu_stays_there() {
    let (seen, _) = placement_run(4, 12, spec("nar-small", "auto-accuracy", &[])).await;
    let ready = seen.ready.as_ref().unwrap();
    assert_eq!(ready["stage_device"], json!({"engine": "gpu:0"}));
    assert_eq!(
        ready["max_trials"], 10,
        "the placement phase brings two trials"
    );
    let notes = placement_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("engine on gpu:0", true, "gpu:0"),
            ("engine on cpu", false, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    assert!(notes[2..].iter().all(|n| n.2 == "gpu:0"), "{notes:?}");
    let done = seen.done.unwrap();
    assert_eq!(done["best"]["stage_device"], json!({}));
    assert_eq!(done["best"]["trial"], 1);
}

/// Why [`run`] runs a stalled benchmark again: the fast GPU of
/// [`a_text_box_row_on_a_fast_gpu_stays_there`] loses its placement when the host stops
/// the fake for 0.7 s early in the GPU trial's window (here before the runner's 30th
/// page: the second feed's 14th, ten pages into its window), and the fake sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stall_inside_a_trial_loses_it_and_the_fake_sees_it() {
    let pause = Duration::from_millis(700);
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into()]),
        page_delay: Duration::from_millis(4),
        cpu_page_delay: Some(Duration::from_millis(12)),
        useful_width: 1,
        crowding: 7,
        stall: Some((30, pause)),
        ..Default::default()
    };
    let (seen, fake) = run_once(config, spec("nar-small", "auto-accuracy", &[]), false).await;
    assert!(fake.worst_stall() >= pause, "{:?}", fake.worst_stall());
    let notes = placement_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("engine on gpu:0", false, "gpu:0"),
            ("engine on cpu", true, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    assert!(f(&seen.trials[0]["window_seconds"]) >= pause.as_secs_f64());
}

/// The fake of [`placement_run`] on a GPU that is still warming up: a sample page its
/// GPU meets for the first time takes `cold_ms` (a GPU library searching kernels for a
/// shape it has not seen), every later one its page time.
fn cold_gpu(gpu_ms: u64, cpu_ms: u64, cold_ms: u64) -> FakeConfig {
    FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into()]),
        page_delay: Duration::from_millis(gpu_ms),
        cpu_page_delay: Some(Duration::from_millis(cpu_ms)),
        cold_page_delay: Some(Duration::from_millis(cold_ms)),
        useful_width: 1,
        crowding: 7,
        ..Default::default()
    }
}

/// The field case: a fast GPU whose library still does its one-time work for each page
/// it meets (120 ms a page the first time, 4 ms after), against a CPU at about 80 pages
/// a second. Its first feed alone would fill a window at ~8 pages a second and lose the
/// engine to the CPU, as the trunk did. A GPU new to the benchmark reads its first pass
/// untimed: the measured feed after it is warm, and the GPU keeps the engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gpu_still_warming_up_reads_its_first_pass_untimed_and_keeps_the_engine() {
    let (seen, _) = run(
        cold_gpu(4, 12, 120),
        spec("nar-small", "auto-accuracy", &[]),
        false,
    )
    .await;
    assert_eq!(seen.fatal, None);
    let notes = placement_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("engine on gpu:0", true, "gpu:0"),
            ("engine on cpu", false, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    let gpu = &seen.trials[0];
    assert_eq!(gpu["untimed_pass"]["pages"], 16, "{gpu:#?}");
    assert_eq!(gpu["untimed_pass"]["complete"], true, "{gpu:#?}");
    // 12 pages new to the GPU at 120 ms: the untimed pass held the one-time work.
    assert!(f(&gpu["untimed_pass"]["seconds"]) >= 1.4, "{gpu:#?}");
    assert!(f(&gpu["pages_per_second"]) > 100.0, "{gpu:#?}");
    // The CPU has no GPU stage, and the later GPU trials run a configuration that read
    // its pass already (widths aside).
    assert!(
        seen.trials[1].get("untimed_pass").is_none(),
        "{:#?}",
        seen.trials[1]
    );
    assert!(
        seen.trials[2..]
            .iter()
            .all(|t| t.get("untimed_pass").is_none())
    );
    let done = seen.done.unwrap();
    assert_eq!(done["outcome"], "complete", "{done:#?}");
    assert_eq!(done["best"]["stage_device"], json!({}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_box_row_on_a_slow_gpu_reads_on_the_cpu() {
    let (seen, opens) = placement_run(12, 4, spec("nar-small", "auto-accuracy", &[])).await;
    let notes = placement_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("engine on gpu:0", false, "gpu:0"),
            ("engine on cpu", true, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    // Every later trial (the width search) runs the engine on the CPU too.
    assert!(notes[2..].iter().all(|n| n.2 == "cpu"), "{notes:?}");
    let done = seen.done.unwrap();
    assert_eq!(done["best"]["stage_device"], json!({"engine": "cpu"}));
    assert_eq!(done["best"]["trial"], 2);
    // The search starts from the CPU trial: it is the baseline.
    assert_eq!(
        done["baseline"]["pages_per_second"],
        seen.trials[1]["pages_per_second"]
    );
    assert_eq!(done["precision"], "fp32");
    assert!(opens >= 2, "the first load and the CPU one: {opens}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cpu_that_wins_the_placement_keeps_the_gpus_precision_pick() {
    // fp16 beats fp32 on the GPU, and the CPU beats both: the row's precision pick (the
    // one the library stores and a GPU session reads at) stays fp16.
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into(), "fp16".into()]),
        precision_page_delay: BTreeMap::from([
            ("fp16".to_string(), Duration::from_millis(6)),
            ("fp32".to_string(), Duration::from_millis(18)),
        ]),
        cpu_page_delay: Some(Duration::from_millis(3)),
        ..Default::default()
    };
    let (seen, _) = run(config, spec("nar-small", "auto-balanced", &[]), false).await;
    assert_eq!(seen.fatal, None);
    let notes: Vec<&str> = seen
        .trials
        .iter()
        .map(|t| t["note"].as_str().unwrap())
        .collect();
    assert_eq!(
        &notes[..3],
        ["precision fp16", "precision fp32", "engine on cpu"],
        "{:#?}",
        seen.trials
    );
    // The CPU trial carries the CPU's own format.
    assert_eq!(seen.trials[2]["precision"], "fp32");
    assert_eq!(seen.trials[2]["accepted"], true);
    let done = seen.done.unwrap();
    assert_eq!(done["precision"], "fp16", "{done:#?}");
    assert_eq!(done["precision_mode"], "auto-balanced");
    let trials = done["precision_trials"].as_array().unwrap();
    let chosen: Vec<(&str, bool)> = trials
        .iter()
        .map(|t| (t["precision"].as_str().unwrap(), t["chosen"] == true))
        .collect();
    assert_eq!(chosen, [("fp16", true), ("fp32", false)]);
    assert!(
        done["precision_why"]
            .as_str()
            .unwrap()
            .starts_with("benchmark: fp16 "),
        "{done:?}"
    );
    assert_eq!(done["best"]["stage_device"], json!({"engine": "cpu"}));
    // The library's pick from what it stores is the measured winner.
    let stored = done.clone();
    assert_eq!(
        bunko_sched::precision::bench_pick(Some(&stored), "auto-balanced").0,
        Some("fp16".into())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pinned_or_cpu_text_box_row_has_no_placement_phase() {
    let mut pinned = spec("nar-small", "auto-accuracy", &[]);
    pinned
        .pools
        .stage_device
        .insert("engine".into(), "gpu:0".into());
    let (seen, _) = placement_run(12, 4, pinned).await;
    assert_eq!(seen.ready.as_ref().unwrap()["max_trials"], 8);
    assert_eq!(seen.trials[0]["note"], "auto");
    assert!(placement_notes(&seen).iter().all(|n| n.2 == "gpu:0"));
    assert_eq!(seen.done.unwrap()["best"]["stage_device"], json!({}));

    // No GPU: the row is on the CPU already.
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        page_delay: Duration::from_millis(4),
        ..Default::default()
    };
    let (seen, _) = run(config, spec("nar-small", "auto-accuracy", &[]), false).await;
    assert_eq!(seen.ready.as_ref().unwrap()["max_trials"], 8);
    assert_eq!(seen.trials[0]["note"], "auto");
}

/// A nar-small row on AnimeText the engines put on a GPU, engine and detect stage: a
/// page takes `gpu_ms`, `engine_cpu_ms` with the engine on the CPU and `detect_cpu_ms`
/// with the detect stage on the CPU.
async fn detect_run(gpu_ms: u64, engine_cpu_ms: u64, detect_cpu_ms: u64, pin_engine: bool) -> Seen {
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into()]),
        page_delay: Duration::from_millis(gpu_ms),
        cpu_page_delay: Some(Duration::from_millis(engine_cpu_ms)),
        detect_cpu_page_delay: Some(Duration::from_millis(detect_cpu_ms)),
        // As in `placement_run`: a wider engine stage never wins by timing noise.
        useful_width: 1,
        // A second engine worker makes a page 3x slower, not a quarter slower: a stall
        // in the winner's window on a busy runner once let the wider trial read 3% faster.
        crowding: 7,
        ..Default::default()
    };
    let mut row = spec("nar-small", "auto-accuracy", &[]);
    row.detector = Some("animetext-blocks".into());
    if pin_engine {
        row.pools
            .stage_device
            .insert("engine".into(), "gpu:0".into());
    }
    let (seen, _) = run(config, row, false).await;
    assert_eq!(seen.fatal, None);
    assert_eq!(seen.exit, Some(Some(0)));
    seen
}

fn detect_notes(seen: &Seen) -> Vec<(&str, bool, &str)> {
    seen.trials
        .iter()
        .map(|t| {
            (
                t["note"].as_str().unwrap(),
                t["accepted"] == true,
                t["stage_device"]["detect"].as_str().unwrap(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gpu_detect_stage_stays_when_the_cpu_is_slower() {
    let seen = detect_run(4, 12, 12, true).await;
    let ready = seen.ready.as_ref().unwrap();
    assert_eq!(
        ready["stage_device"],
        json!({"engine": "gpu:0", "detect": "gpu:0"})
    );
    assert_eq!(
        ready["max_trials"], 10,
        "the detect phase brings two trials"
    );
    let notes = detect_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("detect on gpu:0", true, "gpu:0"),
            ("detect on cpu", false, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    assert!(notes[2..].iter().all(|n| n.2 == "gpu:0"), "{notes:?}");
    let done = seen.done.unwrap();
    assert_eq!(done["best"]["stage_device"], json!({}));
    assert_eq!(done["best"]["trial"], 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_faster_cpu_takes_the_detect_stage() {
    let seen = detect_run(12, 12, 4, true).await;
    let notes = detect_notes(&seen);
    assert_eq!(
        &notes[..2],
        [
            ("detect on gpu:0", false, "gpu:0"),
            ("detect on cpu", true, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    // Every later trial (the width search) detects on the CPU too.
    assert!(notes[2..].iter().all(|n| n.2 == "cpu"), "{notes:?}");
    let done = seen.done.unwrap();
    assert_eq!(done["best"]["stage_device"], json!({"detect": "cpu"}));
    assert_eq!(done["best"]["trial"], 2);
    assert_eq!(
        done["baseline"]["pages_per_second"],
        seen.trials[1]["pages_per_second"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_detect_phase_follows_the_engine_phase() {
    // The engine stays on the GPU; its trial is the detect phase's GPU trial.
    let seen = detect_run(12, 24, 4, false).await;
    assert_eq!(
        seen.ready.as_ref().unwrap()["max_trials"],
        11,
        "two engine trials, one more for the detect stage"
    );
    let notes = detect_notes(&seen);
    assert_eq!(
        &notes[..3],
        [
            ("engine on gpu:0", true, "gpu:0"),
            ("engine on cpu", false, "gpu:0"),
            ("detect on cpu", true, "cpu")
        ],
        "{:#?}",
        seen.trials
    );
    assert!(
        seen.trials[2..]
            .iter()
            .all(|t| t["stage_device"]["engine"] == "gpu:0"),
        "{:#?}",
        seen.trials
    );
    let done = seen.done.unwrap();
    assert_eq!(done["best"]["stage_device"], json!({"detect": "cpu"}));

    // A row that pins its detect stage has no detect phase.
    let config = FakeConfig {
        engines: vec!["nar-small".into()],
        gpu_formats: Some(vec!["fp32".into()]),
        page_delay: Duration::from_millis(12),
        detect_cpu_page_delay: Some(Duration::from_millis(4)),
        ..Default::default()
    };
    let mut row = spec("nar-small", "auto-accuracy", &[]);
    row.detector = Some("animetext-blocks".into());
    for k in ["engine", "detect"] {
        row.pools.stage_device.insert(k.into(), "gpu:0".into());
    }
    let (seen, _) = run(config, row, false).await;
    assert_eq!(seen.ready.as_ref().unwrap()["max_trials"], 8);
    assert_eq!(seen.trials[0]["note"], "auto");
    assert!(detect_notes(&seen).iter().all(|n| n.2 == "gpu:0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_that_will_not_load_and_a_missing_sample_are_fatal() {
    let config = FakeConfig {
        fail_open: Some("could not load hayai-nova: no package".into()),
        ..Default::default()
    };
    let (seen, _) = run(config, row("fake"), false).await;
    assert_eq!(
        seen.fatal.as_deref(),
        Some("could not load hayai-nova: no package")
    );
    assert!(seen.ready.is_none());
    assert_eq!(seen.exit, Some(Some(1)));

    let dir = tempfile::tempdir().unwrap();
    let (mut link, _) = start(FakeConfig::default(), dir.path());
    link.ops
        .send(bench_op(
            "bench-3",
            row("fake"),
            &dir.path().join("gone.cbz"),
            false,
        ))
        .await
        .unwrap();
    let seen = sort(until_exit(&mut link.events, "bench-3", 10).await, "bench-3");
    assert!(
        seen.fatal
            .as_deref()
            .unwrap()
            .starts_with("could not fetch the benchmark sample: there is no "),
        "{seen:?}"
    );
    link.shutdown().await;
}

/// The benchmark's evidence on a scripted pipeline driven by a manual clock: every page
/// time, open, failure and cancel is placed exactly, so each review scenario replays the
/// same way on any host (no real sleeps decide anything).
mod evidence {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bunko_processor::bench::{BenchAbort, BenchRun};
    use bunko_processor::{
        BenchClock, CancelToken, MachineInfo, PagePipeline, PageProgress, PipelineReport,
        QueueReport, ReadyInfo, RunError, StageReport, VolumeMeta, VolumeOutcome, VolumeRunner,
    };
    use bunko_proto::{BenchOp, Catalog, Device, HostInfo};
    use bunko_sched::rate::{Clock, ManualClock};
    use parking_lot::Mutex;

    /// What one runner runs: the format, the devices and the engine stage's width.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Key {
        pub precision: Option<String>,
        pub engine_device: String,
        pub detect_device: Option<String>,
        pub width: u32,
        /// Whether its `ready` says the engine stage's width (a runner may not).
        pub report_width: bool,
    }

    /// One volume a runner was fed: its first and last page index (the runner's own
    /// count) and whether it ended cancelled.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Vol {
        pub first: usize,
        pub last: usize,
        pub cancelled: bool,
    }

    type PageTime = Arc<dyn Fn(&Key, usize) -> f64 + Send + Sync>;
    type PageTest = Arc<dyn Fn(&Key, usize) -> bool + Send + Sync>;
    type OpenHook = Arc<dyn Fn(&mut Key, usize) -> Result<f64, String> + Send + Sync>;
    type StatsHook = Arc<dyn Fn(&Key, usize) -> f64 + Send + Sync>;
    type Midway = Arc<dyn Fn(&Key, usize) -> Option<String> + Send + Sync>;
    pub(super) type Cleanup = Arc<dyn Fn(&Key, usize) -> Option<(f64, Duration)> + Send + Sync>;
    /// The live runners: (open index, format, engine device).
    type Live = Arc<Mutex<Vec<(usize, Option<String>, String)>>>;

    /// `gpu:0` as a GPU the Vulkan runtimes drive alone, with one verdict store that
    /// every open (and anything else on the machine) shares: the runtimes in rank
    /// order, those with a failed verdict out of it. Plain `fp32` names the first one
    /// still in it at the moment a session opens, as the engines name it.
    pub(super) struct Verdicts {
        order: Vec<String>,
        failed: Mutex<BTreeSet<String>>,
        /// Runtimes whose next load fails its self-test (and writes a failed verdict).
        fails_next_load: Mutex<BTreeSet<String>>,
    }

    impl Verdicts {
        pub fn new(order: &[&str]) -> Arc<Self> {
            Arc::new(Verdicts {
                order: order.iter().map(|r| r.to_string()).collect(),
                failed: Mutex::new(BTreeSet::new()),
                fails_next_load: Mutex::new(BTreeSet::new()),
            })
        }

        pub fn fail_next_load(&self, runtime: &str) {
            self.fails_next_load.lock().insert(runtime.into());
        }

        /// Another process's self-test failed it.
        pub fn demote(&self, runtime: &str) {
            self.failed.lock().insert(runtime.into());
        }

        fn default_runtime(&self) -> Option<String> {
            self.ranking().into_iter().next()
        }

        /// The runtimes still in the ranking, in order: one read of the store.
        fn ranking(&self) -> Vec<String> {
            let failed = self.failed.lock();
            self.order
                .iter()
                .filter(|r| !failed.contains(*r))
                .cloned()
                .collect()
        }

        /// The runtime that reads for a session asking `asked` (None: the default): the
        /// one asked, else the next in order that loads.
        fn load(&self, asked: Option<&str>) -> Option<String> {
            let first = asked
                .map(str::to_string)
                .or_else(|| self.default_runtime())?;
            let rest = self.order.iter().filter(|r| **r != first).cloned();
            for rt in std::iter::once(first.clone()).chain(rest) {
                if self.failed.lock().contains(&rt) {
                    continue;
                }
                if self.fails_next_load.lock().remove(&rt) {
                    self.failed.lock().insert(rt);
                    continue;
                }
                return Some(rt);
            }
            None
        }
    }

    /// A pipeline whose pages take `page_time(key, page index)` seconds of the manual
    /// clock. `on_open(key, open index)` may change what a runner really runs (a clamp,
    /// a fallback), refuse to open, or return seconds the load takes on the clock.
    pub(super) struct Scripted {
        pub clock: Arc<ManualClock>,
        pub engines: Vec<String>,
        pub gpu_formats: Option<Vec<String>>,
        pub detect_on_gpu: bool,
        pub derived_width: u32,
        pub width_ceiling: u32,
        pub page_time: PageTime,
        pub fails: Option<PageTest>,
        pub fatal: Option<PageTest>,
        pub on_open: Option<OpenHook>,
        /// `on_stats(key, call index)`: seconds a runner's `stats()` takes on the clock
        /// (the snapshot a trial takes before its first feed).
        pub on_stats: Option<StatsHook>,
        /// `on_overlap(key, call index)`: seconds a runner's `overlap()` takes on the
        /// clock (the last thing a feed asks before it starts).
        pub on_overlap: Option<StatsHook>,
        /// `midway(key, pages read)`: the format the runner reads at by then, when it is
        /// no longer the one it opened with (a GPU runtime that failed over).
        pub midway: Option<Midway>,
        /// The open (by index) at which `cancel` is cancelled, as it returns.
        pub cancel_at_open: Option<(usize, CancelToken)>,
        /// The card holds one recognizer format at a time: an open on the GPU fails while
        /// a live runner holds another format there.
        pub one_format_on_card: bool,
        /// Opens refused because the card held another format.
        pub refused: AtomicUsize,
        /// `gpu:0` is driven by the Vulkan runtimes ([`Verdicts`]); every GPU open says
        /// `fp32` or `fp32@<runtime>` as the engines would.
        pub vulkan: Option<Arc<Verdicts>>,
        /// `gpu:0`'s formats are the ranking's, as the engines list them: `fp32` for the
        /// first runtime, `fp32@<runtime>` for each other.
        pub ranked_catalog: bool,
        /// Runs once, right after the first catalog is built (another process changing
        /// the verdict store then).
        pub after_catalog: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// The sink holds pages in batches of this many: cancelled inside a batch, the
        /// runner still emits the rest of it, at that instant, before it stops.
        pub drain_batch: Option<usize>,
        /// `(page index, seconds)`: before that page the clock moves on by `seconds`
        /// and the runner says nothing until it is cancelled (a silent engine).
        pub hang_at: Option<(usize, f64)>,
        /// Cancelled in a hang, the runner still lets the hung page out (late, at the
        /// clock the hang moved to) before it stops: a page in flight at a cancel.
        pub hang_drains: bool,
        /// `volume_error(key, the runner's page count)`: the volume fails as it opens
        /// (the sample cannot be read again), before any page.
        pub volume_error: Option<PageTest>,
        /// Pages the runner reads past the sample's own (members it counts that the
        /// processor's reading does not), announced and run like the rest.
        pub extra_pages: usize,
        /// `cleanup(key, the runner's page count)` after a volume's last page: its
        /// clean-up moves the clock on by the seconds and takes the real wait before the
        /// volume returns.
        pub cleanup: Option<Cleanup>,
        /// A hang was never cancelled (ten seconds of real time went by).
        pub hung_out: Arc<std::sync::atomic::AtomicBool>,
        /// A hang began.
        pub hung: Arc<std::sync::atomic::AtomicBool>,
        live: Live,
        pub opens: AtomicUsize,
        pub opened: Mutex<Vec<Key>>,
        /// Every volume fed, by every runner, with the runner's key.
        pub volumes: Arc<Mutex<Vec<(Key, Vol)>>>,
    }

    impl Scripted {
        pub fn new(page_time: impl Fn(&Key, usize) -> f64 + Send + Sync + 'static) -> Self {
            Scripted {
                clock: Arc::new(ManualClock::new(1000.0)),
                engines: vec!["fake".into()],
                gpu_formats: None,
                detect_on_gpu: false,
                derived_width: 1,
                width_ceiling: 4,
                page_time: Arc::new(page_time),
                fails: None,
                fatal: None,
                on_open: None,
                on_stats: None,
                on_overlap: None,
                midway: None,
                cancel_at_open: None,
                one_format_on_card: false,
                refused: AtomicUsize::new(0),
                vulkan: None,
                ranked_catalog: false,
                after_catalog: Mutex::new(None),
                drain_batch: None,
                hang_at: None,
                hang_drains: false,
                volume_error: None,
                extra_pages: 0,
                cleanup: None,
                hung_out: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                hung: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                live: Arc::new(Mutex::new(Vec::new())),
                opens: AtomicUsize::new(0),
                opened: Mutex::new(Vec::new()),
                volumes: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl Scripted {
        /// The runners still alive.
        pub fn live_runners(&self) -> usize {
            self.live.lock().len()
        }
    }

    struct Runner {
        drain_batch: Option<usize>,
        hang_at: Option<(usize, f64)>,
        hang_drains: bool,
        volume_error: Option<PageTest>,
        extra_pages: usize,
        cleanup: Option<Cleanup>,
        hung_out: Arc<std::sync::atomic::AtomicBool>,
        hung: Arc<std::sync::atomic::AtomicBool>,
        clock: Arc<ManualClock>,
        key: Key,
        ceiling: u32,
        page_time: PageTime,
        fails: Option<PageTest>,
        fatal: Option<PageTest>,
        on_stats: Option<StatsHook>,
        on_overlap: Option<StatsHook>,
        midway: Option<Midway>,
        stats_calls: AtomicUsize,
        overlap_calls: AtomicUsize,
        volumes: Arc<Mutex<Vec<(Key, Vol)>>>,
        pages: AtomicUsize,
        started: f64,
        id: usize,
        live: Live,
        default_runtime: Option<String>,
    }

    impl Drop for Runner {
        fn drop(&mut self) {
            self.live.lock().retain(|(id, _, _)| *id != self.id);
        }
    }

    impl PagePipeline for Scripted {
        fn bench_catalog(&self, _engine: &str) -> (Catalog, BTreeMap<String, String>) {
            // One read of the store: the catalog and its default runtime agree.
            let ranking = self.vulkan.as_ref().map(|v| v.ranking());
            let catalog = self.catalog(ranking.as_deref());
            let defaults = match (ranking, &self.gpu_formats) {
                (Some(r), Some(_)) => r
                    .into_iter()
                    .next()
                    .map(|rt| BTreeMap::from([("gpu:0".to_string(), rt)]))
                    .unwrap_or_default(),
                _ => BTreeMap::new(),
            };
            (catalog, defaults)
        }

        fn describe(&self) -> MachineInfo {
            let ranking = self.vulkan.as_ref().map(|v| v.ranking());
            MachineInfo {
                host: HostInfo {
                    cpu: "scripted".into(),
                    backend: "cpu".into(),
                    ..Default::default()
                },
                catalog: self.catalog(ranking.as_deref()),
            }
        }

        fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
            self.open_runner(spec)
        }
    }

    impl Scripted {
        /// The catalog, `gpu:0`'s formats from `ranking` when [`Scripted::ranked_catalog`]
        /// is set; then [`Scripted::after_catalog`], once.
        fn catalog(&self, ranking: Option<&[String]>) -> Catalog {
            let mut devices = vec![Device {
                id: "cpu".into(),
                label: "CPU".into(),
                formats: vec!["fp32".into()],
                provider: Some("cpu".into()),
                arch: Some("x86_64".into()),
                format_engines: Default::default(),
            }];
            if let Some(formats) = &self.gpu_formats {
                let formats = match ranking {
                    Some(r) if self.ranked_catalog => r
                        .iter()
                        .enumerate()
                        .map(|(i, rt)| {
                            if i == 0 {
                                "fp32".into()
                            } else {
                                format!("fp32@{rt}")
                            }
                        })
                        .collect(),
                    _ => formats.clone(),
                };
                devices.push(Device {
                    id: "gpu:0".into(),
                    label: "GPU 0".into(),
                    formats,
                    provider: Some("cuda".into()),
                    arch: Some("sm_89".into()),
                    format_engines: Default::default(),
                });
            }
            let catalog = Catalog {
                engines: self.engines.clone(),
                detectors: vec!["ppocr-manga".into(), "animetext-blocks".into()],
                devices,
                engine_revisions: Default::default(),
            };
            if let Some(then) = self.after_catalog.lock().take() {
                then();
            }
            catalog
        }

        fn open_runner(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
            let index = self.opens.fetch_add(1, Ordering::SeqCst);
            let pinned = spec.pools.stage_device.get("engine").map(String::as_str);
            let engine_device = match (pinned, &self.gpu_formats) {
                (Some("cpu"), _) | (_, None) => "cpu".to_string(),
                _ => "gpu:0".to_string(),
            };
            let detect_device = (self.detect_on_gpu
                && spec.detector.as_deref() == Some("animetext-blocks")
                && self.gpu_formats.is_some())
            .then(
                || match spec.pools.stage_device.get("detect").map(String::as_str) {
                    Some("cpu") => "cpu".to_string(),
                    _ => "gpu:0".to_string(),
                },
            );
            let formats = match (&self.gpu_formats, engine_device.as_str()) {
                (Some(f), "gpu:0") => bunko_sched::precision::device_formats(
                    &spec.precision,
                    f,
                    Some("cuda"),
                    Some("sm_89"),
                ),
                _ => {
                    bunko_sched::precision::device_formats(&spec.precision, &[], Some("cpu"), None)
                }
            };
            let precision = if bunko_sched::precision::is_precision_engine(&spec.engine) {
                bunko_sched::precision::resolve_mode(
                    &spec.engine,
                    &spec.precision,
                    Some(&formats),
                    spec.precision_pick.as_deref(),
                    &spec.precision_why,
                )
                .precision
                .or_else(|| Some("fp32".into()))
            } else {
                Some("fp32".into())
            };
            let width = spec
                .pools
                .stage_workers
                .get("engine")
                .copied()
                .unwrap_or(self.derived_width)
                .max(1);
            let mut key = Key {
                precision,
                engine_device,
                detect_device,
                width,
                report_width: true,
            };
            if let Some(hook) = &self.on_open {
                let load = hook(&mut key, index)?;
                if load > 0.0 {
                    self.clock.advance(load);
                }
            }
            let mut default_runtime = None;
            if let Some(v) = &self.vulkan
                && key.engine_device == "gpu:0"
            {
                default_runtime = v.default_runtime();
                let asked = spec
                    .precision_pick
                    .as_deref()
                    .and_then(|p| p.split_once('@'))
                    .map(|(_, rt)| rt);
                let reads = v.load(asked).ok_or("no Vulkan runtime would load")?;
                key.precision = Some(if Some(&reads) == default_runtime.as_ref() {
                    "fp32".into()
                } else {
                    format!("fp32@{reads}")
                });
            }
            if let Some((at, cancel)) = &self.cancel_at_open
                && *at == index
            {
                cancel.cancel();
            }
            {
                let mut live = self.live.lock();
                if self.one_format_on_card
                    && key.engine_device.starts_with("gpu")
                    && live
                        .iter()
                        .any(|(_, p, d)| d.starts_with("gpu") && *p != key.precision)
                {
                    self.refused.fetch_add(1, Ordering::SeqCst);
                    return Err("out of GPU memory: the card holds another format".into());
                }
                live.push((index, key.precision.clone(), key.engine_device.clone()));
            }
            self.opened.lock().push(key.clone());
            Ok(Box::new(Runner {
                clock: self.clock.clone(),
                key,
                ceiling: self.width_ceiling,
                page_time: self.page_time.clone(),
                fails: self.fails.clone(),
                fatal: self.fatal.clone(),
                on_stats: self.on_stats.clone(),
                on_overlap: self.on_overlap.clone(),
                midway: self.midway.clone(),
                stats_calls: AtomicUsize::new(0),
                overlap_calls: AtomicUsize::new(0),
                volumes: self.volumes.clone(),
                pages: AtomicUsize::new(0),
                started: self.clock.monotonic(),
                id: index,
                live: self.live.clone(),
                default_runtime,
                drain_batch: self.drain_batch,
                hang_at: self.hang_at,
                hang_drains: self.hang_drains,
                volume_error: self.volume_error.clone(),
                extra_pages: self.extra_pages,
                cleanup: self.cleanup.clone(),
                hung_out: self.hung_out.clone(),
                hung: self.hung.clone(),
            }))
        }
    }

    impl Runner {
        fn report(&self) -> Option<PipelineReport> {
            // The engine is the bottleneck (busy all the time): the verdict names it.
            let elapsed = (self.clock.monotonic() - self.started).max(0.001);
            let items = self.pages.load(Ordering::SeqCst) as u64;
            Some(PipelineReport {
                elapsed_seconds: elapsed,
                items,
                stages: vec![StageReport {
                    key: "engine".into(),
                    name: "scripted".into(),
                    device: self.key.engine_device.clone(),
                    workers: self.key.width,
                    items,
                    busy_seconds: elapsed * f64::from(self.key.width),
                    utilisation: 1.0,
                    ..Default::default()
                }],
                queues: vec![QueueReport {
                    name: "engine->out".into(),
                    capacity: 1,
                    puts: items,
                    gets: items,
                    ..Default::default()
                }],
            })
        }
    }

    impl VolumeRunner for Runner {
        fn ready(&self) -> ReadyInfo {
            let mut stage_device =
                BTreeMap::from([("engine".to_string(), self.key.engine_device.clone())]);
            if let Some(d) = &self.key.detect_device {
                stage_device.insert("detect".into(), d.clone());
            }
            let stage_workers = if self.key.report_width {
                BTreeMap::from([("engine".to_string(), self.key.width)])
            } else {
                BTreeMap::new()
            };
            ReadyInfo {
                stage_workers,
                stage_device,
                precision: self.key.precision.clone(),
                ..Default::default()
            }
        }

        fn width_ceilings(&self) -> BTreeMap<String, u32> {
            BTreeMap::from([("engine".into(), self.ceiling)])
        }

        fn overlap(&self) -> usize {
            let call = self.overlap_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(hook) = &self.on_overlap {
                let took = hook(&self.key, call);
                if took > 0.0 {
                    self.clock.advance(took);
                }
            }
            1
        }

        fn precision_now(&self) -> Option<String> {
            let midway = self.midway.as_ref()?;
            midway(&self.key, self.pages.load(Ordering::SeqCst))
        }

        fn default_runtime(&self) -> Option<String> {
            self.default_runtime.clone()
        }

        fn stats(&self) -> Option<PipelineReport> {
            let call = self.stats_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(hook) = &self.on_stats {
                let took = hook(&self.key, call);
                if took > 0.0 {
                    self.clock.advance(took);
                }
            }
            self.report()
        }

        fn run_volume(
            &self,
            archive: &Path,
            _meta: &VolumeMeta,
            out: &Path,
            progress: &dyn Fn(PageProgress),
            cancel: &CancelToken,
        ) -> Result<VolumeOutcome, RunError> {
            let pages = bunko_processor::bench::sample_pages(archive).map_err(RunError::Volume)?;
            if self
                .volume_error
                .as_ref()
                .is_some_and(|f| f(&self.key, self.pages.load(Ordering::SeqCst)))
            {
                return Err(RunError::Volume(
                    "the sample could not be opened again".into(),
                ));
            }
            let total = (pages.len() + self.extra_pages) as u32;
            progress(PageProgress::Started { pages: total });
            let first = self.pages.load(Ordering::SeqCst);
            let fed = |cancelled: bool| {
                let last = self.pages.load(Ordering::SeqCst).saturating_sub(1);
                self.volumes.lock().push((
                    self.key.clone(),
                    Vol {
                        first,
                        last,
                        cancelled,
                    },
                ));
            };
            let mut failed = 0;
            for i in 0..total as usize {
                if cancel.is_cancelled() {
                    // The held rest of the batch leaves the sink as it stops.
                    if let Some(batch) = self.drain_batch {
                        let mut done = i as u32;
                        while done < total
                            && !self.pages.load(Ordering::SeqCst).is_multiple_of(batch)
                        {
                            let index = self.pages.fetch_add(1, Ordering::SeqCst);
                            done += 1;
                            if self.fails.as_ref().is_some_and(|f| f(&self.key, index)) {
                                progress(PageProgress::PageFailed { done, total });
                            } else {
                                progress(PageProgress::Page { done, total });
                            }
                        }
                    }
                    fed(true);
                    return Err(RunError::Cancelled);
                }
                if let Some((at, seconds)) = self.hang_at
                    && self.pages.load(Ordering::SeqCst) == at
                {
                    self.hung.store(true, Ordering::SeqCst);
                    self.clock.advance(seconds);
                    let start = std::time::Instant::now();
                    while !cancel.is_cancelled() {
                        if start.elapsed() > std::time::Duration::from_secs(10) {
                            self.hung_out.store(true, Ordering::SeqCst);
                            break;
                        }
                        std::thread::yield_now();
                    }
                    if cancel.is_cancelled() {
                        if self.hang_drains {
                            self.pages.fetch_add(1, Ordering::SeqCst);
                            progress(PageProgress::Page {
                                done: i as u32 + 1,
                                total,
                            });
                        }
                        fed(true);
                        return Err(RunError::Cancelled);
                    }
                }
                let index = self.pages.fetch_add(1, Ordering::SeqCst);
                if self.fatal.as_ref().is_some_and(|f| f(&self.key, index)) {
                    return Err(RunError::Fatal("the scripted recognizer is gone".into()));
                }
                self.clock.advance((self.page_time)(&self.key, index));
                let done = i as u32 + 1;
                if self.fails.as_ref().is_some_and(|f| f(&self.key, index)) {
                    failed += 1;
                    progress(PageProgress::PageFailed { done, total });
                } else {
                    progress(PageProgress::Page { done, total });
                }
            }
            let _ = std::fs::write(out, b"{}");
            if let Some((seconds, wait)) = self
                .cleanup
                .as_ref()
                .and_then(|c| c(&self.key, self.pages.load(Ordering::SeqCst)))
            {
                self.clock.advance(seconds);
                std::thread::sleep(wait);
            }
            fed(false);
            Ok(VolumeOutcome {
                pages: total - failed,
                failed_pages: failed,
                stats: self.report(),
            })
        }
    }

    /// [`production`] bounded to `seconds` of the pipeline's clock.
    pub(super) fn budget(p: &Scripted, seconds: u64) -> BenchConfig {
        BenchConfig {
            budget: Duration::from_secs(seconds),
            ..production(&p.clock)
        }
    }

    /// Production numbers (20 s windows, 10 s short, four warm-up pages, 900 s, eight
    /// trials) on the pipeline's clock.
    pub(super) fn production(clock: &Arc<ManualClock>) -> BenchConfig {
        BenchConfig {
            clock: Some(BenchClock(clock.clone())),
            sample_interval: Duration::from_millis(5),
            ..BenchConfig::default()
        }
    }

    pub(super) fn op(spec: RowSpec) -> BenchOp {
        BenchOp {
            bid: "bench-1".into(),
            spec,
            sample: String::new(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            evidence: bunko_proto::BENCH_EVIDENCE,
            mode: None,
        }
    }

    /// Run `op` over a `pages`-page sample: what it returned and said.
    pub(super) fn bench_with(
        pipeline: &Scripted,
        op: BenchOp,
        config: &BenchConfig,
        pages: usize,
        cancel: &CancelToken,
    ) -> (Result<(), BenchAbort>, Seen) {
        let dir = tempfile::tempdir().unwrap();
        let path = sample(dir.path(), pages);
        let op = BenchOp {
            sample: path.to_string_lossy().into_owned(),
            pages: pages as u32,
            ..op
        };
        let events: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        let say = |e: Event| events.lock().push(e);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let result = BenchRun::new(pipeline, &op, path, work, config, cancel, &say).run();
        (result, sort(events.into_inner(), "bench-1"))
    }

    pub(super) fn bench(pipeline: &Scripted, op: BenchOp, config: &BenchConfig) -> Seen {
        let (result, seen) = bench_with(pipeline, op, config, 32, &CancelToken::new());
        assert_eq!(result, Ok(()), "{seen:#?}");
        seen
    }

    pub(super) fn notes(seen: &Seen) -> Vec<String> {
        seen.trials
            .iter()
            .map(|t| t["note"].as_str().unwrap().to_string())
            .collect()
    }

    /// A row of `engine` (mode `precision`) with no pools.
    pub(super) fn row_of(engine: &str, precision: &str) -> RowSpec {
        spec(engine, precision, &[])
    }

    /// The engine width `w` reads one page in `1 / (10 w)` s up to `useful`, a quarter
    /// slower per worker past it.
    pub(super) fn useful(useful: u32) -> impl Fn(&Key, usize) -> f64 + Send + Sync {
        move |k: &Key, _| {
            let over = k.width.saturating_sub(useful) as f64;
            0.1 / f64::from(k.width.clamp(1, useful)) * (4.0 + over) / 4.0
        }
    }

    // --- the proving tests --------------------------------------------------------------

    /// B1: the CPU fake with useful width 2 through the production defaults (not a
    /// test helper that switched tuning on): the full search ends at width 2, whole,
    /// with the engine stage searched.
    #[test]
    fn production_defaults_tune_a_cpu_pipeline_to_its_useful_width() {
        let p = Scripted::new(useful(2));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["reason"], Value::Null);
        assert_eq!(done["best"]["stage_workers"], json!({"engine": 2}));
        assert_eq!(done["coverage"]["width"]["stop"], "done");
        assert_eq!(
            done["coverage"]["width"]["searched_keys"],
            json!(["engine"])
        );
        assert_eq!(done["target_window_seconds"], 20.0);
        assert!(f(&done["measured_window_seconds"]) >= 20.0);
        assert_eq!(
            notes(&seen),
            ["auto", "widen engine to 2", "widen engine to 3"]
        );
        for t in &seen.trials {
            assert!(f(&t["window_seconds"]) >= 20.0, "{t:#?}");
            assert_eq!(t["failed_pages"], 0);
        }
        // The later loads said `loading`, each trial after them `measuring`.
        assert_eq!(
            seen.phases,
            ["loading", "measuring", "loading", "measuring"],
            "{:?}",
            seen.phases
        );
    }

    /// Processor finding #1: the width-1 baseline ends just before the deadline, and
    /// opening width 2 takes the rest. Width 2 must not be measured after the deadline
    /// (a full window there showing no gain used to end the search "complete").
    #[test]
    fn a_width_trial_that_opens_past_the_deadline_is_not_measured() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            Ok(if k.width == 2 { 300.0 } else { 0.0 })
        }));
        let mut config = production(&p.clock);
        config.budget = Duration::from_secs(120);
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &config);
        assert_eq!(notes(&seen), ["auto"], "{:#?}", seen.trials);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete");
        assert_eq!(done["reason"], "deadline");
        assert_eq!(done["coverage"]["width"]["stop"], "deadline");
        assert_eq!(done["coverage"]["width"]["searched_keys"], json!([]));
        assert_eq!(done["best"]["trial"], 1, "the best so far, for display");
    }

    /// Processor finding #9: the runner clamps width 2 back to 1. Two windows at the
    /// same width are no comparison: width 2 is never measured, no stage counts as
    /// searched, and the search ends whole at the runner's real ceiling.
    #[test]
    fn a_clamped_width_is_never_measured_or_searched() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.width_ceiling = 2;
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            k.width = k.width.min(1);
            Ok(0.0)
        }));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert_eq!(notes(&seen), ["auto"], "{:#?}", seen.trials);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["coverage"]["width"]["searched_keys"], json!([]));
        assert_eq!(done["coverage"]["width"]["performed"], false);
        assert_eq!(done["best"]["stage_workers"], json!({}));
    }

    /// Processor finding #7: with one trial left under the cap, the last permitted
    /// trial ends past the deadline. The cap ended the search, whole; the deadline did
    /// not cut it.
    #[test]
    fn the_trial_cap_ends_a_search_whole_even_past_the_deadline() {
        // Every width pays: the search would widen to its ceiling of 4.
        let p = Scripted::new(|k: &Key, _| 0.1 / f64::from(k.width));
        let mut config = production(&p.clock);
        config.max_trials = 2;
        // The second trial starts in time and ends after it.
        config.budget = Duration::from_secs(60);
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &config);
        assert_eq!(notes(&seen), ["auto", "widen engine to 2"]);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["coverage"]["width"]["stop"], "trial_cap", "{done:#?}");
        assert_eq!(done["outcome"], "complete");
        assert_eq!(done["best"]["stage_workers"], json!({"engine": 2}));
    }

    /// Spec B1: a deadline at every place a search can be cut leaves it incomplete: before
    /// the second format, before the CPU placement, before the detect placement, while
    /// widening and while narrowing.
    #[test]
    fn a_deadline_anywhere_leaves_the_search_incomplete() {
        // The second format.
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.on_open = Some(Arc::new(|_, i| Ok(if i == 1 { 400.0 } else { 0.0 })));
        let seen = bench(&p, op(row_of("hayai-nova", "auto-speed")), &budget(&p, 300));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["coverage"]["precision"]["stop"], "deadline");
        assert_eq!(
            done["coverage"]["precision"]["completed"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(
            done["precision_trials"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["chosen"] == false),
            "nothing is picked: {done:#?}"
        );

        // The CPU placement: its open takes the rest of the time.
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["nar-small".into()];
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            Ok(if k.engine_device == "cpu" { 400.0 } else { 0.0 })
        }));
        let seen = bench(
            &p,
            op(row_of("nar-small", "auto-accuracy")),
            &budget(&p, 300),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["coverage"]["engine_placement"]["stop"], "deadline");
        assert_eq!(done["coverage"]["width"]["stop"], "not_reached");

        // The detect placement.
        let mut p = Scripted::new(|_, _| 0.1);
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.detect_on_gpu = true;
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            Ok(if k.detect_device.as_deref() == Some("cpu") {
                400.0
            } else {
                0.0
            })
        }));
        let mut row = row_of("fake", "auto-accuracy");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row), &budget(&p, 300));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["coverage"]["detect_placement"]["stop"], "deadline");

        // Widening: the time runs out after the first width that paid.
        let p = Scripted::new(|k: &Key, _| 0.1 / f64::from(k.width));
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &budget(&p, 45));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(notes(&seen), ["auto", "widen engine to 2"]);
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["coverage"]["width"]["stop"], "deadline");

        // Narrowing: widening the derived 3 does not pay, narrowing to 2 holds, and the
        // time runs out before narrowing to 1.
        let mut p = Scripted::new(|_, _| 0.1);
        p.derived_width = 3;
        // The second trial ends at about 46 s, the third at about 67 s.
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &budget(&p, 55));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(
            notes(&seen),
            ["auto", "widen engine to 4", "narrow engine to 2"]
        );
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["coverage"]["width"]["stop"], "deadline");

        // A refill the deadline prevented: `a_refill_the_deadline_prevented_leaves_the_trial_cut`.
    }

    /// Processor finding #2: the CPU side of a placement loads, then fails while it is
    /// measured. That is a missing measurement, never an unavailable candidate: the GPU
    /// is not certified. A CPU that will not load at all is unavailable, and the search
    /// finishes whole on the GPU.
    #[test]
    fn a_placement_measurement_that_fails_is_not_an_unavailable_candidate() {
        // The engine stage of a text-box row.
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["nar-small".into()];
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.width_ceiling = 1;
        p.fatal = Some(Arc::new(|k: &Key, i| k.engine_device == "cpu" && i >= 40));
        let seen = bench(
            &p,
            op(row_of("nar-small", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "measurement_failed");
        assert_eq!(
            done["coverage"]["engine_placement"]["stop"],
            "measurement_failed"
        );
        assert_eq!(
            done["coverage"]["engine_placement"]["unavailable"],
            json!([])
        );

        // The detect stage of an AnimeText row.
        let mut p = Scripted::new(|_, _| 0.1);
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        p.fatal = Some(Arc::new(|k: &Key, i| {
            k.detect_device.as_deref() == Some("cpu") && i >= 40
        }));
        let mut row = row_of("fake", "auto-accuracy");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row.clone()), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(
            done["coverage"]["detect_placement"]["stop"],
            "measurement_failed"
        );

        // A CPU that will not load is unavailable: the GPU stays, and it is whole.
        let mut p = Scripted::new(|_, _| 0.1);
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            if k.detect_device.as_deref() == Some("cpu") {
                Err("no detector for the CPU here".into())
            } else {
                Ok(0.0)
            }
        }));
        let seen = bench(&p, op(row), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(
            done["coverage"]["detect_placement"]["unavailable"],
            json!(["cpu"])
        );
        assert_eq!(
            done["coverage"]["detect_placement"]["completed"],
            json!(["gpu:0"])
        );
        assert_eq!(done["best"]["stage_device"], json!({}));
    }

    /// Processor finding #4: a format is credited only when the runner says it ran that
    /// very format on the baseline's device. fp16 that the engines quietly ran on the
    /// CPU (a fallback after the card would not load it) is unavailable, not a GPU fp16
    /// rate; a runner that runs another format for it likewise; a runner that does not
    /// say what it runs is never credited.
    #[test]
    fn a_format_counts_only_where_and_as_it_really_ran() {
        let gpu = || {
            let mut p = Scripted::new(|k: &Key, _| match k.engine_device.as_str() {
                // Faster on the CPU: a CPU rate credited to fp16 would win.
                "cpu" => 0.02,
                _ => 0.1,
            });
            p.engines = vec!["hayai-nova".into()];
            p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
            p.width_ceiling = 1;
            p
        };
        // The baseline loads fp16 on the card; fp32, tried second, falls back to the CPU.
        let mut p = gpu();
        p.on_open = Some(Arc::new(|k: &mut Key, i| {
            if i > 0 && k.precision.as_deref() == Some("fp32") {
                k.engine_device = "cpu".into();
            }
            Ok(0.0)
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        let precision = &done["coverage"]["precision"];
        assert_eq!(precision["unavailable"], json!(["fp32"]), "{done:#?}");
        assert_eq!(precision["completed"], json!(["fp16"]));
        assert_eq!(done["precision"], "fp16");
        assert_eq!(done["outcome"], "complete");
        for t in &seen.trials {
            assert_eq!(t["stage_device"]["engine"], "gpu:0", "{t:#?}");
        }

        // fp32 asked, fp16 run (a backend or package the engines would not use).
        let mut p = gpu();
        p.on_open = Some(Arc::new(|k: &mut Key, i| {
            if i > 0 && k.precision.as_deref() == Some("fp32") {
                k.precision = Some("fp16".into());
            }
            Ok(0.0)
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(
            done["coverage"]["precision"]["unavailable"],
            json!(["fp32"])
        );
        assert_eq!(done["precision"], "fp16");

        // A runner that does not say its format: nothing is credited.
        let mut p = gpu();
        p.on_open = Some(Arc::new(|k: &mut Key, i| {
            if i > 0 {
                k.precision = None;
            }
            Ok(0.0)
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        // fp16 ran on the baseline's runner, which said so; fp32's did not.
        assert_eq!(done["coverage"]["precision"]["completed"], json!(["fp16"]));
    }

    /// Processor finding #5: a cancel that arrives during the last model load (the
    /// second format's; the winner is not loaded again for nothing) is a cancel: no
    /// `bench_done` at all.
    #[test]
    fn a_cancel_during_the_last_load_never_finishes_the_benchmark() {
        let mut p = Scripted::new(|k: &Key, _| match k.precision.as_deref() {
            Some("fp16") => 0.05,
            _ => 0.1,
        });
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.width_ceiling = 1;
        let cancel = CancelToken::new();
        // Opens: the first load (fp16, which its trial reuses), then fp32, the last.
        p.cancel_at_open = Some((1, cancel.clone()));
        let (result, seen) = bench_with(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
            32,
            &cancel,
        );
        assert_eq!(p.opens.load(Ordering::SeqCst), 2, "{:?}", p.opened.lock());
        assert_eq!(result, Err(BenchAbort::Cancelled));
        assert!(seen.done.is_none(), "{:#?}", seen.done);
    }

    /// A page that fails inside a trial's window makes the trial no evidence, even when
    /// the feed is cancelled at its full window before the volume could report it.
    #[test]
    fn a_failed_page_inside_a_window_leaves_the_search_incomplete() {
        let mut p = Scripted::new(|_, _| 0.1);
        // One failure inside the first trial's window, in the volume its full window
        // cancels: that volume never returns its count, only the pages leaving say it.
        p.fails = Some(Arc::new(|_, i| i == 230));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        {
            let volumes = p.volumes.lock();
            let (_, v) = volumes
                .iter()
                .find(|(k, v)| k.width == 1 && v.first <= 230 && 230 <= v.last)
                .expect("a volume read page 230");
            assert!(v.cancelled, "the window cancelled it: {volumes:?}");
        }
        assert_eq!(seen.trials[0]["failed_pages"], 1, "{:#?}", seen.trials);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete");
        assert_eq!(done["reason"], "failed_pages");
    }

    /// Mixed versions: a library that predates the evidence (`evidence` 0) stores every
    /// `bench_done`. It hears a search that did not finish as `fatal`, and keeps what it
    /// had; a finished one as before.
    #[test]
    fn a_library_that_checks_no_evidence_never_hears_an_unfinished_search_as_done() {
        let p = Scripted::new(|_, _| 0.1);
        let mut config = production(&p.clock);
        config.budget = Duration::from_secs(3);
        let mut legacy = op(row_of("fake", "auto-accuracy"));
        legacy.evidence = 0;
        let (result, seen) = bench_with(&p, legacy.clone(), &config, 32, &CancelToken::new());
        assert!(seen.done.is_none());
        match result {
            Err(BenchAbort::Fatal(e)) => {
                assert!(e.contains("did not finish its search (deadline)"), "{e}")
            }
            other => panic!("{other:?}"),
        }
        // Finished: said as `bench_done`, as an older processor said it.
        let p = Scripted::new(useful(2));
        let seen = bench(&p, legacy, &production(&p.clock));
        assert_eq!(seen.done.expect("bench_done")["outcome"], "complete");
    }

    /// Processor finding #12: decisions are made on the measured rates; four decimals
    /// are for display and the wire. A GPU at 0.94996 pages/s is more than 5% slower
    /// than a CPU at 1.0, so the CPU wins (rounded first, 0.9500 would tie and keep the
    /// GPU). At 0.95004 the GPU keeps the tie. The format phase likewise: fp16, tried
    /// first, at 0.94996 against fp32 at 1.0 is no tie, and fp32 is picked.
    #[test]
    fn a_placement_is_decided_on_the_measured_rates() {
        for (fp16_rate, picked) in [(0.94996, "fp32"), (0.95004, "fp16")] {
            let mut p = Scripted::new(move |k: &Key, _| match k.precision.as_deref() {
                Some("fp16") => 1.0 / fp16_rate,
                _ => 1.0,
            });
            p.engines = vec!["hayai-nova".into()];
            p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
            p.width_ceiling = 1;
            let seen = bench(
                &p,
                op(row_of("hayai-nova", "auto-speed")),
                &production(&p.clock),
            );
            assert_eq!(notes(&seen)[0], "precision fp16");
            let done = seen.done.clone().expect("bench_done");
            assert_eq!(done["outcome"], "complete", "{done:#?}");
            assert_eq!(done["precision"], picked, "{fp16_rate}: {:#?}", seen.trials);
        }
        for (gpu_rate, cpu_wins) in [(0.94996, true), (0.95004, false)] {
            let mut p = Scripted::new(move |k: &Key, _| match k.engine_device.as_str() {
                "cpu" => 1.0,
                _ => 1.0 / gpu_rate,
            });
            p.engines = vec!["nar-small".into()];
            p.gpu_formats = Some(vec!["fp32".into()]);
            p.width_ceiling = 1;
            let seen = bench(
                &p,
                op(row_of("nar-small", "auto-accuracy")),
                &production(&p.clock),
            );
            let done = seen.done.clone().expect("bench_done");
            assert_eq!(done["outcome"], "complete", "{done:#?}");
            let moved = if cpu_wins {
                json!({"engine": "cpu"})
            } else {
                json!({})
            };
            assert_eq!(
                done["best"]["stage_device"], moved,
                "{gpu_rate}: {:#?}",
                seen.trials
            );
        }
    }

    /// Processor finding #11: a refill the deadline prevented leaves the trial cut, even
    /// when its feeds together span a full window. Feed one reads 32 pages at 0.5 s (a
    /// short window); feed two reads three passes at 0.125 s (short again, 10.9 s), and
    /// the deadline passes during it, so the larger feed that would have followed never
    /// runs. The two feeds together span 23.5 s, at a rate neither feed had.
    #[test]
    fn a_refill_the_deadline_prevented_leaves_the_trial_cut() {
        let pipeline = || {
            let mut p = Scripted::new(|_, i| if i < 36 { 0.5 } else { 0.125 });
            p.width_ceiling = 1;
            p
        };
        let p = pipeline();
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &budget(&p, 28));
        let t = &seen.trials[0];
        assert!(
            t["passes"].as_u64().unwrap() > 1,
            "the second feed ran: {t:#?}"
        );
        assert!(
            f(&t["window_seconds"]) >= 20.0,
            "together they span it: {t:#?}"
        );
        assert_eq!(t["cut_by_deadline"], true, "{t:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "deadline");

        // Unbounded, the next feed runs and the trial is whole.
        let p = pipeline();
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert_eq!(
            seen.trials[0]["cut_by_deadline"], false,
            "{:#?}",
            seen.trials
        );
        assert_eq!(seen.done.expect("bench_done")["outcome"], "complete");

        // A library that checks no evidence hears the cut one as fatal.
        let p = pipeline();
        let mut legacy = op(row_of("fake", "auto-accuracy"));
        legacy.evidence = 0;
        let (result, seen) = bench_with(&p, legacy, &budget(&p, 28), 32, &CancelToken::new());
        assert!(seen.done.is_none(), "{:#?}", seen.done);
        assert!(
            matches!(&result, Err(BenchAbort::Fatal(e)) if e.contains("(deadline)")),
            "{result:?}"
        );
    }

    /// Processor finding #1: the deadline passes while a width trial prepares (the
    /// snapshot it takes before its first feed blocks). Nothing of that trial is fed:
    /// the search stops short at the deadline rather than measuring past it.
    #[test]
    fn a_deadline_that_passes_while_a_trial_prepares_leaves_it_unfed() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.on_stats = Some(Arc::new(|k: &Key, call| {
            if k.width == 2 && call == 0 {
                100.0
            } else {
                0.0
            }
        }));
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &budget(&p, 60));
        assert_eq!(notes(&seen), ["auto"], "{:#?}", seen.trials);
        let fed = p
            .volumes
            .lock()
            .iter()
            .filter(|(k, _)| k.width == 2)
            .count();
        assert_eq!(fed, 0, "width 2 was never fed");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "deadline");
        assert_eq!(done["coverage"]["width"]["stop"], "deadline");
    }

    /// Processor finding #1, round three: the deadline passes inside the feed's own
    /// preparation (after the trial's last check, before its first page). The feed's
    /// start is the reading that admits it, so that feed never runs: a baseline whose
    /// one feed would fill its window on its own is not measured past the deadline.
    #[test]
    fn a_feed_that_would_start_past_the_deadline_never_runs() {
        let mut p = Scripted::new(|_, _| 1.0);
        p.width_ceiling = 1;
        // Call 0 is the discarded warm-up's feed, call 1 the baseline's first.
        p.on_overlap = Some(Arc::new(
            |_: &Key, call| if call == 1 { 100.0 } else { 0.0 },
        ));
        let (result, seen) = bench_with(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &budget(&p, 60),
            32,
            &CancelToken::new(),
        );
        let fed = p.volumes.lock().len();
        assert_eq!(fed, 1, "only the warm-up was fed: {:?}", p.volumes.lock());
        assert!(seen.trials.is_empty(), "{:#?}", seen.trials);
        assert_ne!(
            seen.done.as_ref().map(|d| d["outcome"].clone()),
            Some(json!("complete")),
            "{result:?} {:#?}",
            seen.done
        );
    }

    /// The bench's clock: the pipeline's, until it is armed. Then the first reading is
    /// the pipeline's and every later one `jump` seconds on (the deadline passing
    /// between two readings, with nothing on the pipeline's clock in between).
    struct Stepping {
        inner: Arc<ManualClock>,
        armed: AtomicUsize,
        jump: f64,
    }

    impl Clock for Stepping {
        fn time(&self) -> f64 {
            self.inner.time()
        }

        fn monotonic(&self) -> f64 {
            let now = self.inner.monotonic();
            match self.armed.load(Ordering::SeqCst) {
                0 => now,
                1 => {
                    self.armed.store(2, Ordering::SeqCst);
                    now
                }
                _ => now + self.jump,
            }
        }
    }

    /// Processor finding #1 (the check before a width trial opens): the deadline passes
    /// between the width loop's check and the trial's own. Nothing is opened for that
    /// trial: no load starts past the deadline, rather than opening and then refusing to
    /// measure what it loaded.
    #[test]
    fn a_width_trial_never_opens_once_the_deadline_has_passed() {
        let p = Scripted::new(useful(2));
        let clock = Arc::new(Stepping {
            inner: p.clock.clone(),
            armed: AtomicUsize::new(0),
            jump: 10_000.0,
        });
        let config = BenchConfig {
            clock: Some(BenchClock(clock.clone())),
            ..production(&p.clock)
        };
        let dir = tempfile::tempdir().unwrap();
        let path = sample(dir.path(), 32);
        let op = BenchOp {
            sample: path.to_string_lossy().into_owned(),
            pages: 32,
            ..op(row_of("fake", "auto-accuracy"))
        };
        let events: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        // The baseline said: the next reading is the width loop's, the one after it the
        // trial's.
        let say = |e: Event| {
            if matches!(&e, Event::BenchTrial { .. }) {
                clock
                    .armed
                    .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                    .ok();
            }
            events.lock().push(e);
        };
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let cancel = CancelToken::new();
        let result = BenchRun::new(&p, &op, path, work, &config, &cancel, &say).run();
        let seen = sort(events.into_inner(), "bench-1");
        assert_eq!(result, Ok(()), "{seen:#?}");
        assert_eq!(notes(&seen), ["auto"], "{:#?}", seen.trials);
        let wider: Vec<Key> = p
            .opened
            .lock()
            .iter()
            .filter(|k| k.width > 1)
            .cloned()
            .collect();
        assert!(wider.is_empty(), "opened past the deadline: {wider:?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "deadline");
    }

    /// Processor finding #1: the winning format is not loaded again when nothing
    /// follows that needs it, and no load starts past the deadline.
    #[test]
    fn the_winning_format_is_never_loaded_again_for_nothing() {
        let pipeline = |ceiling: u32| {
            let mut p = Scripted::new(|k: &Key, _| match k.precision.as_deref() {
                Some("fp16") => 0.05,
                _ => 0.1,
            });
            p.engines = vec!["hayai-nova".into()];
            p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
            p.width_ceiling = ceiling;
            p
        };
        // One width only: the format phase is the whole search.
        let p = pipeline(1);
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["precision"], "fp16");
        assert_eq!(p.opens.load(Ordering::SeqCst), 2, "{:?}", p.opened.lock());

        // Widths to search, but the deadline passed during the last format's trial:
        // nothing is loaded after it.
        let p = pipeline(4);
        let seen = bench(&p, op(row_of("hayai-nova", "auto-speed")), &budget(&p, 40));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "deadline");
        assert_eq!(p.opens.load(Ordering::SeqCst), 2, "{:?}", p.opened.lock());
    }

    /// Processor finding #14: the winning format ran with its detect stage on the GPU,
    /// and every later load detects on the CPU (the card has no room left). The other
    /// format, which loaded that way, did not run here as asked; the detect placement
    /// the winner owes is still measured, never skipped as not applicable.
    #[test]
    fn a_detector_fallback_on_a_later_load_never_skips_the_placement_owed() {
        let mut p = Scripted::new(|k: &Key, _| {
            match (k.precision.as_deref(), k.detect_device.as_deref()) {
                (_, Some("cpu")) => 0.2,
                (Some("fp16"), _) => 0.05,
                _ => 0.1,
            }
        });
        p.engines = vec!["paddle-manga".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        p.on_open = Some(Arc::new(|k: &mut Key, i| {
            if i >= 1 {
                k.detect_device = Some("cpu".into());
            }
            Ok(0.0)
        }));
        let mut row = row_of("paddle-manga", "auto-speed");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        let detect = &done["coverage"]["detect_placement"];
        assert_eq!(detect["completed"], json!(["gpu:0", "cpu"]), "{done:#?}");
        assert_eq!(detect["stop"], "done");
        assert_eq!(done["outcome"], "complete");
        assert_eq!(
            done["coverage"]["precision"]["unavailable"],
            json!(["fp32"]),
            "fp32 loaded with its detect stage moved"
        );
        assert_eq!(done["precision"], "fp16");
        assert_eq!(
            done["best"]["stage_device"],
            json!({}),
            "the GPU detects faster"
        );
    }

    /// A paddle-manga row with animetext-blocks detecting on the GPU, fp16 faster than
    /// fp32 (which runs last, and loses).
    fn detect_row() -> (Scripted, RowSpec) {
        let mut p = Scripted::new(|k: &Key, _| {
            match (k.precision.as_deref(), k.detect_device.as_deref()) {
                (_, Some("cpu")) => 0.2,
                (Some("fp16"), _) => 0.05,
                _ => 0.1,
            }
        });
        p.engines = vec!["paddle-manga".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        let mut row = row_of("paddle-manga", "auto-speed");
        row.detector = Some("animetext-blocks".into());
        (p, row)
    }

    /// Processor finding #16: the losing format is not left on the card once the
    /// format phase settles. On a card that holds one format at a time, the detector's
    /// CPU side still opens and is measured; it is never called unavailable because the
    /// loser was still resident.
    #[test]
    fn a_losing_format_never_stays_on_the_card_after_the_format_phase() {
        let (mut p, row) = detect_row();
        p.one_format_on_card = true;
        let seen = bench(&p, op(row), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["precision"], "fp16", "{done:#?}");
        assert_eq!(
            done["coverage"]["precision"]["completed"],
            json!(["fp16", "fp32"]),
            "the loser ran last"
        );
        assert_eq!(
            p.refused.load(Ordering::SeqCst),
            0,
            "an open found the loser resident: {:?}",
            p.opened.lock()
        );
        let detect = &done["coverage"]["detect_placement"];
        assert_eq!(detect["completed"], json!(["gpu:0", "cpu"]), "{done:#?}");
        assert_eq!(detect["unavailable"], json!([]));
        assert_eq!(done["outcome"], "complete");
        // What is left loaded at the end is the winner's.
        let live = p.live.lock().clone();
        assert!(
            live.iter().all(|(_, f, _)| f.as_deref() == Some("fp16")),
            "{live:?}"
        );
    }

    /// Processor finding #16: the detector's CPU side is compared with the winner only
    /// when its runner keeps the winner's recognizer (device and format). A load that
    /// changed the recognizer (another format, or the CPU) ends the comparison
    /// unverified; the CPU side is never credited, nor an engine move it brought.
    #[test]
    fn a_detector_comparison_holds_only_with_the_winners_recognizer() {
        for (case, change) in [
            (
                "another format",
                (|k: &mut Key| k.precision = Some("fp32".into())) as fn(&mut Key),
            ),
            ("the recognizer on the CPU", |k: &mut Key| {
                k.engine_device = "cpu".into()
            }),
        ] {
            let (mut p, row) = detect_row();
            p.on_open = Some(Arc::new(move |k: &mut Key, _| {
                if k.detect_device.as_deref() == Some("cpu") {
                    change(k);
                }
                Ok(0.0)
            }));
            let seen = bench(&p, op(row), &production(&p.clock));
            let done = seen.done.clone().expect("bench_done");
            assert_eq!(done["outcome"], "incomplete", "{case}: {done:#?}");
            assert_eq!(done["reason"], "unverified", "{case}");
            let detect = &done["coverage"]["detect_placement"];
            assert_eq!(detect["stop"], "unverified", "{case}");
            assert_eq!(detect["completed"], json!(["gpu:0"]), "{case}");
            let devices = &done["best"]["stage_device"];
            assert!(
                devices.get("detect").is_none() && devices.get("engine").is_none(),
                "{case}: {devices}"
            );
            assert!(
                seen.trials
                    .iter()
                    .all(|t| !(t["note"].as_str().unwrap().contains("cpu")
                        && t["accepted"] == json!(true))),
                "{case}: {:#?}",
                seen.trials
            );
        }
    }

    /// Processor finding #9: a width counts as searched only between two trials whose
    /// runners said every width, on the same devices and format, differing in that
    /// width alone.
    #[test]
    fn a_width_is_searched_only_against_a_comparable_trial() {
        let check = |p: &Scripted, case: &str, searched: Value| {
            let seen = bench(
                p,
                op(row_of("fake", "auto-accuracy")),
                &production(&p.clock),
            );
            let done = seen.done.clone().expect("bench_done");
            assert_eq!(done["outcome"], "incomplete", "{case}: {done:#?}");
            assert_eq!(done["reason"], "unverified", "{case}");
            assert_eq!(
                done["coverage"]["width"]["searched_keys"], searched,
                "{case}"
            );
        };
        // The first runner does not say its engine width (it runs 2): nothing can be
        // compared with it.
        let mut p = Scripted::new(|_, _| 0.1);
        p.derived_width = 2;
        p.on_open = Some(Arc::new(|k: &mut Key, i| {
            if i == 0 {
                k.report_width = false;
            }
            Ok(0.0)
        }));
        check(&p, "a width not said", json!([]));

        // Width 2 opens on the CPU (the card would not take a second worker).
        let mut p = Scripted::new(|k: &Key, _| match k.engine_device.as_str() {
            "cpu" => 0.02,
            _ => 0.1,
        });
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            if k.width == 2 {
                k.engine_device = "cpu".into();
            }
            Ok(0.0)
        }));
        check(&p, "another device", json!([]));

        // Width 2 opens at another format.
        let mut p = Scripted::new(|k: &Key, _| match k.precision.as_deref() {
            Some("fp16") => 0.02,
            _ => 0.1,
        });
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            if k.width == 2 {
                k.precision = Some("fp16".into());
            }
            Ok(0.0)
        }));
        check(&p, "another format", json!([]));

        // Narrowing: widening the derived 2 to 3 does not pay, and width 1 opens on the
        // CPU.
        let mut p = Scripted::new(|k: &Key, _| match k.engine_device.as_str() {
            "cpu" => 0.02,
            _ => 0.1,
        });
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.derived_width = 2;
        p.width_ceiling = 3;
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            if k.width == 1 {
                k.engine_device = "cpu".into();
            }
            Ok(0.0)
        }));
        // Widening to 3 was a fair comparison; narrowing to 1 is none.
        check(&p, "another device, narrowing", json!(["engine"]));
    }

    /// Processor finding #4: the runtime fails over to another midway through a format's
    /// window (its first reads on one, the rest on the other). The rate belongs to
    /// neither format: the format phase cannot finish.
    #[test]
    fn a_format_that_changes_midway_through_its_window_is_no_evidence() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.width_ceiling = 1;
        p.midway = Some(Arc::new(|k: &Key, pages| {
            (k.precision.as_deref() == Some("fp16") && pages >= 20).then(|| "fp32".to_string())
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        let completed = done["coverage"]["precision"]["completed"].clone();
        assert!(
            !completed.as_array().unwrap().contains(&json!("fp16")),
            "{completed}"
        );
    }

    /// A benchmark the library bounds (`budget_seconds`) starts no trial past it and
    /// reports the best measured so far, as a search that did not finish.
    #[test]
    fn a_bounded_benchmark_ends_with_the_best_so_far() {
        let mut p = Scripted::new(|_, _| 0.1);
        // Opening width 2 takes the rest of the bound.
        p.on_open = Some(Arc::new(|k: &mut Key, _| {
            Ok(if k.width == 2 { 30.0 } else { 0.0 })
        }));
        let mut bounded = op(row_of("fake", "auto-accuracy"));
        bounded.budget_seconds = Some(40.0);
        let seen = bench(&p, bounded, &production(&p.clock));
        assert_eq!(notes(&seen), ["auto"], "{:#?}", seen.trials);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["best"]["trial"], 1);
        assert!(f(&done["best"]["pages_per_second"]) > 0.0);
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "deadline");
        assert_eq!(done["coverage"]["width"]["stop"], "deadline");
        assert_eq!(done["coverage"]["width"]["searched_keys"], json!([]));
    }

    /// Replays of ordinary searches: a width that measures slower over a full window is
    /// turned down and the search still ends whole; a pool wider than it is useful is
    /// narrowed back; a sample whose pages all leave at one instant measures no rate.
    #[test]
    fn ordinary_searches_end_whole_or_say_why() {
        // Slower when widened: kept at 1, whole.
        let p = Scripted::new(|k: &Key, _| 0.1 * f64::from(k.width));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(notes(&seen), ["auto", "widen engine to 2"]);
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["best"]["stage_workers"], json!({}));
        assert_eq!(
            done["coverage"]["width"]["searched_keys"],
            json!(["engine"])
        );

        // Derived 3, useful 1: narrowed to 1 while it holds.
        let mut p = Scripted::new(useful(1));
        p.derived_width = 3;
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["best"]["stage_workers"], json!({"engine": 1}));

        // No time passes between pages: there is no rate to decide on.
        let p = Scripted::new(|_, _| 0.0);
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "no_rate");
    }

    /// A result echoes the request it answers: its benchmark id, whether only the
    /// precision was measured, and the row exactly as it was sent.
    #[test]
    fn a_result_echoes_the_request_it_answers() {
        let p = Scripted::new(useful(2));
        let asked = op(row_of("fake", "auto-accuracy"));
        let seen = bench(&p, asked.clone(), &production(&p.clock));
        let done = seen.done.expect("bench_done");
        assert_eq!(
            done["request"],
            json!({
                "bid": "bench-1",
                "precision_only": false,
                "spec": serde_json::to_value(&asked.spec).unwrap(),
            }),
            "{done:#?}"
        );
    }

    fn strs(v: &Value) -> Vec<&str> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect()
    }

    /// Processor finding #4: on a GPU the Vulkan runtimes drive alone, ncnn fails its
    /// first load and WebGPU reads. The first runner says `fp32@webgpu`; the next open,
    /// for plain `fp32`, finds WebGPU first in the shared verdict store and would call
    /// it `fp32`. One name for two readers: the benchmark ends unverified there, and
    /// neither candidate is credited to the wrong reader nor called unavailable.
    #[test]
    fn a_plain_format_that_names_another_runtime_between_opens_ends_unverified() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp32@webgpu".into()]);
        let store = Verdicts::new(&["ncnn", "webgpu"]);
        store.fail_next_load("ncnn");
        p.vulkan = Some(store);
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        let cov = &done["coverage"]["precision"];
        assert_eq!(cov["stop"], "unverified", "{done:#?}");
        assert!(
            !strs(&cov["completed"]).contains(&"fp32"),
            "plain fp32 was never read by ncnn: {cov:#?}"
        );
        assert_eq!(cov["unavailable"], json!([]), "WebGPU did run: {cov:#?}");
        let opened: Vec<_> = p
            .opened
            .lock()
            .iter()
            .map(|k| k.precision.clone())
            .collect();
        assert_eq!(
            opened,
            [Some("fp32@webgpu".to_string()), Some("fp32".to_string())],
            "nothing opens after the rename"
        );

        // Another process demotes ncnn before `fp32@webgpu` opens: WebGPU reads it as
        // asked, but is now called plain `fp32`. It did run: never unavailable.
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp32@webgpu".into()]);
        let store = Verdicts::new(&["ncnn", "webgpu"]);
        p.vulkan = Some(store.clone());
        p.on_open = Some(Arc::new(move |_, i| {
            if i == 1 {
                store.demote("ncnn");
            }
            Ok(0.0)
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        let cov = &done["coverage"]["precision"];
        assert_eq!(cov["stop"], "unverified", "{done:#?}");
        assert_eq!(cov["completed"], json!(["fp32"]), "{cov:#?}");
        assert_eq!(cov["unavailable"], json!([]), "WebGPU did run: {cov:#?}");
    }

    /// Processor finding #4: another process demotes ncnn between two clean windows.
    /// Both runners say `fp32`, but the second reads on WebGPU: the width comparison
    /// (and the detector's, likewise) is between two readers and ends unverified.
    #[test]
    fn a_verdict_that_changes_between_two_windows_never_makes_a_comparison() {
        let width_run = |demote_at: Option<usize>| {
            let mut p = Scripted::new(useful(2));
            p.gpu_formats = Some(vec!["fp32".into()]);
            let store = Verdicts::new(&["ncnn", "webgpu"]);
            p.vulkan = Some(store.clone());
            p.on_open = Some(Arc::new(move |_, i| {
                if Some(i) == demote_at {
                    store.demote("ncnn");
                }
                Ok(0.0)
            }));
            p
        };
        // The store unchanged: the same search finishes whole on ncnn.
        let p = width_run(None);
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(
            done["coverage"]["width"]["searched_keys"],
            json!(["engine"])
        );

        // Between the width windows.
        let p = width_run(Some(1));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(notes(&seen), ["auto", "widen engine to 2"], "{done:#?}");
        assert!(
            seen.trials.iter().all(|t| t["precision"] == "fp32"),
            "one name for both: {:#?}",
            seen.trials
        );
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        assert_eq!(done["coverage"]["width"]["stop"], "unverified");
        assert_eq!(done["coverage"]["width"]["searched_keys"], json!([]));

        // Between the detector's GPU and CPU windows.
        let (mut p, row) = detect_row();
        p.gpu_formats = Some(vec!["fp32".into()]);
        let store = Verdicts::new(&["ncnn", "webgpu"]);
        p.vulkan = Some(store.clone());
        p.on_open = Some(Arc::new(move |k: &mut Key, _| {
            if k.detect_device.as_deref() == Some("cpu") {
                store.demote("ncnn");
            }
            Ok(0.0)
        }));
        let seen = bench(&p, op(row), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        let detect = &done["coverage"]["detect_placement"];
        assert_eq!(detect["stop"], "unverified", "{done:#?}");
        assert_eq!(detect["completed"], json!(["gpu:0"]));
    }

    /// Processor finding #17: a precision-only run with `fp32` and `fp32@ncnn`
    /// advertised, where every open reads on WebGPU. Neither candidate ran, so the
    /// contest has no winner: the result is incomplete with none chosen, and a library
    /// that does not check the evidence hears no result at all.
    #[test]
    fn a_precision_contest_with_no_measured_candidate_ends_unverified() {
        let scripted = || {
            let mut p = Scripted::new(|_, _| 0.1);
            p.engines = vec!["hayai-nova".into()];
            p.gpu_formats = Some(vec!["fp32".into(), "fp32@ncnn".into()]);
            p.on_open = Some(Arc::new(|k: &mut Key, _| {
                if k.engine_device == "gpu:0" {
                    k.precision = Some("fp32@webgpu".into());
                }
                Ok(0.0)
            }));
            p
        };
        let asked = BenchOp {
            precision_only: true,
            ..op(row_of("hayai-nova", "auto-speed"))
        };
        let p = scripted();
        let seen = bench(&p, asked.clone(), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        let cov = &done["coverage"]["precision"];
        assert_eq!(cov["stop"], "unverified");
        assert_eq!(cov["completed"], json!([]));
        assert_eq!(cov["unavailable"], json!(["fp32", "fp32@ncnn"]), "{cov:#?}");
        assert!(
            done["precision_trials"]
                .as_array()
                .is_none_or(|t| t.iter().all(|t| t["chosen"] == false)),
            "nothing is chosen: {done:#?}"
        );
        assert!(
            seen.trials.is_empty(),
            "nothing measured: {:#?}",
            seen.trials
        );

        let p = scripted();
        let older = BenchOp {
            evidence: 0,
            ..asked
        };
        let (result, seen) = bench_with(&p, older, &production(&p.clock), 32, &CancelToken::new());
        assert!(
            matches!(&result, Err(BenchAbort::Fatal(e)) if e.contains("(unverified)")),
            "{result:?}"
        );
        assert!(seen.done.is_none(), "{:#?}", seen.done);
    }

    /// Processor finding #4, round 4: another process demotes ncnn right after the
    /// catalog is built. The catalog (`fp32` for ncnn, `fp32@webgpu`) and the default it
    /// pins come from one ranking, so the first runner, which reads WebGPU as plain
    /// `fp32`, disagrees with it: the benchmark ends unverified, and WebGPU is never
    /// called unavailable.
    #[test]
    fn a_verdict_that_changes_as_the_catalog_is_taken_never_splits_its_names() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(Vec::new());
        p.ranked_catalog = true;
        let store = Verdicts::new(&["ncnn", "webgpu"]);
        p.vulkan = Some(store.clone());
        *p.after_catalog.lock() = Some(Box::new(move || store.demote("ncnn")));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified");
        let cov = &done["coverage"]["precision"];
        assert_eq!(cov["expected"], json!(["fp32", "fp32@webgpu"]), "{cov:#?}");
        assert_eq!(cov["stop"], "unverified", "{cov:#?}");
        assert_eq!(cov["unavailable"], json!([]), "WebGPU did run: {cov:#?}");
        assert_eq!(cov["completed"], json!([]), "{cov:#?}");
    }
}

/// The quick first estimate ([`bunko_sched::quick`]): one baseline at the row's own
/// settings on one window, said as `outcome` `estimate` and nothing else.
mod quick {
    use super::evidence::{Key, Scripted, bench, op, production, row_of};
    use super::*;
    use bunko_processor::CancelToken;
    use bunko_processor::bench::{BenchAbort, BenchRun};
    use bunko_sched::rate::Clock;
    use parking_lot::Mutex;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    fn quick_op(spec: RowSpec) -> BenchOp {
        BenchOp {
            mode: Some(bunko_proto::BENCH_QUICK.into()),
            ..op(spec)
        }
    }

    #[test]
    fn the_quick_mode_is_one_word_on_both_sides() {
        assert_eq!(bunko_proto::BENCH_QUICK, bunko_sched::quick::QUICK);
    }

    /// One runner, opened with the row's pools and pick as they are (the full search
    /// clears both), measured once: an estimate at five seconds of a steady pipeline,
    /// with no trial, no best and no pick to keep.
    #[test]
    fn a_quick_run_measures_one_baseline_at_the_rows_own_settings() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        let mut row = spec("hayai-nova", "auto-speed", &[("engine", 2)]);
        row.precision_pick = Some("fp16".into());
        let seen = bench(&p, quick_op(row.clone()), &production(&p.clock));
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "estimate", "{done:#?}");
        assert_eq!(done["mode"], "quick");
        assert_eq!(done["reason"], Value::Null);
        assert!(
            (f(&done["estimate"]["pages_per_second"]) - 10.0).abs() < 1e-6,
            "{done:#?}"
        );
        let window = f(&done["estimate"]["window_seconds"]);
        assert!((5.0..6.0).contains(&window), "{window}");
        assert!(done["estimate"]["pages_measured"].as_u64().unwrap() > 16);
        // The 32-page sample was fed more than once, and five seconds is a short
        // window by the ordinary rule: the window says both.
        assert!(
            done["estimate"]["passes"].as_u64().unwrap() >= 2,
            "{done:#?}"
        );
        assert_eq!(done["estimate"]["short_window"], true, "{done:#?}");
        assert_eq!(done["best"], Value::Null);
        assert_eq!(done["baseline"], Value::Null);
        assert!(done.get("coverage").is_none(), "{done:#?}");
        assert!(seen.trials.is_empty(), "{:#?}", seen.trials);
        assert_eq!(p.opens.load(Ordering::SeqCst), 1, "one load");
        assert_eq!(
            p.opened.lock()[0],
            Key {
                precision: Some("fp16".into()),
                engine_device: "gpu:0".into(),
                detect_device: None,
                width: 2,
                report_width: true,
            }
        );
        assert_eq!(done["precision"], "fp16");
        assert_eq!(done["stage_workers"], json!({"engine": 2}));
        assert_eq!(
            done["request"],
            json!({
                "bid": "bench-1",
                "precision_only": false,
                "spec": serde_json::to_value(&row).unwrap(),
                "mode": "quick",
            })
        );
        assert_eq!(seen.ready.as_ref().unwrap()["mode"], "quick");
    }

    /// Ruling D: a pause inside a feed is no reason of its own. A 0.8 s page inside
    /// the window's first feed is part of the average: it keeps that half slower, and
    /// the window runs on to its limit with no estimate (`unstable`), told with the
    /// pages it was decided on.
    #[test]
    fn a_pause_inside_a_feed_is_part_of_the_average() {
        let p = Scripted::new(|_, i| if i == 30 { 0.8 } else { 0.1 });
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "estimate", "{done:#?}");
        assert_eq!(done["reason"], "unstable", "{done:#?}");
        let m = &done["measured"];
        assert!(f(&m["window_seconds"]) <= 20.0, "{m}");
    }

    /// Too slow for sixteen pages inside the ordinary 20 s window: no estimate, and
    /// that is no failure (a `bench_done`, not a `fatal`).
    #[test]
    fn a_slow_pipeline_gives_no_estimate_and_no_failure() {
        let p = Scripted::new(|_, _| 1.4);
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert!(seen.fatal.is_none(), "{seen:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "estimate");
        assert_eq!(done["reason"], "sparse", "{done:#?}");
        assert_eq!(done["estimate"], Value::Null);
        // Said with the pages it was decided on: the 15 inside the limit (0 to 19.6 s),
        // not the sixteenth at 21 s that showed the limit had passed.
        let m = &done["measured"];
        assert_eq!(m["pages_measured"], 15, "{m}");
        assert!((f(&m["window_seconds"]) - 19.6).abs() < 1e-6, "{m}");
    }

    /// A page that fails inside the window, in the volume the estimate cancels when
    /// it decides: no estimate, though that volume never returned its count.
    #[test]
    fn a_failed_page_gives_no_estimate() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.fails = Some(std::sync::Arc::new(|_, i| i == 45));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "failed_pages", "{done:#?}");
        assert_eq!(done["estimate"], Value::Null);
        let volumes = p.volumes.lock();
        let (_, hit) = volumes
            .iter()
            .find(|(_, v)| (v.first..=v.last).contains(&45))
            .expect("the volume that read page 45");
        assert!(
            hit.cancelled,
            "{:?}",
            volumes.iter().map(|(_, v)| v).collect::<Vec<_>>()
        );
    }

    /// Sixteen pages inside the 20 s limit are enough: a steady engine at 1.3 s a
    /// page has its sixteenth at 19.5 s, and that is an estimate.
    #[test]
    fn sixteen_slow_pages_inside_the_limit_are_an_estimate() {
        let p = Scripted::new(|_, _| 1.3);
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], Value::Null, "{done:#?}");
        assert_eq!(done["estimate"]["pages_measured"], 16, "{done:#?}");
    }

    /// The runtime reading the pages changes after the window began (a GPU runtime
    /// that failed over): what was measured belongs to no format, so there is no
    /// estimate and the format is not named.
    #[test]
    fn a_runtime_that_changes_midway_gives_no_estimate_and_no_format() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.midway = Some(Arc::new(|_: &Key, pages| {
            (pages >= 20).then(|| "fp32@another".to_string())
        }));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "unverified", "{done:#?}");
        assert_eq!(done["estimate"], Value::Null);
        assert!(done.get("precision").is_none(), "{done:#?}");
    }

    /// The runtime fails over after the window began and a page then fails: whatever
    /// ended it, the format is not named (the failed page is no way around the check).
    #[test]
    fn a_runtime_change_and_a_failed_page_name_no_format() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.midway = Some(Arc::new(|_: &Key, pages| {
            (pages >= 20).then(|| "fp32@another".to_string())
        }));
        p.fails = Some(Arc::new(|_, i| i == 45));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "unverified", "{done:#?}");
        assert_eq!(done["estimate"], Value::Null);
        assert!(done.get("precision").is_none(), "{done:#?}");
    }

    /// The runtime failed over during the warm-up: nothing is fed to a runner already
    /// known to read at another format (a measured page would be fatal here).
    #[test]
    fn a_runtime_changed_by_the_warm_up_is_fed_nothing() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.midway = Some(Arc::new(|_: &Key, pages| {
            (pages >= 4).then(|| "fp32@another".to_string())
        }));
        p.fatal = Some(Arc::new(|_, i| i >= 4));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "unverified", "{done:#?}");
        assert!(done.get("precision").is_none(), "{done:#?}");
        assert_eq!(p.volumes.lock().len(), 1, "only the warm-up ran");
        assert_eq!(done["feeds"], 0, "{done:#?}");
    }

    /// Ruling A: the pause between two passes over the sample (one feed ending, the
    /// next starting) is no part of the pipeline's speed. A steady 0.1 s pipeline whose
    /// second feed starts 0.6 s late: the window still spans it by the clock, but the
    /// edge is left out of the halves and the rate. The same pause inside a feed is
    /// part of the average ([`a_pause_inside_a_feed_is_part_of_the_average`]). No rate
    /// is said while it measures (one then would count the pause).
    #[test]
    fn a_refill_pause_between_feeds_is_no_part_of_the_rate() {
        let mut p = Scripted::new(|_, _| 0.1);
        // The window's second feed (after the warm-up's and its first) starts late.
        p.on_overlap = Some(Arc::new(|_, call| if call == 2 { 0.6 } else { 0.0 }));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], Value::Null, "{done:#?}");
        let e = &done["estimate"];
        assert!((f(&e["pages_per_second"]) - 10.0).abs() < 1e-6, "{e}");
        assert_eq!(e["boundaries"], 1, "{e}");
        assert!((f(&e["boundary_seconds"]) - 0.7).abs() < 1e-6, "{e}");
        // The clock counts it: 0.6 s more than the pages alone take.
        let pages = e["pages_measured"].as_u64().unwrap() as f64;
        assert!(
            (f(&e["window_seconds"]) - ((pages - 1.0) * 0.1 + 0.6)).abs() < 1e-6,
            "{e}"
        );
        assert_eq!(done["feeds"], 2, "{done:#?}");
        assert_eq!(done["measured"]["boundaries"], 1, "{done:#?}");
        assert_eq!(done["measured"]["pages_measured"], e["pages_measured"]);
        // The rate is over exactly the seconds it says.
        let n = e["pages_measured"].as_u64().unwrap() as f64 - 2.0;
        assert!((f(&e["pages_per_second"]) - n / f(&e["in_feed_seconds"])).abs() < 1e-3);
        let rates: Vec<&Value> = seen
            .progress
            .iter()
            .filter(|d| d.contains_key("pages_done"))
            .map(|d| &d["pages_per_second"])
            .collect();
        assert!(!rates.is_empty(), "no progress said");
        assert!(rates.iter().all(|r| r.is_null()), "{rates:?}");
    }

    /// A worker thread that cannot start (the host out of threads) while the quick
    /// window's watcher runs: the feed fails and ends, nothing waits for it.
    #[test]
    fn a_worker_that_cannot_start_ends_the_feed() {
        let p = Scripted::new(|_, _| 0.1);
        let config = BenchConfig {
            fail_worker_spawn: Some(0),
            ..production(&p.clock)
        };
        let cancel = CancelToken::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let waited_out = std::thread::scope(|scope| {
            scope.spawn(|| {
                let out = super::evidence::bench_with(
                    &p,
                    quick_op(row_of("fake", "auto-accuracy")),
                    &config,
                    32,
                    &cancel,
                );
                let _ = tx.send(out);
            });
            // Bounded: a hang is cancelled from here so the test ends either way.
            match rx.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(out) => Some(out),
                Err(_) => {
                    cancel.cancel();
                    None
                }
            }
        });
        let (result, _) = waited_out.expect("the feed waited for a thread that never started");
        let Err(BenchAbort::Fatal(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.contains("could not start"), "{why}");
    }

    /// Another process demotes the default runtime right after the catalog is taken:
    /// the runner's plain `fp32` names another runtime than the catalog's. No estimate,
    /// and no format named.
    #[test]
    fn a_format_renamed_at_open_gives_no_estimate() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(Vec::new());
        p.ranked_catalog = true;
        let store = super::evidence::Verdicts::new(&["ncnn", "webgpu"]);
        p.vulkan = Some(store.clone());
        *p.after_catalog.lock() = Some(Box::new(move || store.demote("ncnn")));
        let seen = bench(
            &p,
            quick_op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "unverified", "{done:#?}");
        assert_eq!(done["estimate"], Value::Null);
        assert!(done.get("precision").is_none(), "{done:#?}");
    }

    /// A load that takes the whole search budget: no estimate, and no failure.
    #[test]
    fn a_load_past_the_budget_gives_no_estimate() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.on_open = Some(Arc::new(|_: &mut Key, _| Ok(1000.0)));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert!(seen.fatal.is_none(), "{seen:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["estimate"], Value::Null, "{done:#?}");
        assert_eq!(done["reason"], "deadline", "{done:#?}");
    }

    /// The sink holds pages four at a time; cancelled when the estimate decides, it
    /// still emits the rest of the batch, and later pages are slow. The first verdict
    /// and the pages it was made on stand: the drained pages change nothing.
    #[test]
    fn pages_drained_after_the_decision_do_not_change_it() {
        // A batch of four every 0.4 s; from page 120 on, a page every 3 s.
        let mut p = Scripted::new(|_, i| match i {
            i if i >= 120 => 3.0,
            i if i % 4 == 0 => 0.4,
            _ => 0.0,
        });
        p.drain_batch = Some(4);
        // Two warm-up pages, so the second feed begins inside a batch: its first page
        // leaves at the instant the first feed's last did, and the feed boundary (left
        // out of the rate, ruling A) holds no batch period.
        let config = BenchConfig {
            warmup_pages: 2,
            ..production(&p.clock)
        };
        let seen = bench(&p, quick_op(row_of("fake", "auto-accuracy")), &config);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], Value::Null, "{done:#?}");
        // The first decision: 71 pages over 7.2 s, made on the first page of a batch
        // (at 8.4 s). The three drained with it at that instant are not in it. Its rate
        // is in-feed: 70 intervals less the feed boundary (0 s here) over 7.2 s.
        let e = &done["estimate"];
        assert_eq!(e["pages_measured"], 71, "{e}");
        assert!((f(&e["window_seconds"]) - 7.2).abs() < 1e-6, "{e}");
        assert!((f(&e["last_emission_at"]) - 8.4).abs() < 1e-6, "{e}");
        assert!((f(&e["pages_per_second"]) - 69.0 / 7.2).abs() < 1e-4, "{e}");
        assert_eq!(e["boundaries"], 1, "{e}");
        // Eight fill pages and 71 measured are 79: the third pass over the 32-page
        // sample had begun (two feeds, three passes).
        assert_eq!(e["passes"], 3, "{e}");
        assert_eq!(done["feeds"], 2, "{done:#?}");
    }

    /// The same drained batch with a page that fails in it, after the decision: the
    /// failure vetoes the estimate, and the window is said as it was decided (71 pages
    /// over 7.2 s), not with the drained pages.
    #[test]
    fn a_page_that_fails_as_the_batch_drains_is_said_with_the_decided_pages() {
        let mut p = Scripted::new(|_, i| match i {
            i if i >= 120 => 3.0,
            i if i % 4 == 0 => 0.4,
            _ => 0.0,
        });
        p.drain_batch = Some(4);
        p.fails = Some(Arc::new(|_, i| i == 82));
        let config = BenchConfig {
            warmup_pages: 2,
            ..production(&p.clock)
        };
        let seen = bench(&p, quick_op(row_of("fake", "auto-accuracy")), &config);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["reason"], "failed_pages", "{done:#?}");
        let m = &done["measured"];
        assert_eq!(m["pages_measured"], 71, "{m}");
        assert!((f(&m["window_seconds"]) - 7.2).abs() < 1e-6, "{m}");
        assert_eq!(done["feeds"], 2, "{done:#?}");
    }

    /// The runner is gone before the machine hears the estimate ended: the library
    /// may open the next session on that card as soon as it hears.
    #[test]
    fn the_runner_is_released_before_the_estimate_is_said() {
        let p = Scripted::new(|_, _| 0.1);
        let dir = tempfile::tempdir().unwrap();
        let path = sample(dir.path(), 32);
        let op = BenchOp {
            sample: path.to_string_lossy().into_owned(),
            pages: 32,
            ..quick_op(row_of("fake", "auto-accuracy"))
        };
        let live_at_done: Mutex<Option<usize>> = Mutex::new(None);
        let say = |e: Event| {
            if matches!(e, Event::BenchDone { .. }) {
                *live_at_done.lock() = Some(p.live_runners());
            }
        };
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let config = production(&p.clock);
        let cancel = CancelToken::new();
        let result = BenchRun::new(&p, &op, path, work, &config, &cancel, &say).run();
        assert_eq!(result, Ok(()));
        assert_eq!(
            *live_at_done.lock(),
            Some(0),
            "a runner was alive at bench_done"
        );
    }

    /// Unsteady pages, then an engine that says nothing for a minute: the limit runs
    /// out on its own and the estimate ends there, without waiting for the page.
    #[test]
    fn a_silent_engine_is_stopped_at_the_limit() {
        // Each page a little slower than the last: never steady enough to decide.
        let mut p = Scripted::new(|_, i| 0.1 + 0.01 * i as f64);
        p.hang_at = Some((40, 60.0));
        let seen = bench(
            &p,
            quick_op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert!(
            p.hung.load(Ordering::SeqCst),
            "the engine never went silent"
        );
        assert!(
            !p.hung_out.load(Ordering::SeqCst),
            "the silent page was waited for"
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["estimate"], Value::Null, "{done:#?}");
    }

    /// The same, with the page in flight at the watcher's cancel let out late, past the
    /// limit: no verdict was reached on it (the run was already cancelled), so the one
    /// after the feed is, and it rests on the pages inside the limit, as `measured`
    /// says. The late page changes nothing.
    #[test]
    fn a_page_let_out_after_the_limit_is_no_part_of_the_window() {
        // (page time, the page the engine goes silent before) -> (bench_done, progress)
        let run = |slow: bool, at: usize, drains: bool| {
            let mut p = if slow {
                Scripted::new(|_, i| 0.1 + 0.01 * i as f64)
            } else {
                Scripted::new(|_, _| 0.1)
            };
            p.hang_at = Some((at, 60.0));
            p.hang_drains = drains;
            let seen = bench(
                &p,
                quick_op(row_of("fake", "auto-accuracy")),
                &production(&p.clock),
            );
            assert!(
                p.hung.load(Ordering::SeqCst),
                "the engine never went silent"
            );
            (
                seen.done.clone().expect("bench_done"),
                seen.progress.clone(),
            )
        };
        let said = |progress: &[Map<String, Value>]| -> Vec<(u64, f64)> {
            progress
                .iter()
                .filter(|d| d.contains_key("pages_done"))
                .map(|d| {
                    (
                        d["pages_measured"].as_u64().unwrap_or(0),
                        d["window_seconds"].as_f64().unwrap_or(0.0),
                    )
                })
                .collect()
        };
        // Silent once the window spans over 5 s (unstable), and once it spans 1.5 s:
        // sixteen 100 ms pages after the fill (the final check's case, short_window).
        for (slow, at, reason) in [(true, 40, "unstable"), (false, 28, "short_window")] {
            let (silent, _) = run(slow, at, false);
            let (late, progress) = run(slow, at, true);
            assert_eq!(late["estimate"], Value::Null, "{late:#?}");
            assert_eq!(silent["reason"], reason, "{silent:#?}");
            assert_eq!(late["reason"], silent["reason"], "{late:#?}");
            assert_eq!(late["measured"], silent["measured"], "{late:#?}");
            let window = late["measured"]["window_seconds"].as_f64().unwrap();
            assert!(window <= 20.0, "{late:#?}");
            // Nor does the late page reach the progress: no window past the limit.
            let said = said(&progress);
            assert!(!said.is_empty(), "no progress said");
            assert!(said.iter().all(|(_, w)| *w <= 20.0), "{said:?}");
            let most = late["measured"]["pages_measured"].as_u64().unwrap();
            assert!(said.iter().all(|(n, _)| *n <= most), "{said:?}");
        }
    }

    /// A refill whose start carries the clock past the limit feeds nothing more.
    #[test]
    fn a_refill_past_the_limit_feeds_nothing() {
        let mut p = Scripted::new(|_, i| 0.1 + 0.01 * i as f64);
        // The first refill's start (the third feed, after the warm-up's and the
        // window's first) takes 30 s.
        let refilled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_refill = refilled.clone();
        p.on_overlap = Some(Arc::new(move |_, call| {
            if call == 2 {
                seen_refill.store(true, Ordering::SeqCst);
                30.0
            } else {
                0.0
            }
        }));
        // No watcher: the guard at the feed's start is all that stops the refill (with
        // one, it might win the race and hide a missing guard).
        let config = BenchConfig {
            quick_watch: None,
            ..production(&p.clock)
        };
        let seen = bench(&p, quick_op(row_of("fake", "auto-accuracy")), &config);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["estimate"], Value::Null, "{done:#?}");
        assert!(refilled.load(Ordering::SeqCst), "no refill started");
        // The refill stopped at its start is no feed, and adds no boundary.
        assert_eq!(done["feeds"], 1, "{done:#?}");
        assert_eq!(done["measured"]["boundaries"], 0, "{done:#?}");
        let volumes = p.volumes.lock();
        assert_eq!(
            volumes.len(),
            2,
            "a volume was fed past the limit: {:?}",
            volumes.iter().map(|(_, v)| v).collect::<Vec<_>>()
        );
    }

    /// The report's measure, on the manual clock: how long a row's first benchmark
    /// keeps its machine from OCR, from the op to its `bench_done`, with each load
    /// taking `load` seconds: the full search, then the quick estimate, of the same
    /// pipeline. Printed as `TIMING` lines; the estimate is always the shorter.
    #[test]
    fn the_first_answer_comes_sooner_on_the_clock() {
        type Make = fn() -> (Scripted, RowSpec);
        let cases: [(&str, Make); 3] = [
            ("cpu, useful width 2", || {
                (
                    Scripted::new(evidence::useful(2)),
                    row_of("fake", "auto-accuracy"),
                )
            }),
            ("gpu, fp32 and fp16", || {
                let mut p = Scripted::new(|k: &Key, _| {
                    if k.precision.as_deref() == Some("fp16") {
                        0.05
                    } else {
                        0.08
                    }
                });
                p.engines = vec!["hayai-nova".into()];
                p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
                (p, spec("hayai-nova", "auto-speed", &[]))
            }),
            ("slow engine, 1.5 s a page", || {
                (Scripted::new(|_, _| 1.5), row_of("fake", "auto-accuracy"))
            }),
        ];
        let load = 6.0;
        for (name, make) in cases {
            let mut took = Vec::new();
            for quick in [false, true] {
                let (mut p, row) = make();
                p.on_open = Some(Arc::new(move |_: &mut Key, _| Ok(load)));
                let start = p.clock.monotonic();
                let op = if quick { quick_op(row) } else { op(row) };
                let seen = bench(&p, op, &production(&p.clock));
                let done = seen.done.clone().expect("bench_done");
                took.push((
                    p.clock.monotonic() - start,
                    p.opens.load(Ordering::SeqCst),
                    done["outcome"].as_str().unwrap_or_default().to_string(),
                    done["reason"].clone(),
                ));
            }
            eprintln!(
                "TIMING {name} (loads {load} s): full {:.1} s ({} loads, {}), quick {:.1} s ({} load, {} {})",
                took[0].0, took[0].1, took[0].2, took[1].0, took[1].1, took[1].2, took[1].3
            );
            assert!(took[1].0 < took[0].0, "{name}: {took:?}");
            assert_eq!(took[1].1, 1, "{name}: one load");
        }
    }
}

/// The report's measure as a real run of the fake pipeline with the production
/// windows (minutes of real time, so run by hand): the time from the op to
/// `bench_done`, for the full search and for the quick estimate of the same row.
#[tokio::test]
#[ignore = "a measurement in real time: minutes"]
async fn the_first_answer_comes_sooner_in_real_time() {
    for (name, config, row) in [(
        "cpu fake, 50 ms a page",
        FakeConfig {
            load_delay: Duration::from_secs(2),
            page_delay: Duration::from_millis(50),
            ..FakeConfig::default()
        },
        row("fake"),
    )] {
        let mut took = Vec::new();
        for quick in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = sample(dir.path(), 32);
            let fake = FakePipeline::new(config.clone());
            let mut link = LocalProcessor::spawn_with(
                std::sync::Arc::new(fake.clone()),
                LocalConfig {
                    results_dir: dir.path().join("results"),
                },
                BenchConfig::default(),
            );
            let Op::Bench(mut b) = bench_op("bench-1", row.clone(), &path, false) else {
                unreachable!()
            };
            b.pages = 32;
            if quick {
                b.mode = Some(bunko_proto::BENCH_QUICK.into());
            }
            let t = std::time::Instant::now();
            link.ops.send(Op::Bench(b)).await.unwrap();
            let events = until_exit(&mut link.events, "bench-1", 900).await;
            let secs = t.elapsed().as_secs_f64();
            link.shutdown().await;
            let seen = sort(events, "bench-1");
            let done = seen.done.expect("bench_done");
            took.push((secs, done["outcome"].clone(), done["reason"].clone()));
        }
        eprintln!(
            "REALTIME {name}: full {:.1} s ({}), quick {:.1} s ({} {})",
            took[0].0, took[0].1, took[1].0, took[1].1, took[1].2
        );
        assert!(took[1].0 < took[0].0);
    }
}

/// The pass a candidate whose GPU side is new to the benchmark reads untimed first, on
/// the scripted clock: exact page times, so each case replays the same everywhere.
mod untimed {
    use super::evidence::{Key, Scripted, Vol, bench, bench_with, op, production, row_of};
    use super::*;
    use bunko_processor::CancelToken;
    use std::sync::Arc;

    /// The fields of a trial that are its measurement.
    fn measurement(t: &Map<String, Value>) -> Vec<Value> {
        [
            "note",
            "seconds",
            "pages_per_second",
            "window_seconds",
            "pages_measured",
            "passes",
            "short_window",
            "first_emission_at",
            "last_emission_at",
        ]
        .iter()
        .map(|k| t.get(*k).cloned().unwrap_or(Value::Null))
        .collect()
    }

    fn on_gpu(p: &mut Scripted) {
        p.gpu_formats = Some(vec!["fp32".into()]);
    }

    /// A GPU still doing its one-time work: each sample page takes 1 s the first time
    /// (the runner's pages 4 to 35: its pass after the four warm-up pages), 0.1 s after.
    /// The trunk's first feed would have filled its window at 1 page a second. That pass
    /// is read untimed and whole (one volume, not cut), and the window is the warm feeds
    /// after it: ten pages a second.
    #[test]
    fn the_untimed_pass_is_not_in_the_window() {
        let mut p = Scripted::new(|_, i| if (4..36).contains(&i) { 1.0 } else { 0.1 });
        on_gpu(&mut p);
        p.width_ceiling = 1;
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        let t = &seen.trials[0];
        assert_eq!(
            t["untimed_pass"],
            json!({"pages": 32, "seconds": 32.0, "complete": true, "bound_seconds": 300.0, "role": "in_place"}),
            "{t:#?}"
        );
        assert!((f(&t["pages_per_second"]) - 10.0).abs() < 1e-6, "{t:#?}");
        // The warm-up's four pages end at 0.4 s, the untimed pass at 32.4 s. As on
        // the trunk, its rate sizes the next feed: two passes, 6.4 s, short of the
        // window, so that feed sizes the third. The third starts at 38.8 s; its fill
        // is its first eight pages, so the window opens at its ninth (39.7 s) and
        // closes on the first page 20 s on: 0.1 s steps reach it at 20.1 s (59.8 s)
        // with 202 pages.
        assert!((f(&t["window_seconds"]) - 20.1).abs() < 1e-6, "{t:#?}");
        assert_eq!(t["pages_measured"], 202, "{t:#?}");
        assert!((f(&t["first_emission_at"]) - 39.7).abs() < 1e-6, "{t:#?}");
        assert!((f(&t["last_emission_at"]) - 59.8).abs() < 1e-6, "{t:#?}");
        let vols: Vec<Vol> = p.volumes.lock().iter().map(|(_, v)| *v).collect();
        // Feed two: pages 36 to 99; feed three from page 100, cut at its window.
        assert_eq!((vols[3].last, vols[4].first), (99, 100), "{vols:?}");
        assert!(vols.last().is_some_and(|v| v.cancelled), "{vols:?}");
        // The warm-up's four pages, then the untimed pass whole.
        assert_eq!(
            vols[0],
            Vol {
                first: 0,
                last: 3,
                cancelled: false
            }
        );
        assert_eq!(
            vols[1],
            Vol {
                first: 4,
                last: 35,
                cancelled: false
            }
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
    }

    /// A warm GPU candidate is measured exactly as the trunk measures it: its untimed
    /// pass is the trunk's first feed (one pass, too short to be a measurement), sized
    /// on the same way. Every trial's measurement equals the same pipeline's on the CPU,
    /// which has no GPU side and so takes the trunk's path unchanged.
    #[test]
    fn a_warm_gpu_is_measured_as_the_trunk_measures_it() {
        let run = |gpu: bool| {
            let mut p = Scripted::new(|k: &Key, _| 0.1 / f64::from(k.width.min(2)));
            if gpu {
                on_gpu(&mut p);
            }
            let seen = bench(
                &p,
                op(row_of("fake", "auto-accuracy")),
                &production(&p.clock),
            );
            let first_gpu_volume = p.volumes.lock().get(1).map(|(_, v)| *v);
            (seen, first_gpu_volume)
        };
        let ((gpu, gpu_vol), (cpu, cpu_vol)) = (run(true), run(false));
        assert!(
            gpu.trials[0].get("untimed_pass").is_some(),
            "{:#?}",
            gpu.trials[0]
        );
        assert!(
            gpu.trials[1..]
                .iter()
                .all(|t| t.get("untimed_pass").is_none())
        );
        assert!(cpu.trials.iter().all(|t| t.get("untimed_pass").is_none()));
        assert_eq!(gpu.trials.len(), cpu.trials.len());
        for (g, c) in gpu.trials.iter().zip(&cpu.trials) {
            assert_eq!(measurement(g), measurement(c), "{g:#?}\n{c:#?}");
        }
        // The same first feed: one whole pass after the warm-up.
        assert_eq!(gpu_vol, cpu_vol);
        assert_eq!(
            gpu_vol,
            Some(Vol {
                first: 4,
                last: 35,
                cancelled: false
            })
        );
        assert_eq!(gpu.done.unwrap()["best"], cpu.done.unwrap()["best"]);
    }

    /// The bound holds at the page that would complete the pass: the last page comes
    /// 303 s after the first (no watcher, so that page is the only reading). The pass is
    /// past the bound, and the candidate in place (the run's first) decides nothing
    /// (`not_warm`): the search is incomplete, never a loss.
    #[test]
    fn a_late_last_page_is_past_the_bound() {
        let mut p = Scripted::new(|_, i| if i == 35 { 300.0 } else { 0.1 });
        on_gpu(&mut p);
        let config = BenchConfig {
            quick_watch: None,
            ..production(&p.clock)
        };
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &config);
        let t = &seen.trials[0];
        assert_eq!(
            t["untimed_pass"],
            json!({"pages": 32, "seconds": 303.1, "complete": false, "bound_seconds": 300.0, "role": "in_place"}),
            "{t:#?}"
        );
        assert_eq!(seen.trials.len(), 1, "{:#?}", seen.trials);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "not_warm");
    }

    /// A runner that goes silent inside its untimed pass: no page comes to read the
    /// bound, so the watcher does, stops the feed, and the candidate decides nothing.
    #[test]
    fn a_silent_untimed_pass_is_stopped_at_the_bound() {
        let mut p = Scripted::new(|_, _| 0.1);
        on_gpu(&mut p);
        p.hang_at = Some((10, 400.0));
        let seen = bench(
            &p,
            op(row_of("fake", "auto-accuracy")),
            &production(&p.clock),
        );
        assert!(
            !p.hung_out.load(std::sync::atomic::Ordering::SeqCst),
            "never stopped"
        );
        let t = &seen.trials[0];
        assert_eq!(t["untimed_pass"]["pages"], 6, "{t:#?}");
        assert_eq!(t["untimed_pass"]["complete"], false, "{t:#?}");
        // Its time is the time to expiry, not to its last page.
        assert!(f(&t["untimed_pass"]["seconds"]) >= 400.0, "{t:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "not_warm");
    }

    /// A GPU stage is keyed with the stages feeding it: moving the detect stage to the
    /// CPU changes the crops the GPU engine meets, so that candidate reads its own
    /// untimed pass though the engine's device and format did not change.
    #[test]
    fn a_detector_move_makes_the_engine_new_again() {
        let mut p = Scripted::new(|_, _| 0.1);
        on_gpu(&mut p);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        let mut row = row_of("fake", "auto-accuracy");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row), &production(&p.clock));
        let by_note = |n: &str| {
            seen.trials
                .iter()
                .find(|t| t["note"] == n)
                .unwrap_or_else(|| panic!("no {n}: {:#?}", seen.trials))
        };
        assert_eq!(by_note("detect on gpu:0")["untimed_pass"]["complete"], true);
        let moved = by_note("detect on cpu");
        assert_eq!(moved["stage_device"]["engine"], "gpu:0", "{moved:#?}");
        assert_eq!(moved["untimed_pass"]["complete"], true, "{moved:#?}");
    }

    /// A format contest on a GPU: fp16 is in place (the preferred format, measured
    /// first), fp32 the challenger.
    fn contest(page_time: impl Fn(&Key, usize) -> f64 + Send + Sync + 'static) -> Scripted {
        let mut p = Scripted::new(page_time);
        p.engines = vec!["hayai-nova".into()];
        p.gpu_formats = Some(vec!["fp32".into(), "fp16".into()]);
        p.width_ceiling = 1;
        p
    }

    fn by_note<'a>(seen: &'a Seen, note: &str) -> &'a Map<String, Value> {
        seen.trials
            .iter()
            .find(|t| t["note"] == note)
            .unwrap_or_else(|| panic!("no {note}: {:#?}", seen.trials))
    }

    fn is(k: &Key, format: &str) -> bool {
        k.precision.as_deref() == Some(format)
    }

    /// fp16 reads ten pages a second, so one pass of the 32-page sample takes it 3.2 s
    /// and fp32's bound is the 30 s floor. fp32 needs 10 s a page: its untimed pass is
    /// cut at its bound, it is recorded as not adopted (at 0 pages/s, never chosen), fp16
    /// stays, and the search goes on to finish whole.
    #[test]
    fn a_slow_challenger_is_cut_at_its_bound_and_not_adopted() {
        let p = contest(|k, _| if is(k, "fp32") { 10.0 } else { 0.1 });
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp16 = by_note(&seen, "precision fp16");
        assert_eq!(fp16["untimed_pass"]["role"], "in_place", "{fp16:#?}");
        assert_eq!(fp16["untimed_pass"]["bound_seconds"], 300.0);
        let fp32 = by_note(&seen, "precision fp32");
        assert_eq!(fp32["not_adopted"], "not_adopted", "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["role"], "challenger");
        assert_eq!(fp32["untimed_pass"]["bound_seconds"], 30.0);
        assert_eq!(fp32["untimed_pass"]["complete"], false);
        assert_eq!(fp32["accepted"], false);
        // Stopped at its bound: from its first page (10 s in), 30 s and a page at most.
        let cut = f(&fp32["untimed_pass"]["seconds"]);
        assert!((40.0..=50.0).contains(&cut), "{fp32:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["precision"], "fp16");
        assert_eq!(done["coverage"]["precision"]["stop"], "done");
        assert_eq!(
            done["coverage"]["precision"]["not_adopted"],
            json!(["fp32"])
        );
        let tried = done["precision_trials"].as_array().unwrap();
        let entry = tried.iter().find(|t| t["precision"] == "fp32").unwrap();
        assert_eq!(entry["pages_per_second"], 0.0, "{done:#?}");
        assert_eq!(entry["chosen"], false);
        // Nothing after the contest ran at fp32.
        assert!(
            seen.trials
                .iter()
                .all(|t| t["note"] == "precision fp32" || t["precision"] == "fp16")
        );
    }

    /// fp16 reads two pages a second, so fp32's bound is three of fp16's 16 s passes:
    /// 48 s. fp32's untimed pass takes 1.4 s a page, 44.8 s: just inside. It is then
    /// measured exactly as it is where it was never cold (the trunk's path for a
    /// candidate after the first), and it wins on its rate.
    #[test]
    fn a_challenger_just_inside_its_bound_is_measured_as_on_trunk() {
        let run = |cold: bool| {
            let p = contest(move |k, i| match (is(k, "fp32"), cold && i < 32) {
                (true, true) => 1.4,
                (true, false) => 0.4,
                (false, _) => 0.5,
            });
            bench(
                &p,
                op(row_of("hayai-nova", "auto-speed")),
                &production(&p.clock),
            )
        };
        let (cold, warm) = (run(true), run(false));
        let fp32 = by_note(&cold, "precision fp32");
        assert_eq!(fp32["untimed_pass"]["bound_seconds"], 48.0, "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["complete"], true, "{fp32:#?}");
        assert!(fp32.get("not_adopted").is_none());
        // Its measurement, the wall time of the trial and the clock readings aside
        // (the trial holds the pass, so its window sits later; its length is below).
        let measured = |t: &Map<String, Value>| {
            measurement(t)
                .into_iter()
                .enumerate()
                .filter(|(i, _)| ![1, 7, 8].contains(i))
                .map(|(_, v)| v)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            measured(fp32),
            measured(by_note(&warm, "precision fp32")),
            "{fp32:#?}"
        );
        assert!(
            (f(&fp32["pages_per_second"]) - 2.5).abs() < 1e-6,
            "{fp32:#?}"
        );
        // A fixed reference: past its eight-page fill, 50 intervals of 0.4 s, in the
        // feed the in-place trial carried (no feed of its own added or dropped).
        assert!(
            (f(&fp32["window_seconds"]) - 20.0).abs() < 1e-6,
            "{fp32:#?}"
        );
        assert_eq!(fp32["pages_measured"], 51, "{fp32:#?}");
        assert!(
            (f(&fp32["last_emission_at"]) - f(&fp32["first_emission_at"]) - 20.0).abs() < 1e-6,
            "{fp32:#?}"
        );
        // The repeat sequence: fp16's untimed pass (16 s at two pages a second) sizes
        // its measured feed to three passes, carried with its margin as four; fp32
        // reads that carried feed once, in 44.8 s for the pass plus 23.6 s for the
        // fill and the window (59 pages at 0.4 s), and adds no feed of its own.
        let fp16 = by_note(&cold, "precision fp16");
        assert_eq!(fp16["passes"], 3, "{fp16:#?}");
        assert_eq!(fp32["passes"], 4, "{fp32:#?}");
        assert!((f(&fp32["seconds"]) - 68.4).abs() < 1e-6, "{fp32:#?}");
        let done = cold.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["precision"], "fp32");
    }

    /// A text-box row with its detect stage on the GPU. Its engine moved to the CPU
    /// leaves the GPU the detect stage the first trial warmed, fed by nothing new: that
    /// trial reads no untimed pass. Its detect stage moved to the CPU feeds the GPU
    /// engine other crops: that one does.
    #[test]
    fn with_the_narrow_key_the_engine_on_the_cpu_reads_no_untimed_pass() {
        let mut p = Scripted::new(|_, _| 0.1);
        p.engines = vec!["nar-small".into()];
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        let mut row = row_of("nar-small", "auto-accuracy");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row), &production(&p.clock));
        let on_cpu = by_note(&seen, "engine on cpu");
        assert_eq!(on_cpu["stage_device"]["detect"], "gpu:0", "{on_cpu:#?}");
        assert!(on_cpu.get("untimed_pass").is_none(), "{on_cpu:#?}");
        let moved = by_note(&seen, "detect on cpu");
        assert_eq!(moved["stage_device"]["engine"], "gpu:0", "{moved:#?}");
        assert_eq!(moved["untimed_pass"]["complete"], true, "{moved:#?}");
        assert_eq!(moved["untimed_pass"]["role"], "challenger");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
    }

    /// A placement challenger past its bound: the detect stage on the CPU needs 10 s a
    /// page. It is not adopted, detect stays on the GPU, and the search finishes whole.
    #[test]
    fn a_slow_placement_challenger_is_not_adopted() {
        let mut p = Scripted::new(|k: &Key, _| {
            if k.detect_device.as_deref() == Some("cpu") {
                10.0
            } else {
                0.1
            }
        });
        p.gpu_formats = Some(vec!["fp32".into()]);
        p.detect_on_gpu = true;
        p.width_ceiling = 1;
        let mut row = row_of("fake", "auto-accuracy");
        row.detector = Some("animetext-blocks".into());
        let seen = bench(&p, op(row), &production(&p.clock));
        let moved = by_note(&seen, "detect on cpu");
        assert_eq!(moved["not_adopted"], "not_adopted", "{moved:#?}");
        assert_eq!(moved["untimed_pass"]["bound_seconds"], 30.0);
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["coverage"]["detect_placement"]["stop"], "done");
        assert_eq!(
            done["coverage"]["detect_placement"]["not_adopted"],
            json!(["cpu"])
        );
        assert!(
            done["best"]["stage_device"].get("detect").is_none(),
            "detect stays where it was: {done:#?}"
        );
    }

    /// The challenger's sample opens and fails at once: no page, no timer gone by. That
    /// is a failed measurement with the trunk's consequences (the search stops short),
    /// never a challenger that did not warm in time.
    #[test]
    fn a_challenger_whose_volume_fails_at_once_is_a_failed_measurement() {
        let mut p = contest(|_, _| 0.1);
        p.volume_error = Some(Arc::new(|k: &Key, n| is(k, "fp32") && n == 0));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp32 = by_note(&seen, "precision fp32");
        assert!(fp32.get("not_adopted").is_none(), "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["complete"], false, "{fp32:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "failed_pages", "{done:#?}");
        assert_eq!(done["coverage"]["precision"]["not_adopted"], json!([]));
    }

    /// A slow challenger with a failed page before its bound goes by: the failed page
    /// decides, not the timer.
    #[test]
    fn a_challenger_with_a_failed_page_before_its_bound_is_a_failed_measurement() {
        let mut p = contest(|k, _| if is(k, "fp32") { 10.0 } else { 0.1 });
        p.fails = Some(Arc::new(|k: &Key, i| is(k, "fp32") && i == 1));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp32 = by_note(&seen, "precision fp32");
        assert!(fp32.get("not_adopted").is_none(), "{fp32:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "failed_pages", "{done:#?}");
    }

    /// The challenger's last page comes 15.5 s after its first, well inside its 30 s
    /// bound; its clean-up then moves the clock 20 s on, slowly enough for the watcher
    /// to look. The pass settled when its last page came: it is measured.
    #[test]
    fn a_timely_last_page_then_a_slow_clean_up_is_in_time() {
        let mut p = contest(|k, _| if is(k, "fp32") { 0.5 } else { 0.1 });
        p.cleanup = Some(Arc::new(|k: &Key, n| {
            (is(k, "fp32") && n == 32).then_some((20.0, Duration::from_millis(60)))
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp32 = by_note(&seen, "precision fp32");
        assert_eq!(fp32["untimed_pass"]["bound_seconds"], 30.0, "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["complete"], true, "{fp32:#?}");
        // Its pass is its 32 pages at 0.5 s, to the last page: nothing was expired
        // during the clean-up (an expiry would record the time it struck, past 30 s).
        assert!(
            (f(&fp32["untimed_pass"]["seconds"]) - 16.0).abs() < 1e-6,
            "{fp32:#?}"
        );
        assert!(fp32.get("not_adopted").is_none(), "{fp32:#?}");
        assert!(
            (f(&fp32["pages_per_second"]) - 2.0).abs() < 1e-6,
            "{fp32:#?}"
        );
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "complete", "{done:#?}");
    }

    /// The preferred format (the candidate in place) is past its 300 s bound: the
    /// search stops with `not_warm`, and neither its trial nor its contest entry says
    /// `not_adopted` (that is a challenger's, by the one ordered verdict).
    #[test]
    fn a_format_in_place_past_its_bound_is_never_labelled_not_adopted() {
        let p = contest(|k, i| if is(k, "fp16") && i < 40 { 10.0 } else { 0.1 });
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp16 = by_note(&seen, "precision fp16");
        assert_eq!(fp16["untimed_pass"]["role"], "in_place", "{fp16:#?}");
        assert_eq!(fp16["untimed_pass"]["complete"], false, "{fp16:#?}");
        assert!(fp16.get("not_adopted").is_none(), "{fp16:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "not_warm", "{done:#?}");
        for entry in done["precision_trials"].as_array().into_iter().flatten() {
            assert!(entry.get("not_adopted").is_none(), "{done:#?}");
        }
        assert_eq!(
            done["coverage"]["precision"]["not_adopted"],
            json!([]),
            "{done:#?}"
        );
    }

    /// A challenger whose runtime fails over to another format and then runs out of its
    /// bound: the changed runtime comes first in the one ordered verdict, so it is an
    /// unverified trial, not one that was not adopted, in its trial and in the contest.
    #[test]
    fn a_challenger_that_fails_over_then_runs_out_of_time_is_unverified() {
        let mut p = contest(|k, _| if is(k, "fp32") { 10.0 } else { 0.1 });
        p.midway = Some(Arc::new(|k: &Key, pages| {
            (is(k, "fp32") && pages >= 1).then(|| "fp16".to_string())
        }));
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp32 = by_note(&seen, "precision fp32");
        assert_eq!(fp32["untimed_pass"]["role"], "challenger", "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["complete"], false, "{fp32:#?}");
        assert_eq!(fp32["precision_after"], "fp16", "{fp32:#?}");
        assert!(fp32.get("not_adopted").is_none(), "{fp32:#?}");
        let done = seen.done.clone().expect("bench_done");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "unverified", "{done:#?}");
        for entry in done["precision_trials"].as_array().into_iter().flatten() {
            assert!(entry.get("not_adopted").is_none(), "{done:#?}");
        }
    }

    /// The run's first untimed pass is the trunk's first feed, and counts against the
    /// feed cap as it did there: with a cap of two, one measured feed follows it, however
    /// short its window (the first pass is slow, the pages after it fast and uneven).
    #[test]
    fn the_first_sizing_feed_counts_against_the_cap() {
        let feeds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut p = Scripted::new(|_, i| {
            if i < 36 {
                0.1
            } else {
                [0.004, 0.007, 0.005][i % 3]
            }
        });
        on_gpu(&mut p);
        p.width_ceiling = 1;
        let counted = feeds.clone();
        p.on_overlap = Some(Arc::new(move |_, _| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            0.0
        }));
        let config = BenchConfig {
            max_passes: 2,
            max_trials: 1,
            ..production(&p.clock)
        };
        let seen = bench(&p, op(row_of("fake", "auto-accuracy")), &config);
        let t = &seen.trials[0];
        assert_eq!(t["untimed_pass"]["complete"], true, "{t:#?}");
        // The warm-up, the untimed pass, one measured feed.
        assert_eq!(feeds.load(std::sync::atomic::Ordering::SeqCst), 3, "{t:#?}");
        assert_eq!(t["short_window"], true, "{t:#?}");
    }

    /// The runner counts more pages in the sample than the processor's own reading
    /// (members it decodes by content): a challenger's bound is reckoned on the
    /// runner's count. fp16 reads 2 pages a second over 48 pages a pass: 72 s, not the
    /// 48 s the processor's 32 pages would give; fp32's 60 s pass is inside it.
    #[test]
    fn a_challengers_bound_counts_the_pages_the_runner_announces() {
        let mut p = contest(|k, i| match (is(k, "fp32"), i < 48) {
            (true, true) => 1.25,
            (true, false) => 0.4,
            (false, _) => 0.5,
        });
        p.extra_pages = 16;
        let seen = bench(
            &p,
            op(row_of("hayai-nova", "auto-speed")),
            &production(&p.clock),
        );
        let fp32 = by_note(&seen, "precision fp32");
        assert_eq!(fp32["untimed_pass"]["bound_seconds"], 72.0, "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["pages"], 48, "{fp32:#?}");
        assert_eq!(fp32["untimed_pass"]["complete"], true, "{fp32:#?}");
    }

    /// A library that asks for evidence 1 gets evidence 1, for the full search and the
    /// quick estimate; one that asks for none gets this build's.
    #[test]
    fn the_evidence_said_is_the_one_asked_when_older() {
        let said = |evidence: u32, quick: bool| {
            let mut p = Scripted::new(|_, _| 0.1);
            p.width_ceiling = 1;
            let o = BenchOp {
                evidence,
                mode: quick.then(|| bunko_proto::BENCH_QUICK.into()),
                ..op(row_of("fake", "auto-accuracy"))
            };
            let (r, seen) = bench_with(&p, o, &production(&p.clock), 32, &CancelToken::new());
            assert_eq!(r, Ok(()), "{seen:#?}");
            seen.done.expect("bench_done")["evidence"].clone()
        };
        assert_eq!(said(1, false), 1);
        assert_eq!(said(1, true), 1);
        assert_eq!(
            said(bunko_proto::BENCH_EVIDENCE, false),
            bunko_proto::BENCH_EVIDENCE
        );
        assert_eq!(
            said(bunko_proto::BENCH_EVIDENCE + 5, true),
            bunko_proto::BENCH_EVIDENCE
        );
        assert_eq!(said(0, false), bunko_proto::BENCH_EVIDENCE);
    }
}
