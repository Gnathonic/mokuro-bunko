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
        b.mode = Some(bunko_proto::BenchMode::Full);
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
    assert_eq!(done["outcome"], "incomplete", "{done:?}");
    assert_eq!(done["reason"], "deadline", "{done:?}");
    assert!(
        done["best"].is_null(),
        "deadline-cut search must not emit actionable best: {done:?}"
    );
    assert_eq!(done["partial"]["trial"], 1, "{done:?}");
    assert!(f(&done["partial"]["pages_per_second"]) > 0.0);
    assert_eq!(done["coverage"]["width_search"]["completed"], false);
    assert_eq!(done["coverage"]["width_search"]["stop_reason"], "deadline");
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

// --- B1 proving tests: deterministic fake clock, timestamp replays, cut points, quick mode ---

mod b1_proving {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bunko_processor::bench::{BenchAbort, BenchRun};
    use bunko_processor::{
        CancelToken, MachineInfo, OpenPurpose, PagePipeline, PageProgress, PipelineReport,
        QueueReport, ReadyInfo, RunError, StageReport, VolumeMeta, VolumeOutcome, VolumeRunner,
    };
    use bunko_proto::{BenchMode, Catalog, Device, HostInfo};
    use bunko_sched::rate::{Clock, ManualClock};
    use parking_lot::Mutex;

    /// Per-page timestamp generator keyed by `(precision, engine_device, detect_device, engine_width)`.
    type DelayFn = Arc<dyn Fn(&TrialKey, usize) -> f64 + Send + Sync>;
    type FailFn = Arc<dyn Fn(&TrialKey, usize) -> bool + Send + Sync>;
    type OpenAdvanceFn = Arc<dyn Fn(&TrialKey, usize) -> f64 + Send + Sync>;
    type OpenOverrideFn = Arc<dyn Fn(&mut TrialKey, usize) + Send + Sync>;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TrialKey {
        precision: String,
        engine_device: String,
        detect_device: Option<String>,
        width: u32,
    }

    struct ScriptedPipeline {
        clock: Arc<ManualClock>,
        engines: Vec<String>,
        gpu_formats: Option<Vec<String>>,
        detect_on_gpu: bool,
        derived_width: u32,
        width_ceiling: u32,
        /// Utilisation reported on the stage (e.g. 0.90 to prove no 75% busy skip).
        reported_utilisation: f64,
        /// Optional hook advancing the clock on `open` (e.g. to force deadline expiry).
        open_advance: Option<OpenAdvanceFn>,
        /// Optional hook mutating the resolved TrialKey on `open` (e.g. simulating GPU->CPU fallback).
        open_override: Option<OpenOverrideFn>,
        delay_fn: DelayFn,
        fail_fn: Option<FailFn>,
        fatal_fn: Option<FailFn>,
        purposes: Mutex<Vec<OpenPurpose>>,
        opens: AtomicUsize,
    }

    impl ScriptedPipeline {
        fn new(clock: Arc<ManualClock>, delay_fn: DelayFn) -> Self {
            ScriptedPipeline {
                clock,
                engines: vec!["fake".into()],
                gpu_formats: None,
                detect_on_gpu: false,
                derived_width: 1,
                width_ceiling: 4,
                reported_utilisation: 1.0,
                open_advance: None,
                open_override: None,
                delay_fn,
                fail_fn: None,
                fatal_fn: None,
                purposes: Mutex::new(Vec::new()),
                opens: AtomicUsize::new(0),
            }
        }
    }

    struct ScriptedRunner {
        clock: Arc<ManualClock>,
        key: TrialKey,
        ceiling: u32,
        reported_utilisation: f64,
        delay_fn: DelayFn,
        fail_fn: Option<FailFn>,
        fatal_fn: Option<FailFn>,
        pages_emitted: AtomicUsize,
        started_mono: f64,
    }

    impl PagePipeline for ScriptedPipeline {
        fn describe(&self) -> MachineInfo {
            let mut devices = vec![Device {
                id: "cpu".into(),
                label: "CPU".into(),
                formats: vec!["fp32".into()],
                provider: Some("cpu".into()),
                arch: Some("x86_64".into()),
                format_engines: Default::default(),
            }];
            if let Some(formats) = &self.gpu_formats {
                devices.push(Device {
                    id: "gpu:0".into(),
                    label: "GPU 0".into(),
                    formats: formats.clone(),
                    provider: Some("cuda".into()),
                    arch: Some("sm_89".into()),
                    format_engines: Default::default(),
                });
            }
            MachineInfo {
                host: HostInfo {
                    cpu: "scripted cpu".into(),
                    backend: "cpu".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    ..Default::default()
                },
                catalog: Catalog {
                    engines: self.engines.clone(),
                    detectors: vec!["ppocr-manga".into(), "animetext-blocks".into()],
                    devices,
                    engine_revisions: Default::default(),
                },
            }
        }

        fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
            self.open_for(spec, OpenPurpose::Session)
        }

