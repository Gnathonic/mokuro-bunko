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
            Event::BenchProgress { bid: b, detail } if b == bid => seen.progress.push(detail),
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
    let done = seen.done.expect("bench_done");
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

/// A benchmark the library bounds (volumes wait for it) starts no trial past its
/// budget and reports the best measured so far.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bounded_benchmark_ends_with_the_best_so_far() {
    let config = FakeConfig {
        page_delay: Duration::from_millis(12),
        useful_width: 2,
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let path = sample(dir.path(), 16);
    let (mut link, _fake) = start(config, dir.path());
    let mut op = bench_op("bench-1", spec("fake", "auto-accuracy", &[]), &path, false);
    if let Op::Bench(b) = &mut op {
        // Less than one trial's window: the baseline is all there is time for.
        b.budget_seconds = Some(0.3);
    }
    link.ops.send(op).await.unwrap();
    let events = until_exit(&mut link.events, "bench-1", 120).await;
    link.shutdown().await;
    let seen = sort(events, "bench-1");
    assert_eq!(seen.fatal, None);
    let notes: Vec<&str> = seen
        .trials
        .iter()
        .map(|t| t["note"].as_str().unwrap())
        .collect();
    assert_eq!(notes, ["auto"], "{:#?}", seen.trials);
    let done = seen.done.expect("bench_done");
    assert_eq!(done["best"]["trial"], 1);
    assert!(f(&done["best"]["pages_per_second"]) > 0.0);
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