        fn open_for(
            &self,
            spec: &RowSpec,
            purpose: OpenPurpose,
        ) -> Result<Box<dyn VolumeRunner>, String> {
            self.purposes.lock().push(purpose);
            let open_index = self.opens.fetch_add(1, Ordering::SeqCst);
            let pinned_engine = spec.pools.stage_device.get("engine").map(String::as_str);
            let engine_device = match (pinned_engine, &self.gpu_formats) {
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
                .unwrap_or_else(|| "fp32".into())
            } else {
                "fp32".into()
            };
            let width = spec
                .pools
                .stage_workers
                .get("engine")
                .copied()
                .unwrap_or(self.derived_width)
                .max(1);
            let mut key = TrialKey {
                precision,
                engine_device,
                detect_device,
                width,
            };
            if let Some(hook) = &self.open_override {
                hook(&mut key, open_index);
            }
            if let Some(hook) = &self.open_advance {
                let dt = hook(&key, open_index);
                if dt > 0.0 {
                    self.clock.advance(dt);
                }
            }
            Ok(Box::new(ScriptedRunner {
                clock: self.clock.clone(),
                key,
                ceiling: self.width_ceiling,
                reported_utilisation: self.reported_utilisation,
                delay_fn: self.delay_fn.clone(),
                fail_fn: self.fail_fn.clone(),
                fatal_fn: self.fatal_fn.clone(),
                pages_emitted: AtomicUsize::new(0),
                started_mono: self.clock.monotonic(),
            }))
        }
    }

    impl VolumeRunner for ScriptedRunner {
        fn ready(&self) -> ReadyInfo {
            let mut stage_workers = BTreeMap::new();
            stage_workers.insert("engine".into(), self.key.width);
            let mut stage_device = BTreeMap::new();
            stage_device.insert("engine".into(), self.key.engine_device.clone());
            if let Some(d) = &self.key.detect_device {
                stage_device.insert("detect".into(), d.clone());
            }
            ReadyInfo {
                stage_workers,
                stage_device,
                precision: Some(self.key.precision.clone()),
                ..Default::default()
            }
        }

        fn width_ceilings(&self) -> BTreeMap<String, u32> {
            BTreeMap::from([("engine".into(), self.ceiling)])
        }

        fn stats(&self) -> Option<PipelineReport> {
            let elapsed = (self.clock.monotonic() - self.started_mono).max(0.001);
            let items = self.pages_emitted.load(Ordering::SeqCst) as u64;
            Some(PipelineReport {
                elapsed_seconds: elapsed,
                items,
                stages: vec![StageReport {
                    key: "engine".into(),
                    name: "scripted".into(),
                    device: self.key.engine_device.clone(),
                    workers: self.key.width,
                    items,
                    busy_seconds: elapsed * f64::from(self.key.width) * self.reported_utilisation,
                    utilisation: self.reported_utilisation,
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

        fn run_volume(
            &self,
            archive: &Path,
            _meta: &VolumeMeta,
            out: &Path,
            progress: &dyn Fn(PageProgress),
            cancel: &CancelToken,
        ) -> Result<VolumeOutcome, RunError> {
            let pages = bunko_processor::bench::sample_pages(archive).map_err(RunError::Volume)?;
            let total = pages.len() as u32;
            progress(PageProgress::Started { pages: total });
            let mut failed = 0u32;
            for i in 0..pages.len() {
                if cancel.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                let idx = self.pages_emitted.fetch_add(1, Ordering::SeqCst);
                if self.fatal_fn.as_ref().is_some_and(|f| f(&self.key, idx)) {
                    return Err(RunError::Fatal("simulated measurement fatal".into()));
                }
                let dt = (self.delay_fn)(&self.key, idx);
                if dt > 0.0 {
                    self.clock.advance(dt);
                }
                let is_fail = self.fail_fn.as_ref().is_some_and(|f| f(&self.key, idx));
                if is_fail {
                    failed += 1;
                    progress(PageProgress::PageFailed {
                        done: i as u32 + 1,
                        total,
                    });
                } else {
                    progress(PageProgress::Page {
                        done: i as u32 + 1,
                        total,
                    });
                }
            }
            let _ = std::fs::write(out, b"{}");
            Ok(VolumeOutcome {
                pages: total - failed,
                failed_pages: failed,
                stats: self.stats(),
            })
        }
    }

    fn run_scripted_with_cancel(
        pipeline: &ScriptedPipeline,
        op: BenchOp,
        config: BenchConfig,
        pages: usize,
        cancel: &CancelToken,
    ) -> (Result<(), BenchAbort>, Seen) {
        let dir = tempfile::tempdir().unwrap();
        let sample_path = sample(dir.path(), pages);
        let op = BenchOp {
            sample: sample_path.to_string_lossy().into_owned(),
            pages: pages as u32,
            ..op
        };
        let events: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        let say = |e: Event| events.lock().push(e);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let res = BenchRun::new(pipeline, &op, sample_path, work, &config, cancel, &say).run();
        let seen = sort(events.into_inner(), &op.bid);
        (res, seen)
    }

    fn run_scripted(
        pipeline: &ScriptedPipeline,
        op: BenchOp,
        config: BenchConfig,
        pages: usize,
    ) -> (Result<(), BenchAbort>, Seen) {
        let cancel = CancelToken::new();
        run_scripted_with_cancel(pipeline, op, config, pages, &cancel)
    }

    fn prod_config(clock: Arc<ManualClock>) -> BenchConfig {
        BenchConfig {
            clock: Some(clock),
            server_supports_bench_modes: true,
            ..BenchConfig::default()
        }
    }

    /// B1 proving test: CPU fake with useful width 2 through PRODUCTION defaults
    /// (20 s window, 4 warmup pages, 900 s budget) wins at width 2 and opens every
    /// benchmark session with OpenPurpose::BenchmarkFull (live tuning frozen).
    #[test]
    fn cpu_fake_through_production_defaults_wins_at_width_2() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let pipeline = ScriptedPipeline::new(
            clock.clone(),
            Arc::new(|key, _| match key.width {
                1 => 0.20, // 5 p/s
                2 => 0.10, // 10 p/s
                _ => 0.15, // 6.67 p/s (contends past 2)
            }),
        );
        let op = BenchOp {
            bid: "bench-prod".into(),
            spec: spec("fake", "auto-accuracy", &[]),
            sample: String::new(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Full),
        };
        let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
        assert_eq!(res, Ok(()));
        let done = seen.done.expect("bench_done");
        assert_eq!(done["mode"], "full");
        assert_eq!(done["outcome"], "complete");
        assert_eq!(done["best"]["stage_workers"], json!({"engine": 2}));
        assert!(f(&done["best"]["window_seconds"]) >= 20.0);
        assert_eq!(done["coverage"]["width_search"]["performed"], true);
        assert_eq!(done["coverage"]["width_search"]["completed"], true);
        let purposes = pipeline.purposes.lock().clone();
        assert!(!purposes.is_empty());
        assert!(purposes.iter().all(|p| *p == OpenPurpose::BenchmarkFull));
    }

    /// B1 proving test: timestamp vector replays on a fake clock with production defaults:
    /// 1) steady 5 s prefix then slowdown must NOT beat a steady faster rival;
    /// 2) 4 s slow start then recovery must NOT be aborted as futile;
    /// 3) busy 4-worker pool (90% busy > old 75% skip) that holds at 3 must narrow to 3;
    /// 4) bursty equal timestamps (zero span) must be rejected;
    /// 5) 0.7 s stall inside a quick preview must be rejected.
    #[test]
    fn fake_clock_timestamp_replays_match_full_window_reference() {
        // 1. Steady 5 s prefix (0.1 s/page for 50 MEASURED pages after 4 warmup + 4 fill = 8)
        //    then slowdown (0.5 s/page) on bf16, vs steady 0.2 s/page on fp32 -> full 20 s
        //    window picks fp32! Sample is 64 pages so feed 1 contains the entire 5 s fast prefix.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|key, page_idx| match key.precision.as_str() {
                    "bf16" => {
                        // Warmup uses 4 pages (0..4); feed 1 fill uses 4 pages (4..8).
                        // Measured pages 0..50 (idx 8..58) run at 0.10 s/page (steady 5.0 s prefix),
                        // then slow to 0.50 s/page thereafter.
                        if page_idx < 58 { 0.10 } else { 0.50 }
                    }
                    _ => 0.20,
                }),
            );
            pipeline.engines = vec!["hayai-nova".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into(), "bf16".into()]);
            pipeline.width_ceiling = 1;
            let op = BenchOp {
                bid: "bench-slowdown".into(),
                spec: spec("hayai-nova", "auto-balanced", &[]),
                sample: String::new(),
                pages: 64,
                precision_only: true,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 64);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "complete");
            assert_eq!(
                done["precision"], "fp32",
                "steady rival must beat slowing prefix: {done:#?}"
            );
        }

        // 2. 4 s slow start (0.5 s/page for 8 pages) then fast recovery (0.05 s/page) on fp16,
        //    vs steady 0.2 s/page on bf16 -> full 20 s window picks fp16 (never futile-aborted)!
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|key, page_idx| match key.precision.as_str() {
                    "bf16" => 0.20,
                    "fp16" => {
                        if page_idx < 16 {
                            0.50
                        } else {
                            0.05
                        }
                    }
                    _ => 0.30,
                }),
            );
            pipeline.engines = vec!["hayai-nova".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into(), "fp16".into(), "bf16".into()]);
            pipeline.width_ceiling = 1;
            let op = BenchOp {
                bid: "bench-recovery".into(),
                spec: spec("hayai-nova", "auto-speed", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: true,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "complete");
            assert_eq!(
                done["precision"], "fp16",
                "recovering candidate must win: {done:#?}"
            );
        }

        // 3. Busy 4-worker pool (90% busy > old 75% skip) that holds throughput at 3 workers:
        //    must still try narrowing and pick 3!
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|key, _| match key.width {
                    4 | 3 => 0.10, // identical 10 p/s at 4 and 3
                    2 => 0.14,     // drops > 1% at 2
                    _ => 0.20,
                }),
            );
            pipeline.derived_width = 4;
            pipeline.width_ceiling = 5;
            pipeline.reported_utilisation = 0.90;
            let op = BenchOp {
                bid: "bench-narrow".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "complete");
            assert_eq!(
                done["best"]["stage_workers"],
                json!({"engine": 3}),
                "90% busy 4-worker pool must still narrow to 3: {done:#?}"
            );
        }

        // 4. Bursty equal timestamps (zero span) -> incomplete/rejected in both full and quick.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.0));
            let op = BenchOp {
                bid: "bench-burst-full".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock.clone()), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert!(done["best"].is_null());

            let op_q = BenchOp {
                bid: "bench-burst-quick".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipeline, op_q, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "zero_span", "{done:#?}");
            assert!(done["estimate"].is_null());
            assert!(done["best"].is_null());
        }

        // 5. Exactly ONE 0.7 s stall inside quick preview's measured window followed by steady
        //    0.1 s emissions -> rejected as stall (never forgotten on extension).
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipeline = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|_, page_idx| if page_idx == 20 { 0.7 } else { 0.1 }),
            );
            let op = BenchOp {
                bid: "bench-quick-stall".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 64,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 64);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "stall", "{done:#?}");
            assert!(done["estimate"].is_null());
            assert!(done["best"].is_null());
        }
    }

    /// B1 proving test: quick preview on a stable fast baseline yields one estimate in
    /// ~5 s (preserving short_window=true), never sets actionable best, and failed/sparse
    /// feeds yield no confident estimate.
    #[test]
    fn quick_preview_stable_sparse_and_failed_emissions() {
        // Stable fast baseline: stops at ~5 s with >= 16 emissions, preserves short_window=true.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.10));
            let op = BenchOp {
                bid: "bench-q-ok".into(),
                spec: spec("fake", "auto-accuracy", &[("engine", 3)]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock.clone()), 32);
            assert_eq!(res, Ok(()));
            assert_eq!(seen.trials.len(), 1);
            let done = seen.done.unwrap();
            assert_eq!(done["mode"], "quick");
            assert_eq!(done["outcome"], "estimate", "{done:#?}");
            assert_eq!(done["reason"], "quick_estimate");
            assert!(
                done["best"].is_null(),
                "quick preview must not set actionable best"
            );
            let est = done["estimate"].as_object().expect("estimate object");
            assert_eq!(est["label"], "estimate");
            assert_eq!(
                est["short_window"], true,
                "10 s short_window flag preserved"
            );
            assert!(f(&est["window_seconds"]) >= 5.0 && f(&est["window_seconds"]) < 8.0);
            assert!(est["pages_measured"].as_u64().unwrap() >= 16);
            assert!((f(&est["pages_per_second"]) - 10.0).abs() < 0.5);
            // Kept the machine's actual configured width (3), not cleared to derived (1).
            assert_eq!(est["stage_workers"], json!({"engine": 3}));
            assert!(
                pipeline
                    .purposes
                    .lock()
                    .iter()
                    .all(|p| *p == OpenPurpose::BenchmarkQuick)
            );
        }

        // Failed emission counted immediately via PageProgress::PageFailed even when the
        // volume is cancelled by the quick window before it can return VolumeOutcome.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.10));
            // Sample of 128 pages at 0.10 s/page: quick stops via child cancellation around
            // ~55 pages (well before page 128), so the pass exits with RunError::Cancelled
            // and NEVER returns VolumeOutcome { failed_pages: ... }. Page 10 fails early.
            pipeline.fail_fn = Some(Arc::new(|_, idx| idx == 10));
            let op = BenchOp {
                bid: "bench-q-fail".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 128,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 128);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "failed_emissions");
            assert!(done["estimate"].is_null());
            assert!(done["best"].is_null());
        }

        // Sparse feed (< 16 pages in 20 s): yields no confident estimate.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            // 2.5 s per page -> 8 pages in 20 s (< 16 minimum).
            let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 2.5));
            let op = BenchOp {
                bid: "bench-q-sparse".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "insufficient_data");
            assert!(done["estimate"].is_null());
            assert!(done["best"].is_null());
        }
    }

    /// B1 proving test: deadline expiry at every cut point (before 2nd precision format,
    /// CPU engine placement, CPU detect placement, widening, narrowing, midway through
    /// a refill) marks the benchmark incomplete with `best: null` and exact coverage.
    #[test]
    fn deadline_expiry_at_every_phase_marks_incomplete() {
        // 1. Before 2nd precision format.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            pipeline.engines = vec!["hayai-nova".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into(), "bf16".into()]);
            let op = BenchOp {
                bid: "cut-prec".into(),
                spec: spec("hayai-nova", "auto-balanced", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: Some(25.0), // enough for 1st format (20s), expired before 2nd
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["precision"]["done"], false);
            assert_eq!(done["coverage"]["precision"]["skipped"], json!(["fp32"]));
        }

        // 2. Before CPU engine placement.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            pipeline.engines = vec!["nar-small".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into()]);
            let op = BenchOp {
                bid: "cut-engine".into(),
                spec: spec("nar-small", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: Some(25.0),
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["engine_placement"]["done"], false);
            assert_eq!(
                done["coverage"]["engine_placement"]["skipped"],
                json!(["cpu"])
            );
        }

        // 3. Before CPU detect placement.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            pipeline.engines = vec!["hayai-nova".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into()]);
            pipeline.detect_on_gpu = true;
            let mut row = spec("hayai-nova", "auto-accuracy", &[]);
            row.detector = Some("animetext-blocks".into());
            let op = BenchOp {
                bid: "cut-detect".into(),
                spec: row,
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: Some(25.0),
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["detect_placement"]["done"], false);
            assert_eq!(
                done["coverage"]["detect_placement"]["skipped"],
                json!(["cpu"])
            );
        }

        // 4. Before widening.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            let op = BenchOp {
                bid: "cut-widen".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: Some(25.0),
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["width_search"]["completed"], false);
            assert_eq!(done["coverage"]["width_search"]["stop_reason"], "deadline");
        }

        // 5. Before narrowing (widening reaches ceiling/no_gain, then deadline expires before narrow).
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|key, _| if key.width == 2 { 0.1 } else { 0.2 }),
            );
            pipeline.derived_width = 3;
            pipeline.width_ceiling = 4;
            let op = BenchOp {
                bid: "cut-narrow".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                // Trial 1 (width 3) takes ~28s, trial 2 (widen 4) takes ~22s -> total ~50s;
                // budget 45s expires during trial 2, so narrowing sees deadline expired.
                budget_seconds: Some(45.0),
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["width_search"]["completed"], false);
            assert_eq!(done["coverage"]["width_search"]["stop_reason"], "deadline");
        }

        // 6. Midway through a real multi-feed refill: feed 1 finishes within budget (3.2 s < 6.0 s),
        //    feed 2 runs (capped at max_repeat=2 -> +6.4 s) crossing the 6.0 s budget while still
        //    below 20.0 s, so feed 3 is cut by deadline.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            let op = BenchOp {
                bid: "cut-refill".into(),
                spec: spec("fake", "auto-accuracy", &[]),
                sample: String::new(),
                pages: 16,
                precision_only: false,
                budget_seconds: Some(6.0),
                mode: Some(BenchMode::Full),
            };
            let mut cfg = prod_config(clock);
            cfg.rules.max_repeat = 2;
            let (res, seen) = run_scripted(&pipeline, op, cfg, 16);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(seen.trials.len(), 1);
            assert!(seen.trials[0]["passes"].as_u64().unwrap() >= 2);
            assert!(f(&seen.trials[0]["window_seconds"]) < 20.0);
        }

        // 7. Deadline expires INSIDE a runner open (`open_advance`) during precision phase.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
            pipeline.engines = vec!["hayai-nova".into()];
            pipeline.gpu_formats = Some(vec!["fp32".into(), "bf16".into()]);
            pipeline.open_advance = Some(Arc::new(|key, idx| {
                if idx > 0 && key.precision == "fp32" {
                    30.0
                } else {
                    0.0
                }
            }));
            let op = BenchOp {
                bid: "cut-open".into(),
                spec: spec("hayai-nova", "auto-balanced", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: Some(40.0),
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipeline, op, prod_config(clock), 32);
            assert_eq!(res, Ok(()));
            let done = seen.done.unwrap();
            assert_eq!(done["outcome"], "incomplete", "{done:#?}");
            assert_eq!(done["reason"], "deadline");
            assert!(done["best"].is_null());
            assert_eq!(done["coverage"]["precision"]["skipped"], json!(["fp32"]));
        }
    }

    /// B1 proving test: a documented trial cap (max_trials) without deadline expiry is
    /// complete, distinct from a deadline cut.
    #[test]
    fn trial_cap_is_complete_and_distinct_from_deadline() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let mut pipeline = ScriptedPipeline::new(
            clock.clone(),
            Arc::new(|key, _| 0.40 / f64::from(key.width)),
        );
        pipeline.width_ceiling = 8;
        let mut cfg = prod_config(clock);
        cfg.max_trials = 3;
        let op = BenchOp {
            bid: "cap-ok".into(),
            spec: spec("fake", "auto-accuracy", &[]),
            sample: String::new(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Full),
        };
        let (res, seen) = run_scripted(&pipeline, op, cfg, 32);
        assert_eq!(res, Ok(()));
        let done = seen.done.unwrap();
        assert_eq!(done["outcome"], "complete", "{done:#?}");
        assert_eq!(done["reason"], "trial_cap");
        assert_eq!(done["coverage"]["width_search"]["completed"], true);
        assert_eq!(done["coverage"]["width_search"]["stop_reason"], "trial_cap");
        assert_eq!(done["best"]["stage_workers"], json!({"engine": 3}));
    }

    /// B1 proving test: a processor talking to a legacy server (`server_supports_bench_modes=false`)
    /// never emits an incomplete or quick result as ordinary `BenchDone`.
    #[test]
    fn legacy_server_never_receives_partial_or_quick_bench_done() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let pipeline = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.2));
        let mut cfg = prod_config(clock.clone());
        cfg.server_supports_bench_modes = false;

        let op_cut = BenchOp {
            bid: "legacy-cut".into(),
            spec: spec("fake", "auto-accuracy", &[]),
            sample: String::new(),
            pages: 32,
            precision_only: false,
            budget_seconds: Some(25.0),
            mode: None,
        };
        let (res, seen) = run_scripted(&pipeline, op_cut, cfg.clone(), 32);
        assert!(matches!(res, Err(BenchAbort::Fatal(_))), "{res:?}");
        assert!(
            seen.done.is_none(),
            "must not emit BenchDone to legacy server"
        );

        let op_quick = BenchOp {
            bid: "legacy-quick".into(),
            spec: spec("fake", "auto-accuracy", &[]),
            sample: String::new(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Quick),
        };
        let (res, seen) = run_scripted(&pipeline, op_quick, cfg, 32);
        assert!(matches!(res, Err(BenchAbort::Fatal(_))), "{res:?}");
        assert!(seen.done.is_none());
    }

    /// B1 proving test: a runner that completes warm-up cleanly and then stalls mid-feed
    /// is cancelled by `no_emission_timeout` and reports `outcome = "incomplete"`,
    /// `reason = "no_emissions"` with null `estimate` and `best`.
    #[test]
    fn no_emission_timeout_cancels_stalled_quick_feed() {
        struct StallAfterWarmupPipeline;
        struct StallAfterWarmupRunner {
            calls: AtomicUsize,
        }
        impl PagePipeline for StallAfterWarmupPipeline {
            fn describe(&self) -> MachineInfo {
                MachineInfo {
                    host: HostInfo {
                        cpu: "test".into(),
                        ..Default::default()
                    },
                    catalog: Catalog {
                        engines: vec!["fake".into()],
                        devices: vec![Device {
                            id: "cpu".into(),
                            label: "CPU".into(),
                            formats: vec!["fp32".into()],
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                }
            }
            fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
                self.open_for(spec, OpenPurpose::Session)
            }
            fn open_for(
                &self,
                _spec: &RowSpec,
                _purpose: OpenPurpose,
            ) -> Result<Box<dyn VolumeRunner>, String> {
                Ok(Box::new(StallAfterWarmupRunner {
                    calls: AtomicUsize::new(0),
                }))
            }
        }
        impl VolumeRunner for StallAfterWarmupRunner {
            fn ready(&self) -> ReadyInfo {
                ReadyInfo {
                    stage_workers: BTreeMap::from([("engine".into(), 1)]),
                    stage_device: BTreeMap::from([("engine".into(), "cpu".into())]),
                    precision: Some("fp32".into()),
                    ..Default::default()
                }
            }
            fn run_volume(
                &self,
                archive: &Path,
                _meta: &VolumeMeta,
                _out: &Path,
                progress: &dyn Fn(PageProgress),
                cancel: &CancelToken,
            ) -> Result<VolumeOutcome, RunError> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                let pages = bunko_processor::bench::sample_pages(archive)
                    .map_err(RunError::Volume)?
                    .len() as u32;
                progress(PageProgress::Started { pages });
                if call == 0 {
                    // Warm-up completes cleanly.
                    for i in 1..=pages {
                        progress(PageProgress::Page {
                            done: i,
                            total: pages,
                        });
                    }
                    return Ok(VolumeOutcome {
                        pages,
                        failed_pages: 0,
                        stats: None,
                    });
                }
                // Measured feed emits 1 page then stalls until the no-emission watchdog cancels it.
                progress(PageProgress::Page {
                    done: 1,
                    total: pages,
                });
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(RunError::Cancelled)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = sample(dir.path(), 8);
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let cfg = BenchConfig {
            no_emission_timeout: Duration::from_millis(80),
            load_warmup_timeout: Duration::from_secs(10),
            warmup_pages: 2,
            server_supports_bench_modes: true,
            ..BenchConfig::default()
        };
        let op = BenchOp {
            bid: "bench-hang".into(),
            spec: row("fake"),
            sample: path.to_string_lossy().into_owned(),
            pages: 8,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Quick),
        };
        let events: Mutex<Vec<Event>> = Mutex::new(Vec::new());
        let cancel = CancelToken::new();
        let say = |e: Event| events.lock().push(e);
        let res = BenchRun::new(
            &StallAfterWarmupPipeline,
            &op,
            path,
            work,
            &cfg,
            &cancel,
            &say,
        )
        .run();
        assert_eq!(res, Ok(()));
        let seen = sort(events.into_inner(), "bench-hang");
        assert!(
            seen.ready.is_some(),
            "warm-up must complete before stalling"
        );
        let done = seen.done.expect("BenchDone");
        assert_eq!(done["outcome"], "incomplete", "{done:#?}");
        assert_eq!(done["reason"], "no_emissions", "{done:#?}");
        assert!(done["estimate"].is_null());
        assert!(done["best"].is_null());
    }

    #[test]
    fn p1_width_trial_opening_past_deadline_never_measures_or_completes() {
        let clock = Arc::new(ManualClock::new(0.0));
        let width2_feeds = Arc::new(AtomicUsize::new(0));
        let width2_feeds_c = width2_feeds.clone();
        let mut pipe = ScriptedPipeline::new(
            clock.clone(),
            Arc::new(move |key, _idx| {
                if key.width == 2 {
                    width2_feeds_c.fetch_add(1, Ordering::SeqCst);
                }
                1.0
            }),
        );
        pipe.width_ceiling = 4;
        pipe.reported_utilisation = 0.95;
        // Budget = 35s. Warmup takes 4s, baseline (20s window + 4 fill = 24s) finishes around 28s.
        // Opening width=2 advances clock by 15s, pushing past the 35s deadline before feed 1.
        pipe.open_advance = Some(Arc::new(|key, _| if key.width == 2 { 15.0 } else { 0.0 }));

        let op = BenchOp {
            bid: "bench-p1".into(),
            spec: row("fake"),
            sample: String::new(),
            pages: 30,
            precision_only: false,
            budget_seconds: Some(35.0),
            mode: Some(BenchMode::Full),
        };
        let cfg = BenchConfig {
            clock: Some(clock as Arc<dyn Clock>),
            server_supports_bench_modes: true,
            ..Default::default()
        };
        let (res, events) = run_scripted(&pipe, op, cfg, 30);
        res.expect("benchmark returns Ok with explicit incomplete outcome");
        assert_eq!(
            width2_feeds.load(Ordering::SeqCst),
            0,
            "trial 2 must NOT feed a single page once opening crossed the deadline"
        );
        let done = events.done.expect("BenchDone");
        assert_eq!(done["outcome"], "incomplete");
        assert_eq!(done["reason"], "deadline");
        assert!(
            done["best"].is_null(),
            "deadline-cut run must not emit best"
        );
        assert_eq!(done["coverage"]["width_search"]["completed"], false);
        assert_eq!(done["coverage"]["width_search"]["stop_reason"], "deadline");
    }

    #[test]
    fn p2_engine_and_detect_cpu_measurement_fatal_never_certifies_gpu() {
        // Subcase A: engine placement (charspot-small on GPU + CPU).
        // CPU runner opens cleanly, then returns RunError::Fatal during measurement.
        {
            let clock = Arc::new(ManualClock::new(0.0));
            let mut pipe = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 1.0));
            pipe.engines = vec!["charspot-small".into()];
            pipe.gpu_formats = Some(vec!["fp32".into()]);
            pipe.width_ceiling = 1;
            pipe.fatal_fn = Some(Arc::new(|key, idx| key.engine_device == "cpu" && idx == 2));

            let op = BenchOp {
                bid: "bench-p2-engine".into(),
                spec: row("charspot-small"),
                sample: String::new(),
                pages: 30,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let cfg = BenchConfig {
                clock: Some(clock.clone() as Arc<dyn Clock>),
                server_supports_bench_modes: true,
                ..Default::default()
            };
            let (res, events) = run_scripted(&pipe, op.clone(), cfg, 30);
            res.expect("modern server receives explicit incomplete BenchDone");
            let done = events.done.expect("BenchDone");
            assert_eq!(done["outcome"], "incomplete");
            assert!(
                done["best"].is_null(),
                "must not certify GPU when CPU measurement crashed"
            );
            let ep = &done["coverage"]["engine_placement"];
            assert_eq!(ep["done"], false);
            assert_eq!(ep["stop_reason"], "measurement_failed");
            assert!(
                ep["load_failed"].as_array().is_some_and(|a| a.is_empty()),
                "runtime measurement fatal must NOT be recorded as load_failed: {ep}"
            );

            // Legacy server must receive Fatal rather than an incomplete BenchDone.
            let legacy_cfg = BenchConfig {
                clock: Some(clock.clone() as Arc<dyn Clock>),
                server_supports_bench_modes: false,
                ..Default::default()
            };
            let (legacy_res, legacy_events) = run_scripted(&pipe, op, legacy_cfg, 30);
            assert!(
                matches!(legacy_res, Err(BenchAbort::Fatal(_))),
                "legacy server must get Fatal, got {legacy_res:?}"
            );
            assert!(legacy_events.done.is_none());
        }

        // Subcase B: detect placement (manga-ocr + animetext-blocks with detect on GPU).
        // CPU detect runner opens cleanly, then returns RunError::Fatal during measurement.
        {
            let clock = Arc::new(ManualClock::new(0.0));
            let mut pipe = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 1.0));
            pipe.engines = vec!["manga-ocr".into()];
            pipe.gpu_formats = Some(vec!["fp32".into()]);
            pipe.detect_on_gpu = true;
            pipe.width_ceiling = 1;
            pipe.fatal_fn = Some(Arc::new(|key, idx| {
                key.detect_device.as_deref() == Some("cpu") && idx == 2
            }));

            let mut spec = row("manga-ocr");
            spec.detector = Some("animetext-blocks".into());
            let op = BenchOp {
                bid: "bench-p2-detect".into(),
                spec,
                sample: String::new(),
                pages: 30,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let cfg = BenchConfig {
                clock: Some(clock.clone() as Arc<dyn Clock>),
                server_supports_bench_modes: true,
                ..Default::default()
            };
            let (res, events) = run_scripted(&pipe, op, cfg, 30);
            res.expect("modern server receives explicit incomplete BenchDone");
            let done = events.done.expect("BenchDone");
            assert_eq!(done["outcome"], "incomplete");
            assert!(
                done["best"].is_null(),
                "must not certify GPU detect when CPU measurement crashed"
            );
            let dp = &done["coverage"]["detect_placement"];
            assert_eq!(dp["done"], false);
            assert_eq!(dp["stop_reason"], "measurement_failed");
            assert!(
                dp["load_failed"].as_array().is_some_and(|a| a.is_empty()),
                "runtime measurement fatal must NOT be recorded as load_failed: {dp}"
            );
        }
    }

    #[test]
    fn p3_quick_retains_stall_across_extension_and_enforces_max_window() {
        // Subcase A: 64-page sample at 0.1 s/page with ONE single 0.7 s stall after fill
        // (then steady 0.1 s/page thereafter). Extending to a second feed MUST NOT erase
        // the stall from feed 1 and produce a confident estimate.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipe = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|_, idx| {
                    // Warmup consumes 4 pages (0..4); feed 1 fill is 4 pages (4..8).
                    // Inject exactly ONE 0.7 s stall inside feed 1's measured window.
                    if idx == 20 { 0.7 } else { 0.1 }
                }),
            );
            let op = BenchOp {
                bid: "bench-p3-stall".into(),
                spec: row("fake"),
                sample: String::new(),
                pages: 64,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipe, op, prod_config(clock), 64);
            res.expect("quick returns Ok");
            let done = seen.done.expect("BenchDone");
            assert_eq!(
                done["outcome"], "incomplete",
                "single stall in feed 1 must NOT be forgotten on extension: {done:#?}"
            );
            assert_eq!(done["reason"], "stall", "{done:#?}");
            assert!(done["estimate"].is_null());
        }

        // Subcase B: slow runner at 1.4 s/page. Fill = 4 pages (5.6 s).
        // 15th measured emission arrives at 19.6 s (< 16 min_pages);
        // 16th measured emission arrives at 21.0 s (> 20.0 s max_window).
        // Must NOT accept Stable past the 20 s limit!
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let pipe = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 1.4));
            let op = BenchOp {
                bid: "bench-p3-maxwin".into(),
                spec: row("fake"),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Quick),
            };
            let (res, seen) = run_scripted(&pipe, op, prod_config(clock), 32);
            res.expect("quick returns Ok");
            let done = seen.done.expect("BenchDone");
            assert_eq!(
                done["outcome"], "incomplete",
                "16th emission at 21 s > 20 s max_window must NOT be accepted as estimate: {done:#?}"
            );
            assert!(done["estimate"].is_null());
        }
    }

    #[test]
    fn p4_precision_fallback_not_credited_and_placement_comes_from_winner() {
        // Subcase A: GPU precision candidate `fp32` silently falls back to CPU on open.
        // Precision coverage must record `fp32` in `load_failed`, NOT `completed`.
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipe = ScriptedPipeline::new(clock.clone(), Arc::new(|_, _| 0.5));
            pipe.engines = vec!["hayai-nova".into()];
            pipe.gpu_formats = Some(vec!["fp32".into(), "bf16".into()]);
            pipe.width_ceiling = 1;
            pipe.open_override = Some(Arc::new(|key, open_idx| {
                // Open 0 is initial auto load (bf16 on gpu:0); when fp32 is requested,
                // simulate an engine that silently falls back to CPU.
                if open_idx > 0 && key.precision == "fp32" {
                    key.engine_device = "cpu".into();
                }
            }));
            let op = BenchOp {
                bid: "bench-p4-fallback".into(),
                spec: spec("hayai-nova", "auto-balanced", &[]),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipe, op, prod_config(clock), 32);
            res.expect("complete with bf16 while fp32 marked load_failed");
            let done = seen.done.expect("BenchDone");
            let pc = &done["coverage"]["precision"];
            assert!(
                pc["load_failed"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "fp32")),
                "CPU fallback must be recorded in load_failed, not completed: {pc}"
            );
            assert!(
                !pc["completed"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "fp32")),
                "CPU fallback must NOT be recorded in completed: {pc}"
            );
        }

        // Subcase B: final `best.stage_device` delta comes from winning trial, NOT `self.current`
        // (which may be a rejected width trial).
        {
            let clock = Arc::new(ManualClock::new(1000.0));
            let mut pipe = ScriptedPipeline::new(
                clock.clone(),
                Arc::new(|key, _| if key.width == 1 { 0.5 } else { 1.0 }),
            );
            pipe.engines = vec!["fake".into()];
            pipe.gpu_formats = Some(vec!["fp32".into()]);
            pipe.width_ceiling = 2;
            pipe.reported_utilisation = 0.95;
            pipe.open_override = Some(Arc::new(|key, _| {
                // Width 2 (which loses) reports engine on CPU; winning width 1 ran on gpu:0.
                if key.width == 2 {
                    key.engine_device = "cpu".into();
                }
            }));
            let op = BenchOp {
                bid: "bench-p4-winner-dev".into(),
                spec: row("fake"),
                sample: String::new(),
                pages: 32,
                precision_only: false,
                budget_seconds: None,
                mode: Some(BenchMode::Full),
            };
            let (res, seen) = run_scripted(&pipe, op, prod_config(clock), 32);
            res.expect("complete");
            let done = seen.done.expect("BenchDone");
            assert_eq!(done["outcome"], "complete");
            assert_eq!(
                done["best"]["stage_device"],
                json!({}),
                "winning trial 1 stayed on gpu:0; rejected trial 2's cpu device must NOT leak into best: {done:#?}"
            );
        }
    }

    #[test]
    fn p5_cancel_during_precision_settle_aborts_without_emitting_complete() {
        let clock = Arc::new(ManualClock::new(1000.0));
        let cancel = CancelToken::new();
        let cancel_hook = cancel.clone();
        let mut pipe = ScriptedPipeline::new(
            clock.clone(),
            Arc::new(|key, _| if key.precision == "bf16" { 0.5 } else { 1.0 }),
        );
        pipe.engines = vec!["hayai-nova".into()];
        pipe.gpu_formats = Some(vec!["fp32".into(), "bf16".into()]);
        pipe.width_ceiling = 1;
        // Open 0: initial load (bf16). Open 1: fp32 trial (bf16 was already loaded for trial 1).
        // Open 2: settle("bf16") reload after precision_phase picked bf16!
        pipe.open_override = Some(Arc::new(move |key, open_idx| {
            if open_idx == 2 && key.precision == "bf16" {
                cancel_hook.cancel();
            }
        }));
        let op = BenchOp {
            bid: "bench-p5-settle-cancel".into(),
            spec: spec("hayai-nova", "auto-balanced", &[]),
            sample: String::new(),
            pages: 32,
            precision_only: true,
            budget_seconds: None,
            mode: Some(BenchMode::Full),
        };
        let (res, seen) = run_scripted_with_cancel(&pipe, op, prod_config(clock), 32, &cancel);
        assert_eq!(
            res,
            Err(BenchAbort::Cancelled),
            "cancellation during settle() must abort cleanly, not succeed"
        );
        assert!(
            seen.done.is_none(),
            "cancelled run must NOT emit BenchDone: {:?}",
            seen.done
        );
    }

    #[tokio::test]
    async fn p6_local_worker_refuses_incomplete_bench_done_on_legacy_mode_none_op() {
        use bunko_processor::worker::child::{ChildOptions, serve_child};
        use bunko_processor::worker::wire::{
            FromWorker, MAX_FRAME_BYTES, ToWorker, read_frame, write_frame,
        };
        use tokio::io::BufReader;

        let dir = tempfile::tempdir().unwrap();
        let sample_path = sample(dir.path(), 16);
        let fake = Arc::new(FakePipeline::new(FakeConfig {
            page_delay: Duration::from_millis(12),
            useful_width: 2,
            ..Default::default()
        }));
        let machine = fake.describe();
        let (server_io, child_io) = tokio::io::duplex(256 * 1024);
        let (child_in, child_out) = tokio::io::split(child_io);
        let (server_in, mut server_out) = tokio::io::split(server_io);
        let child_task = tokio::spawn(serve_child(
            fake,
            ChildOptions {
                results_dir: dir.path().join(".processing"),
                machine,
                report: serde_json::Value::Null,
                bench: BenchConfig {
                    rules: bunko_sched::bench::WindowRules {
                        min_window_seconds: 0.3,
                        short_window_seconds: 0.15,
                        ..Default::default()
                    },
                    ..BenchConfig::default()
                },
            },
            child_in,
            child_out,
        ));
        let mut reader = BufReader::new(server_in);
        let hello: FromWorker = read_frame(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
            .expect("hello");
        assert!(matches!(hello, FromWorker::Hello(_)));

        // Legacy host (same package version, protocol 1) sends mode: None with a tight budget
        // that cuts the benchmark incomplete. Worker must NOT emit an incomplete BenchDone!
        let legacy_op = Op::Bench(BenchOp {
            bid: "bench-p6-legacy".into(),
            spec: spec("fake", "auto-accuracy", &[]),
            sample: sample_path.to_string_lossy().into_owned(),
            pages: 16,
            precision_only: false,
            budget_seconds: Some(0.3),
            mode: None,
        });
        write_frame(&mut server_out, &ToWorker::Op(legacy_op))
            .await
            .unwrap();

        let mut events = Vec::new();
        loop {
            let Some(frame) = read_frame::<_, FromWorker>(&mut reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
            else {
                break;
            };
            if let FromWorker::Event(ev) = frame {
                let is_exit = matches!(&ev, Event::Exit { sid, .. } if sid == "bench-p6-legacy");
                events.push(ev);
                if is_exit {
                    break;
                }
            }
        }
        write_frame(&mut server_out, &ToWorker::Leave { wait_ms: 1000 })
            .await
            .unwrap();
        child_task.await.unwrap();

        let seen = sort(events, "bench-p6-legacy");
        assert!(
            seen.done.is_none(),
            "worker must NOT emit incomplete BenchDone to a legacy mode:None host: {:?}",
            seen.done
        );
        assert!(
            seen.fatal.is_some(),
            "worker must report Fatal instead of incomplete BenchDone to legacy host"
        );
    }

    #[test]
    fn p7_trial_cap_precedes_deadline_when_final_trial_crosses_budget() {
        let clock = Arc::new(ManualClock::new(1000.0));
        // max_trials = 2 (baseline width 1 + widen width 2).
        // Trial 1 takes ~24 s (within 40 s budget); trial 2 starts at ~24 s (within 40 s budget)
        // and finishes around ~48 s (past the 40 s deadline). Because trial 2 hit the structural
        // trial cap, the next loop check MUST report `outcome = "complete"`, `reason = "trial_cap"`,
        // NOT `outcome = "incomplete"`, `reason = "deadline"`.
        let mut pipe = ScriptedPipeline::new(
            clock.clone(),
            Arc::new(|key, _| if key.width == 1 { 1.0 } else { 0.8 }),
        );
        pipe.width_ceiling = 4;
        pipe.reported_utilisation = 0.95;

        let op = BenchOp {
            bid: "bench-p7-cap".into(),
            spec: row("fake"),
            sample: String::new(),
            pages: 30,
            precision_only: false,
            budget_seconds: Some(40.0),
            mode: Some(BenchMode::Full),
        };
        let mut cfg = prod_config(clock);
        cfg.max_trials = 2;
        let (res, seen) = run_scripted(&pipe, op, cfg, 30);
        assert_eq!(res, Ok(()));
        let done = seen.done.expect("BenchDone");
        assert_eq!(
            done["outcome"], "complete",
            "final allowed trial finishing past deadline must still stop on trial_cap: {done:#?}"
        );
        assert_eq!(done["reason"], "trial_cap", "{done:#?}");
        assert_eq!(done["coverage"]["width_search"]["completed"], true);
        assert_eq!(done["coverage"]["width_search"]["stop_reason"], "trial_cap");
        assert!(!done["best"].is_null());
    }
}

/// B3 proving test: Quick benchmarks use `run_volume_preview` with zero sidecar files
/// written or removed in the workspace, while Full benchmarks keep calling `run_volume`
/// and retain normal sidecar I/O and cleanup semantics.
mod b3_proving {
    use super::*;
    use bunko_processor::bench::BenchRun;
    use bunko_processor::pipeline::{
        CancelToken, MachineInfo, OpenPurpose, PagePipeline, PageProgress, ReadyInfo, RunError,
        VolumeMeta, VolumeOutcome, VolumeRunner,
    };
    use bunko_proto::{BenchMode, Catalog, Device, HostInfo};
    use bunko_sched::rate::{Clock, ManualClock};
    use parking_lot::Mutex;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct InstrumentedPipeline {
        clock: Arc<ManualClock>,
        full_calls: Arc<AtomicUsize>,
        preview_calls: Arc<AtomicUsize>,
        sidecars_written: Arc<AtomicUsize>,
    }

    struct InstrumentedRunner {
        clock: Arc<ManualClock>,
        purpose: OpenPurpose,
        full_calls: Arc<AtomicUsize>,
        preview_calls: Arc<AtomicUsize>,
        sidecars_written: Arc<AtomicUsize>,
    }

    impl PagePipeline for InstrumentedPipeline {
        fn describe(&self) -> MachineInfo {
            MachineInfo {
                host: HostInfo {
                    cpu: "test".into(),
                    ..Default::default()
                },
                catalog: Catalog {
                    engines: vec!["fake".into()],
                    devices: vec![Device {
                        id: "cpu".into(),
                        label: "CPU".into(),
                        formats: vec!["fp32".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            }
        }

        fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
            self.open_for(spec, OpenPurpose::Session)
        }

        fn open_for(
            &self,
            _spec: &RowSpec,
            purpose: OpenPurpose,
        ) -> Result<Box<dyn VolumeRunner>, String> {
            Ok(Box::new(InstrumentedRunner {
                clock: self.clock.clone(),
                purpose,
                full_calls: self.full_calls.clone(),
                preview_calls: self.preview_calls.clone(),
                sidecars_written: self.sidecars_written.clone(),
            }))
        }
    }

    impl VolumeRunner for InstrumentedRunner {
        fn ready(&self) -> ReadyInfo {
            ReadyInfo {
                stage_workers: BTreeMap::from([("detect".into(), 1)]),
                stage_device: BTreeMap::from([("engine".into(), "cpu".into())]),
                precision: Some("fp32".into()),
                ..Default::default()
            }
        }

        fn width_ceilings(&self) -> BTreeMap<String, u32> {
            BTreeMap::from([("detect".into(), 1)])
        }

        fn supports_preview_discard(&self) -> bool {
            self.purpose == OpenPurpose::BenchmarkQuick
        }

        fn run_volume(
            &self,
            archive: &Path,
            _meta: &VolumeMeta,
            out: &Path,
            progress: &dyn Fn(PageProgress),
            cancel: &CancelToken,
        ) -> Result<VolumeOutcome, RunError> {
            self.full_calls.fetch_add(1, Ordering::SeqCst);
            let pages = count_zip_pages(archive);
            progress(PageProgress::Started { pages });
            for i in 1..=pages {
                if cancel.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                self.clock.advance(0.2);
                progress(PageProgress::Page {
                    done: i,
                    total: pages,
                });
            }
            std::fs::write(out, b"{}").map_err(|e| RunError::Volume(e.to_string()))?;
            self.sidecars_written.fetch_add(1, Ordering::SeqCst);
            Ok(VolumeOutcome {
                pages,
                failed_pages: 0,
                stats: None,
            })
        }

        fn run_volume_preview(
            &self,
            archive: &Path,
            meta: &VolumeMeta,
            fallback_out: &Path,
            progress: &dyn Fn(PageProgress),
            cancel: &CancelToken,
        ) -> Result<VolumeOutcome, RunError> {
            if self.purpose != OpenPurpose::BenchmarkQuick {
                return self.run_volume(archive, meta, fallback_out, progress, cancel);
            }
            self.preview_calls.fetch_add(1, Ordering::SeqCst);
            let pages = count_zip_pages(archive);
            progress(PageProgress::Started { pages });
            for i in 1..=pages {
                if cancel.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                self.clock.advance(0.2);
                progress(PageProgress::Page {
                    done: i,
                    total: pages,
                });
            }
            Ok(VolumeOutcome {
                pages,
                failed_pages: 0,
                stats: None,
            })
        }
    }

    fn count_zip_pages(path: &Path) -> u32 {
        let f = std::fs::File::open(path).unwrap();
        let z = zip::ZipArchive::new(f).unwrap();
        z.len() as u32
    }

    #[test]
    fn quick_benchmark_uses_preview_without_sidecar_files_while_full_keeps_sidecar_io() {
        let dir = tempfile::tempdir().unwrap();
        let sample_path = sample(dir.path(), 32);

        // 1. Quick mode: calls `run_volume_preview`, writes 0 sidecars, leaves workspace clean.
        let clock = Arc::new(ManualClock::new(0.0));
        let full_calls = Arc::new(AtomicUsize::new(0));
        let preview_calls = Arc::new(AtomicUsize::new(0));
        let sidecars_written = Arc::new(AtomicUsize::new(0));
        let pipe = Arc::new(InstrumentedPipeline {
            clock: clock.clone(),
            full_calls: full_calls.clone(),
            preview_calls: preview_calls.clone(),
            sidecars_written: sidecars_written.clone(),
        });
        let work_q = dir.path().join("work-quick");
        std::fs::create_dir_all(&work_q).unwrap();
        // Pre-place sentinel `bench-0.mokuro` (warmup) and `bench-1.mokuro` (first quick pass):
        // Quick mode must skip both sidecar writes AND `remove_file` cleanup, so sentinels remain untouched!
        let q_sentinel = work_q.join("bench-1.mokuro");
        std::fs::write(&q_sentinel, b"sentinel").unwrap();
        let cfg = BenchConfig {
            clock: Some(clock.clone() as Arc<dyn Clock>),
            server_supports_bench_modes: true,
            ..Default::default()
        };
        let op = BenchOp {
            bid: "bench-b3-q".into(),
            spec: row("fake"),
            sample: sample_path.to_string_lossy().into_owned(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Quick),
        };
        let cancel = CancelToken::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let emit_buf = events.clone();
        let say = move |e: Event| emit_buf.lock().push(e);
        BenchRun::new(
            pipe.as_ref(),
            &op,
            sample_path.clone(),
            work_q.clone(),
            &cfg,
            &cancel,
            &say,
        )
        .run()
        .unwrap();
        assert_eq!(
            full_calls.load(Ordering::SeqCst),
            0,
            "quick must not call run_volume"
        );
        assert!(
            preview_calls.load(Ordering::SeqCst) >= 1,
            "quick must use run_volume_preview"
        );
        assert_eq!(
            sidecars_written.load(Ordering::SeqCst),
            0,
            "quick must write 0 sidecars"
        );
        assert_eq!(
            std::fs::read(&q_sentinel).ok().as_deref(),
            Some(b"sentinel".as_slice()),
            "quick must neither overwrite nor remove bench-1.mokuro when preview discard is supported"
        );
        let other_mokuros: Vec<_> = std::fs::read_dir(&work_q)
            .unwrap()
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.ends_with(".mokuro") && name != "bench-1.mokuro"
            })
            .collect();
        assert!(
            other_mokuros.is_empty(),
            "no sidecars created in quick workspace: {other_mokuros:?}"
        );

        // 2. Full mode: calls `run_volume` (NOT `run_volume_preview`), writes and cleans sidecars.
        let clock = Arc::new(ManualClock::new(0.0));
        let full_calls = Arc::new(AtomicUsize::new(0));
        let preview_calls = Arc::new(AtomicUsize::new(0));
        let sidecars_written = Arc::new(AtomicUsize::new(0));
        let pipe = Arc::new(InstrumentedPipeline {
            clock: clock.clone(),
            full_calls: full_calls.clone(),
            preview_calls: preview_calls.clone(),
            sidecars_written: sidecars_written.clone(),
        });
        let work_f = dir.path().join("work-full");
        std::fs::create_dir_all(&work_f).unwrap();
        let cfg = BenchConfig {
            clock: Some(clock.clone() as Arc<dyn Clock>),
            server_supports_bench_modes: true,
            ..Default::default()
        };
        let op = BenchOp {
            bid: "bench-b3-f".into(),
            spec: row("fake"),
            sample: sample_path.to_string_lossy().into_owned(),
            pages: 32,
            precision_only: false,
            budget_seconds: None,
            mode: Some(BenchMode::Full),
        };
        let cancel = CancelToken::new();
        let say = |_e: Event| {};
        BenchRun::new(
            pipe.as_ref(),
            &op,
            sample_path,
            work_f.clone(),
            &cfg,
            &cancel,
            &say,
        )
        .run()
        .unwrap();
        assert_eq!(
            preview_calls.load(Ordering::SeqCst),
            0,
            "full must NEVER call run_volume_preview"
        );
        assert!(
            full_calls.load(Ordering::SeqCst) >= 1,
            "full must call run_volume"
        );
        assert!(
            sidecars_written.load(Ordering::SeqCst) >= 1,
            "full keeps normal sidecar writes"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&work_f)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".mokuro"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "full cleans up its disposable sidecars"
        );
    }
}
