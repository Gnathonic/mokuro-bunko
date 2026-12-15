//! One open session: the models of a generation row, a running stage pipeline, and
//! volumes fed through it (spec ocr-recognizers §1.5, §2).
//!
//! The pipeline lives as long as the session, so it never drains between volumes:
//! with two volumes accepted (`overlap() == 2`) the next one is detecting while the
//! previous one is still in the engine. Volumes are fed in arrival order (a ticket
//! turnstile), each volume's pages come back to its own sink, which reorders them by
//! page index and reports progress in page order. A page that fails in any stage
//! becomes a blank page sized from its image header (omitted when even the header is
//! unreadable); a volume with no page left fails with `every page failed`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bunko_layout::sidecar::{
    MOKURO_FORMAT_VERSION, OcrEngine, Page, VolumeHeader, write_volume_sidecar,
};
use bunko_ocr::pages::ArchivePages;
use bunko_processor::{
    CancelToken, PageProgress, PipelineReport, ReadyInfo, RunError, VolumeMeta, VolumeOutcome,
    VolumeRunner,
};
use parking_lot::{Condvar, Mutex};
use tracing::{debug, error, info, warn};

use bunko_processor::SessionPurpose;

use crate::live::{FixedReason, LiveOptions, LiveSpec, StagePipeline, TuneConfig, WidthMode};
use crate::page::{Engines, Finished, State, VolumeCtx, Work};
use crate::plan::{Road, STAGE_DETECT, STAGE_ENGINE, STAGE_LAYOUT, STAGE_POST, StagePlan};
use crate::stages::{Clock, PanicFn, StageDef, StageFn, SystemClock, spawn_thread};

/// Everything a session needs to write sidecars besides its pages.
pub struct SessionInfo {
    pub engine: String,
    /// The line detector the pages were read with (`ocr_engine.detector`).
    pub detector: String,
    pub patch_budget: u32,
    pub generator: String,
    /// Insertion-ordered `ocr_engine.weights`.
    pub weights: Vec<(String, String)>,
    pub precision: Option<String>,
    pub ready: ReadyInfo,
}

/// Volumes take a ticket at arrival and feed in ticket order.
#[derive(Default)]
struct Turnstile {
    next_ticket: AtomicU64,
    /// (ticket being served, tickets that gave up before their turn)
    state: Mutex<(u64, BTreeSet<u64>)>,
    turn: Condvar,
}

impl Turnstile {
    fn ticket(&self) -> u64 {
        self.next_ticket.fetch_add(1, Ordering::SeqCst)
    }

    /// Wait for `ticket`'s turn; false when `cancel` fires first.
    fn wait(&self, ticket: u64, cancel: &CancelToken) -> bool {
        let mut state = self.state.lock();
        while state.0 != ticket {
            if cancel.is_cancelled() {
                return false;
            }
            self.turn.wait_for(&mut state, Duration::from_millis(100));
        }
        true
    }

    /// `ticket` is done feeding, or gave up (then its turn is skipped when it comes).
    fn done(&self, ticket: u64) {
        let mut state = self.state.lock();
        if state.0 == ticket {
            state.0 += 1;
            loop {
                let serving = state.0;
                if !state.1.remove(&serving) {
                    break;
                }
                state.0 += 1;
            }
        } else if ticket > state.0 {
            state.1.insert(ticket);
        }
        self.turn.notify_all();
    }
}

/// A loaded session (what `PagePipeline::open` returns).
pub struct EngineRunner {
    info: SessionInfo,
    pipeline: StagePipeline<Work>,
    /// Fixed or live, and why: decided once, when the session opened.
    mode: WidthMode,
    router: Mutex<Option<std::thread::JoinHandle<()>>>,
    feed: Turnstile,
    broken: Mutex<Option<String>>,
    /// How wide a benchmark may make each stage (`plan::width_ceilings`).
    ceilings: BTreeMap<String, u32>,
    // Keeps the models alive as long as the session.
    _engines: Arc<Engines>,
}

/// Whether `device` names a concrete GPU (`gpu:<index>`).
fn is_gpu_device(device: &str) -> bool {
    device
        .strip_prefix("gpu:")
        .is_some_and(|idx| !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit()))
}

/// The one decision between fixed and live widths, taken when a session opens.
///
/// Live only for an ordinary volume session that asked for it
/// ([`SessionPurpose::Volume`]: `ocr.live_tune` on and a library that sends it), whose
/// plan has an unpinned, not device-bound CPU `detect` pool feeding, directly, an
/// `engine` that resolved onto a GPU (`gpu:<index>`, after any fallback), and only
/// when that pool has room to move: from its planned width down to one worker. The
/// planned width is also the most it ever runs. Everything else is
/// [`WidthMode::Fixed`], the trunk's pipeline and reports.
pub fn width_mode(purpose: SessionPurpose, stages: &[StagePlan]) -> WidthMode {
    match purpose {
        SessionPurpose::Benchmark => return WidthMode::Fixed(FixedReason::Benchmark),
        SessionPurpose::VolumeFixed => return WidthMode::Fixed(FixedReason::Off),
        SessionPurpose::Volume => {}
    }
    let detect = stages
        .iter()
        .position(|s| s.key == STAGE_DETECT && s.device == "cpu" && !s.pinned && !s.device_bound);
    let Some(index) = detect.filter(|i| {
        stages
            .get(i + 1)
            .is_some_and(|e| e.key == STAGE_ENGINE && is_gpu_device(&e.device))
    }) else {
        return WidthMode::Fixed(FixedReason::Ineligible);
    };
    let planned = stages[index].workers.max(1);
    if planned <= 1 {
        return WidthMode::Fixed(FixedReason::NoRange);
    }
    WidthMode::Live(LiveSpec {
        stage: index,
        floor: 1,
        planned,
    })
}

/// How a live session reads the clock and judges a page.
fn live_options(clock: Arc<dyn Clock>) -> LiveOptions<Work> {
    LiveOptions {
        clock,
        is_useful: Arc::new(|w: &Work| {
            matches!(w.state, State::Done(_))
                && !w.vol.cancelled.load(Ordering::Relaxed)
                && !w.vol.cancel.is_cancelled()
        }),
        tune: TuneConfig::default(),
    }
}

impl EngineRunner {
    pub fn start(
        info: SessionInfo,
        engines: Arc<Engines>,
        road: Road,
        stages: &[StagePlan],
        source_capacity: u32,
        ceilings: BTreeMap<String, u32>,
        purpose: SessionPurpose,
    ) -> Result<EngineRunner, String> {
        let mode = width_mode(purpose, stages);
        let defs: Vec<StageDef<Work>> = stages
            .iter()
            .map(|s| {
                let e = engines.clone();
                let run: StageFn<Work> = match (road, s.key) {
                    (_, STAGE_DETECT) => Arc::new(move |w| e.detect(w)),
                    (Road::Line, STAGE_LAYOUT) => Arc::new(move |w| e.layout(w)),
                    (Road::Reconciled, STAGE_ENGINE) => Arc::new(move |w| e.engine(w)),
                    (Road::Reconciled, STAGE_POST) => Arc::new(move |w| e.post(w)),
                    (_, other) => {
                        let other = other.to_string();
                        Arc::new(move |mut w: Work| {
                            w.state = State::Failed(format!("no stage {other}"));
                            w
                        })
                    }
                };
                StageDef {
                    key: s.key.to_string(),
                    name: s.name.to_string(),
                    device: s.device.clone(),
                    device_bound: s.device_bound,
                    workers: s.workers,
                    capacity: s.capacity,
                    run,
                }
            })
            .collect();
        // A panicking stage loses its item; the volume's sink then never sees that
        // page, so a panic is turned into nothing here and the sink times the page
        // out (see `run_volume`). Stage functions do not panic in practice.
        let on_panic: Option<PanicFn<Work>> = None;
        let (pipeline, mode) = StagePipeline::start(
            "ocr",
            defs,
            source_capacity,
            on_panic,
            mode,
            live_options(SystemClock::new()),
        )
        .map_err(|e| format!("could not start the pipeline threads: {e}"))?;
        info!(?mode, live = pipeline.is_live(), "stage widths");
        let router = {
            let p = pipeline.clone();
            let spawned = spawn_thread("ocr-sink".into(), move || {
                while let Some(work) = p.take() {
                    work.finish();
                }
            });
            match spawned {
                Ok(router) => router,
                Err(e) => {
                    // The pipeline's workers are stopped and joined before the error.
                    pipeline.shutdown();
                    return Err(format!("could not start the pipeline sink: {e}"));
                }
            }
        };
        // Release any model-loading scratch pages before the first volume starts.
        crate::runtime::trim_heap();
        Ok(EngineRunner {
            info,
            pipeline,
            mode,
            router: Mutex::new(Some(router)),
            feed: Turnstile::default(),
            broken: Mutex::new(None),
            ceilings,
            _engines: engines,
        })
    }

    /// Fixed or live, and why (decided at open).
    pub fn mode(&self) -> WidthMode {
        self.mode
    }

    fn header(&self, meta: &VolumeMeta) -> VolumeHeader {
        let pick = |v: &str| {
            if v.trim().is_empty() {
                meta.stem.clone()
            } else {
                v.to_string()
            }
        };
        let uuid = |v: &Option<String>| {
            v.clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
        };
        let mut engine = OcrEngine::new(
            &self.info.engine,
            Some(&self.info.generator),
            i64::from(self.info.patch_budget),
        );
        engine.detector = self.info.detector.clone();
        engine.weights = self.info.weights.clone();
        engine.precision = self.info.precision.clone();
        // What a reader labels the OCR by: recognizer, then detector, with versions.
        engine.parts = bunko_core::engines::parts(&self.info.engine, &self.info.detector)
            .into_iter()
            .map(|p| (p.role.into(), p.name.into(), p.version.into()))
            .collect();
        VolumeHeader {
            version: MOKURO_FORMAT_VERSION.to_string(),
            title: pick(&meta.title),
            title_uuid: uuid(&meta.title_uuid),
            volume: pick(&meta.volume),
            volume_uuid: uuid(&meta.volume_uuid),
            ocr_engine: Some(engine.to_value()),
        }
    }
}

impl Drop for EngineRunner {
    fn drop(&mut self) {
        self.pipeline.shutdown();
        if let Some(r) = self.router.lock().take() {
            let _ = r.join();
        }
    }
}

/// A page that has not come back for this long is given up as failed (only a stage
/// panic can lose a page; a slow CPU paddle-manga page takes tens of seconds).
const PAGE_LOST_AFTER: Duration = Duration::from_secs(1800);

impl VolumeRunner for EngineRunner {
    fn ready(&self) -> ReadyInfo {
        self.info.ready.clone()
    }

    fn overlap(&self) -> usize {
        2
    }

    fn width_ceilings(&self) -> BTreeMap<String, u32> {
        self.ceilings.clone()
    }

    fn stats(&self) -> Option<PipelineReport> {
        Some(self.pipeline.report())
    }

    fn run_volume(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &CancelToken,
    ) -> Result<VolumeOutcome, RunError> {
        if let Some(e) = self.broken.lock().clone() {
            return Err(RunError::Fatal(e));
        }
        let ticket = self.feed.ticket();
        let started = Instant::now();
        let result = self.run(archive, meta, out, progress, cancel, ticket);
        match &result {
            Ok(o) => info!(
                claim = %meta.claim,
                "wrote {} pages={} failed_pages={} elapsed={:.1}s",
                out.display(),
                o.pages,
                o.failed_pages,
                started.elapsed().as_secs_f64()
            ),
            Err(RunError::Cancelled) => info!(claim = %meta.claim, "volume cancelled"),
            Err(e) => warn!(claim = %meta.claim, "volume failed: {e}"),
        }
        result
    }
}

impl EngineRunner {
    fn run(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &CancelToken,
        ticket: u64,
    ) -> Result<VolumeOutcome, RunError> {
        let opened = ArchivePages::open(archive, Some(&meta.stem));
        let mut archive_pages = match opened {
            Ok(p) => p,
            Err(e) => {
                self.feed.done(ticket);
                return Err(RunError::Volume(e.to_string()));
            }
        };
        let pages: Vec<String> = archive_pages.pages().to_vec();
        if pages.is_empty() {
            self.feed.done(ticket);
            return Err(RunError::Volume(format!(
                "no page images found in {}.cbz",
                meta.stem
            )));
        }
        let total = pages.len();
        progress(PageProgress::Started {
            pages: total as u32,
        });
        let (tx, rx) = std::sync::mpsc::channel::<Finished>();
        let vol = Arc::new(VolumeCtx {
            claim: meta.claim.clone(),
            cancelled: AtomicBool::new(false),
            cancel: cancel.clone(),
            results: Mutex::new(tx),
        });
        let mark: Mutex<Option<PipelineReport>> = Mutex::new(None);
        let fed = AtomicU64::new(0);

        let outcome = std::thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                if !self.feed.wait(ticket, cancel) {
                    if cancel.is_cancelled() {
                        vol.cancelled.store(true, Ordering::SeqCst);
                        self.pipeline.invalidate();
                    }
                    self.feed.done(ticket);
                    return;
                }
                // The volume's window opens when its first page enters.
                *mark.lock() = Some(self.pipeline.report());
                for (index, rel) in pages.iter().enumerate() {
                    if cancel.is_cancelled() || vol.cancelled.load(Ordering::Relaxed) {
                        vol.cancelled.store(true, Ordering::SeqCst);
                        self.pipeline.invalidate();
                        break;
                    }
                    let bytes = archive_pages.read(rel).map_err(|e| e.to_string());
                    let work = Work {
                        vol: vol.clone(),
                        index,
                        rel: rel.clone(),
                        size: None,
                        state: State::Bytes(bytes),
                    };
                    if self.pipeline.put(work).is_err() {
                        break;
                    }
                    fed.fetch_add(1, Ordering::SeqCst);
                }
                self.feed.done(ticket);
            });
            let result = sink(&vol, &rx, &pages, progress, cancel, &fed, &feeder);
            if result.is_err() || cancel.is_cancelled() {
                vol.cancelled.store(true, Ordering::SeqCst);
                self.pipeline.invalidate();
            }
            let _ = feeder.join();
            result
        });
        let (results, failed) = outcome?;
        if results.is_empty() {
            return Err(RunError::Volume("every page failed".into()));
        }
        write_volume_sidecar(out, &self.header(meta), &results)
            .map_err(|e| RunError::Volume(e.to_string()))?;
        // The volume's buffers are gone: give the C heap's free pages back, and this
        // thread's allocator cache.
        crate::runtime::trim_heap();
        bunko_core::mem::release_thread_cache();
        let stats = self.pipeline.report().since(mark.lock().as_ref());
        Ok(VolumeOutcome {
            pages: results.len() as u32,
            failed_pages: failed,
            stats: Some(stats),
        })
    }
}

/// Collect a volume's pages from the pipeline in page order until every page is back
/// (or the volume is cancelled, or the pipeline stopped feeding it).
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn sink(
    vol: &Arc<VolumeCtx>,
    rx: &std::sync::mpsc::Receiver<Finished>,
    pages: &[String],
    progress: &dyn Fn(PageProgress),
    cancel: &CancelToken,
    fed: &AtomicU64,
    feeder: &std::thread::ScopedJoinHandle<'_, ()>,
) -> Result<(Vec<(String, Page)>, u32), RunError> {
    let total = pages.len();
    let mut held: HashMap<usize, Finished> = HashMap::new();
    let mut results: Vec<(String, Page)> = Vec::with_capacity(total);
    let mut failed = 0u32;
    let mut next = 0usize;
    let mut last_seen = Instant::now();
    let mut page_started = Instant::now();
    while next < total {
        if cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(f) => {
                last_seen = Instant::now();
                held.insert(f.index, f);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The feeder stopped early (pipeline closed): nothing more comes.
                let all_fed = fed.load(Ordering::SeqCst) as usize;
                if feeder.is_finished() && all_fed <= next && held.is_empty() {
                    // The feeder also stops on a cancel that came while this waited for
                    // a page: a stop asked for is no broken pipeline.
                    if cancel.is_cancelled() {
                        return Err(RunError::Cancelled);
                    }
                    return Err(RunError::Fatal(
                        "the OCR pipeline stopped before this volume did".into(),
                    ));
                }
                if last_seen.elapsed() <= PAGE_LOST_AFTER || !feeder.is_finished() {
                    continue;
                }
                // Only a panicking stage loses a page: give it up and go on.
                error!(claim = %vol.claim, "page {} never came back", pages[next]);
                last_seen = Instant::now();
                held.entry(next).or_insert_with(|| Finished {
                    index: next,
                    rel: pages[next].clone(),
                    outcome: Err(crate::page::Failure {
                        error: "the page was lost in the pipeline".into(),
                        size: None,
                    }),
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if cancel.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                return Err(RunError::Fatal("the OCR pipeline went away".into()));
            }
        }
        while let Some(f) = held.remove(&next) {
            match f.outcome {
                Ok(page) => {
                    debug!(
                        claim = %vol.claim,
                        "page {}/{} {} blocks={} ({:.2}s)",
                        next + 1,
                        total,
                        f.rel,
                        page.blocks.len(),
                        page_started.elapsed().as_secs_f64()
                    );
                    results.push((f.rel, page));
                }
                Err(failure) => {
                    failed += 1;
                    error!(claim = %vol.claim, "page {}: {}", f.rel, failure.error);
                    if let Some((w, h)) = failure.size {
                        results.push((f.rel, Page::blank(w, h)));
                    }
                }
            }
            page_started = Instant::now();
            next += 1;
            progress(PageProgress::Page {
                done: next as u32,
                total: total as u32,
            });
        }
    }
    Ok((results, failed))
}

/// `ready.stage_device`: the stages that hold a model.
pub fn stage_devices(stages: &[StagePlan]) -> BTreeMap<String, String> {
    stages
        .iter()
        .filter(|s| s.key == STAGE_DETECT || s.key == STAGE_ENGINE)
        .map(|s| (s.key.to_string(), s.device.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::LivePipeline;
    use crate::plan::{Host, plan as make_plan};
    use crate::stages::Pipeline;
    #[cfg(target_os = "linux")]
    use crate::testkit::spawns;
    use crate::testkit::{FakeClock, Gate, OpenOnDrop, within};
    use bunko_proto::PoolsSpec;

    fn host(budget: u32) -> Host {
        Host {
            budget,
            physical_cores: 8,
            jobs: 1,
            fast_gpu: false,
        }
    }

    /// The mode a plan gets (the host only shaped the plan).
    fn mode_of(purpose: SessionPurpose, stages: &[StagePlan], _h: &Host) -> WidthMode {
        width_mode(purpose, stages)
    }

    /// A plan of each kind, with the reason it must stay fixed (`None`: live).
    fn plans() -> Vec<(
        &'static str,
        SessionPurpose,
        Vec<StagePlan>,
        Option<FixedReason>,
    )> {
        let none = PoolsSpec::default();
        let h = host(6);
        let gpu = || make_plan("hayai-nova", Road::Reconciled, "gpu:0", "cpu", &none, &h);
        let mut pinned = PoolsSpec::default();
        pinned.stage_workers.insert(STAGE_DETECT.into(), 2);
        let mut bogus = gpu();
        bogus[1].device = "gpu:".into();
        use FixedReason::{Ineligible, Off};
        use SessionPurpose::{Volume, VolumeFixed};
        vec![
            ("eligible", Volume, gpu(), None),
            (
                "benchmark",
                SessionPurpose::Benchmark,
                gpu(),
                Some(FixedReason::Benchmark),
            ),
            (
                "setting off or older library",
                VolumeFixed,
                gpu(),
                Some(Off),
            ),
            (
                "CPU device-bound engine",
                Volume,
                make_plan("hayai-nova", Road::Reconciled, "cpu", "cpu", &none, &h),
                Some(Ineligible),
            ),
            (
                "CPU pooled engine",
                Volume,
                make_plan("nar-small", Road::Reconciled, "cpu", "cpu", &none, &h),
                Some(Ineligible),
            ),
            (
                "line road",
                Volume,
                make_plan("ppocr-manga", Road::Line, "cpu", "cpu", &none, &h),
                Some(Ineligible),
            ),
            (
                "GPU block detector beside a GPU engine",
                Volume,
                make_plan("nar-small", Road::Reconciled, "gpu:0", "gpu:0", &none, &h),
                Some(Ineligible),
            ),
            (
                "GPU block detector beside a CPU engine",
                Volume,
                make_plan("nar-small", Road::Reconciled, "cpu", "gpu:0", &none, &h),
                Some(Ineligible),
            ),
            (
                "pinned detect width",
                Volume,
                make_plan("hayai-nova", Road::Reconciled, "gpu:0", "cpu", &pinned, &h),
                Some(Ineligible),
            ),
            ("not a GPU index", Volume, bogus, Some(Ineligible)),
        ]
    }

    /// Only an unpinned CPU detect pool feeding a GPU engine, in an ordinary session
    /// that asked for it, is live; and only when it has room to move: its range is
    /// one worker up to the planned width, so a one-worker plan (a small or busy host)
    /// stays fixed (N1).
    #[test]
    fn only_a_gpu_pipeline_tunes_its_detect_pool() {
        let h = host(6);
        for (name, purpose, stages, fixed) in plans() {
            let mode = mode_of(purpose, &stages, &h);
            match fixed {
                Some(reason) => assert_eq!(mode, WidthMode::Fixed(reason), "{name}"),
                None => assert!(matches!(mode, WidthMode::Live(_)), "{name}: {mode:?}"),
            }
        }
        let gpu = make_plan(
            "hayai-nova",
            Road::Reconciled,
            "gpu:0",
            "cpu",
            &PoolsSpec::default(),
            &h,
        );
        let WidthMode::Live(spec) = mode_of(SessionPurpose::Volume, &gpu, &h) else {
            panic!()
        };
        assert_eq!((spec.stage, spec.floor), (0, 1));
        assert_eq!(spec.planned, gpu[0].workers);
        assert!(spec.planned > 1);
        let small = make_plan(
            "hayai-nova",
            Road::Reconciled,
            "gpu:0",
            "cpu",
            &PoolsSpec::default(),
            &host(1),
        );
        assert_eq!(small[0].workers, 1);
        assert_eq!(
            mode_of(SessionPurpose::Volume, &small, &host(1)),
            WidthMode::Fixed(FixedReason::NoRange)
        );
    }

    /// The stage functions of a test pipeline over `stages`: detect held at `gate`,
    /// the rest pass through.
    fn gated_defs(stages: &[StagePlan], gate: &Gate) -> Vec<StageDef<u64>> {
        stages
            .iter()
            .map(|s| StageDef {
                key: s.key.into(),
                name: s.name.into(),
                device: s.device.clone(),
                device_bound: s.device_bound,
                workers: s.workers,
                capacity: s.capacity,
                run: if s.key == STAGE_DETECT {
                    gate.stage()
                } else {
                    Arc::new(|x| x)
                },
            })
            .collect()
    }

    /// Idle 2 s, then 3 s into a 5 s page, then done; reports mid-page and after.
    /// The taker is waiting before the page is released, so every wait is the same
    /// in every run.
    fn timeline(
        clock: &FakeClock,
        gate: &Gate,
        p: &StagePipeline<u64>,
    ) -> (PipelineReport, PipelineReport) {
        within(|| p.all_waiting());
        clock.secs(2.0);
        p.put(7).unwrap();
        gate.wait_entered(1);
        clock.secs(3.0);
        let mid = p.report();
        clock.secs(2.0);
        std::thread::scope(|sc| {
            let taker = sc.spawn(|| p.take());
            within(|| p.takers_waiting() == 1);
            gate.release(1);
            assert_eq!(taker.join().unwrap(), Some(7));
        });
        (mid, p.report())
    }

    /// Property 1, the routing half: for every reason a session stays fixed, the
    /// pipeline it opens is the fixed-width one, and its reports are that
    /// pipeline's, field for field and on the wire, with the trunk's
    /// commit-on-completion figures and no `worker_seconds` (N1). That this pipeline
    /// reports what the trunk's own file reports is `trunk_equivalence`.
    #[test]
    fn a_fixed_session_opens_the_fixed_pipeline_and_reports_as_it_does() {
        let mut fixed_cases: Vec<(String, Vec<StagePlan>, WidthMode)> = plans()
            .into_iter()
            .filter(|c| c.3.is_some())
            .map(|(name, purpose, stages, _)| {
                let mode = mode_of(purpose, &stages, &host(6));
                (name.to_string(), stages, mode)
            })
            .collect();
        let small = make_plan(
            "hayai-nova",
            Road::Reconciled,
            "gpu:0",
            "cpu",
            &PoolsSpec::default(),
            &host(1),
        );
        let mode = mode_of(SessionPurpose::Volume, &small, &host(1));
        fixed_cases.push(("one-worker plan".into(), small, mode));
        for (name, stages, mode) in fixed_cases {
            assert!(matches!(mode, WidthMode::Fixed(_)), "{name}");
            let one: Vec<StagePlan> = stages
                .iter()
                .map(|s| StagePlan {
                    workers: 1,
                    ..s.clone()
                })
                .collect();
            let run = |trunk: bool| {
                let clock = FakeClock::new();
                let gate = Gate::new();
                let _open = OpenOnDrop(gate.clone());
                let defs = gated_defs(&one, &gate);
                let c: Arc<dyn Clock> = clock.clone();
                let p = if trunk {
                    StagePipeline::Fixed(Pipeline::start_with_clock("t", defs, 2, None, c).unwrap())
                } else {
                    let opts = LiveOptions {
                        clock: c,
                        is_useful: Arc::new(|_: &u64| true),
                        tune: TuneConfig::default(),
                    };
                    let (p, running) =
                        StagePipeline::start("t", defs, 2, None, mode, opts).unwrap();
                    assert_eq!(running, mode, "{name}");
                    p
                };
                assert!(!p.is_live(), "{name}");
                let out = timeline(&clock, &gate, &p);
                p.shutdown();
                out
            };
            let (mid, end) = run(false);
            let (trunk_mid, trunk_end) = run(true);
            assert_eq!(mid, trunk_mid, "{name}");
            assert_eq!(end, trunk_end, "{name}");
            assert_eq!(mid.to_value(), trunk_mid.to_value(), "{name}");
            assert_eq!(end.since(Some(&mid)), trunk_end.since(Some(&trunk_mid)));
            // The trunk's figures: nothing committed mid-page; then 2 s starved, 5 s
            // busy; no `worker_seconds` anywhere.
            let d = &mid.stages[0];
            assert_eq!(
                (d.busy_seconds, d.starved_seconds, d.utilisation),
                (0.0, 0.0, 0.0)
            );
            let d = &end.stages[0];
            assert_eq!((d.busy_seconds, d.starved_seconds, d.items), (5.0, 2.0, 1));
            assert_eq!(d.utilisation, 5.0 / 7.0);
            assert!(end.stages.iter().all(|s| s.worker_seconds.is_none()));
            let wire = end.to_value().to_string();
            assert!(!wire.contains("worker_seconds"), "{wire}");
        }
    }

    /// R5: a session whose sink thread cannot start stops and joins the pipeline it
    /// had started before the error comes back. A live start that cannot start its
    /// threads runs the fixed pipeline, and the session reports the mode that runs
    /// (`StartFailed`), not the one it asked for.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_start_leaves_no_thread_and_reports_the_mode_that_runs() {
        let plan = make_plan(
            "hayai-nova",
            Road::Reconciled,
            "gpu:0",
            "cpu",
            &PoolsSpec::default(),
            &host(6),
        );
        let stages = plan.clone();
        let engines = || {
            Arc::new(Engines {
                reader: None,
                blocks: None,
                recognizer: None,
            })
        };
        let open = move |purpose| {
            EngineRunner::start(
                session_info(),
                engines(),
                Road::Reconciled,
                &stages,
                2,
                BTreeMap::new(),
                purpose,
            )
        };
        let workers: usize = plan.iter().map(|s| s.workers.max(1) as usize).sum();
        // The sink is the thread started after every worker.
        let threads = Arc::new(spawns::Threads::default());
        let (t, o) = (threads.clone(), open.clone());
        let r = spawns::joins("r5-sink", &threads, workers, move || {
            spawns::track_into(t, Some(workers), || {
                o(SessionPurpose::VolumeFixed).map(|_| ())
            })
        });
        assert!(r.is_err());
        assert_eq!(threads.started(), workers);
        assert_eq!(threads.running(), 0, "the pipeline was joined");

        assert!(matches!(
            width_mode(SessionPurpose::Volume, &plan),
            WidthMode::Live(_)
        ));
        let (r, threads) = spawns::track(Some(0), || open(SessionPurpose::Volume));
        let runner = r.unwrap();
        assert_eq!(runner.mode(), WidthMode::Fixed(FixedReason::StartFailed));
        assert!(!runner.pipeline.is_live());
        assert_eq!(threads.running(), workers + 1);
        spawns::joins("r5-rdrop", &threads, workers + 1, move || drop(runner));
    }

    #[test]
    fn turnstile_serves_in_ticket_order_and_skips_quitters() {
        let t = Turnstile::default();
        let cancel = CancelToken::new();
        let (a, b, c) = (t.ticket(), t.ticket(), t.ticket());
        // b gives up before its turn; a finishes; c goes next.
        t.done(b);
        assert!(t.wait(a, &cancel));
        t.done(a);
        assert!(t.wait(c, &cancel));
        t.done(c);
        let d = t.ticket();
        assert!(t.wait(d, &cancel));
        let e = t.ticket();
        cancel.cancel();
        assert!(!t.wait(e, &cancel));
    }

    /// The volume's pages as `sink` sees them when the volume is stopped while it waits
    /// for a page: the feeder sees the cancel and ends without feeding the rest.
    fn stopped_while_waiting(cancel_it: bool) -> Result<(Vec<(String, Page)>, u32), RunError> {
        let (tx, rx) = std::sync::mpsc::channel::<Finished>();
        let cancel = CancelToken::new();
        let vol = Arc::new(VolumeCtx {
            claim: "c1".into(),
            cancelled: AtomicBool::new(false),
            cancel: cancel.clone(),
            results: Mutex::new(tx),
        });
        let pages = vec!["001.png".to_string(), "002.png".to_string()];
        let fed = AtomicU64::new(0);
        std::thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                // Past the sink's own check of the token: it waits for a page now.
                std::thread::sleep(Duration::from_millis(20));
                if cancel_it {
                    cancel.cancel();
                }
            });
            sink(&vol, &rx, &pages, &|_| {}, &cancel, &fed, &feeder)
        })
    }

    /// A volume stopped on purpose (the session abandoned: OCR on this machine turned
    /// off, the server stopping) is cancelled, not a pipeline failure. Each such stop
    /// logged WARN "volume failed: the OCR pipeline stopped before this volume did" and
    /// the processor ERROR "the pipeline failed". A feeder that stops with no cancel
    /// asked for is still a failure.
    #[test]
    fn a_volume_stopped_on_purpose_is_cancelled_not_failed() {
        assert!(
            matches!(stopped_while_waiting(true), Err(RunError::Cancelled)),
            "{:?}",
            stopped_while_waiting(true).err()
        );
        match stopped_while_waiting(false) {
            Err(RunError::Fatal(e)) => {
                assert_eq!(e, "the OCR pipeline stopped before this volume did");
            }
            other => panic!("{:?}", other.err()),
        }
    }

    // --- volumes through the production sink ------------------------------------

    fn write_cbz(path: &Path, count: usize) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..count {
            zip.start_file(format!("{i:04}.png"), opts).unwrap();
            zip.write_all(format!("page-{i}").as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn session_info() -> SessionInfo {
        SessionInfo {
            engine: "hayai-nova".into(),
            detector: "ppocr-manga".into(),
            patch_budget: 512,
            generator: "mokuro-bunko test".into(),
            weights: vec![("model".into(), "test-v1".into())],
            precision: Some("fp16".into()),
            ready: ReadyInfo::default(),
        }
    }

    fn page_of(w: &Work) -> Page {
        Page {
            version: MOKURO_FORMAT_VERSION.to_string(),
            img_width: 800,
            img_height: 1200,
            blocks: vec![bunko_layout::layout::Block {
                bbox: [10, 20, 100, 200],
                vertical: true,
                font_size: 24,
                lines: vec![format!("{}:{}:{}", w.vol.claim, w.index, w.rel)],
                lines_coords: vec![[[10, 20], [100, 20], [100, 200], [10, 200]]],
            }],
        }
    }

    /// What every run of a volume must agree on.
    #[derive(Debug, PartialEq)]
    struct VolumeOut {
        sidecar: Vec<u8>,
        pages: u32,
        failed: u32,
        progress: Vec<PageProgress>,
    }

    fn meta(claim: &str, n: u8) -> VolumeMeta {
        VolumeMeta {
            claim: claim.into(),
            title: "Series".into(),
            volume: format!("Vol {n}"),
            title_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
            volume_uuid: Some(format!("00000000-0000-4000-8000-00000000001{n}")),
            stem: format!("vol_{n}"),
            sidecar_name: format!("Vol {n}.mokuro"),
        }
    }

    /// The page stage of these tests: page 3 of A fails with a known size (a blank
    /// page), page 4 of B fails without one (omitted); the rest are done. `hold` is
    /// the gate page A0 waits at.
    fn page_stage(hold: Option<Gate>) -> StageFn<Work> {
        Arc::new(move |mut w: Work| {
            if let Some(g) = &hold
                && w.vol.claim == "a"
                && w.index == 0
            {
                g.pass();
            }
            match (w.vol.claim.as_str(), w.index) {
                ("a", 3) => {
                    w.size = Some((640, 480));
                    w.state = State::Failed("decode error".into());
                }
                ("b", 4) => {
                    w.size = None;
                    w.state = State::Failed("unreadable".into());
                }
                _ => w.state = State::Done(page_of(&w)),
            }
            w
        })
    }

    fn runner_with(
        pipeline: StagePipeline<Work>,
        mode: WidthMode,
        router: std::thread::JoinHandle<()>,
    ) -> Arc<EngineRunner> {
        Arc::new(EngineRunner {
            info: session_info(),
            pipeline,
            mode,
            router: Mutex::new(Some(router)),
            feed: Turnstile::default(),
            broken: Mutex::new(None),
            ceilings: BTreeMap::new(),
            _engines: Arc::new(Engines {
                reader: None,
                blocks: None,
                recognizer: None,
            }),
        })
    }

    fn defs(detect: StageFn<Work>, workers: u32) -> Vec<StageDef<Work>> {
        vec![
            StageDef {
                key: STAGE_DETECT.into(),
                name: "detect".into(),
                device: "cpu".into(),
                device_bound: false,
                workers,
                capacity: 3,
                run: detect,
            },
            StageDef {
                key: STAGE_ENGINE.into(),
                name: "engine".into(),
                device: "gpu:0".into(),
                device_bound: true,
                workers: 1,
                capacity: 3,
                run: Arc::new(|w| w),
            },
        ]
    }

    fn run_volume_on(
        runner: &Arc<EngineRunner>,
        dir: &Path,
        claim: &'static str,
        n: u8,
    ) -> std::thread::JoinHandle<VolumeOut> {
        let runner = runner.clone();
        let (cbz, out) = (
            dir.join(format!("{claim}.cbz")),
            dir.join(format!("{claim}-{n}.mokuro")),
        );
        std::thread::spawn(move || {
            let progress = Mutex::new(Vec::new());
            let done = runner
                .run_volume(
                    &cbz,
                    &meta(claim, n),
                    &out,
                    &|p| progress.lock().push(p),
                    &CancelToken::new(),
                )
                .unwrap();
            VolumeOut {
                sidecar: std::fs::read(&out).unwrap(),
                pages: done.pages,
                failed: done.failed_pages,
                progress: progress.into_inner(),
            }
        })
    }

    /// Property 5 (I7): two overlapping volumes through the production sink, with
    /// pages finishing out of order and the width changing while both are in flight,
    /// give byte-identical sidecars, the same counts and the same progress events as
    /// a fixed one-worker run. The router acknowledges A1 and a page of B while A0 is
    /// still held, so the inversion and the overlap are asserted, not hoped for.
    #[test]
    fn overlapping_volumes_under_live_widths_match_a_fixed_run() {
        let dir = tempfile::tempdir().unwrap();
        write_cbz(&dir.path().join("a.cbz"), 6);
        write_cbz(&dir.path().join("b.cbz"), 6);

        // The fixed reference: one detect worker, nothing held, one volume at a time.
        let reference = {
            let p = StagePipeline::Fixed(
                Pipeline::start("ref", defs(page_stage(None), 1), 2, None).unwrap(),
            );
            let r = p.clone();
            let router = std::thread::spawn(move || {
                while let Some(w) = r.take() {
                    w.finish();
                }
            });
            let runner = runner_with(p, WidthMode::Fixed(FixedReason::Off), router);
            let a = run_volume_on(&runner, dir.path(), "a", 1).join().unwrap();
            let b = run_volume_on(&runner, dir.path(), "b", 2).join().unwrap();
            (a, b)
        };

        let hold = Gate::new();
        let _open = OpenOnDrop(hold.clone());
        let clock = FakeClock::new();
        // Live at three detect workers, narrowed to one while both volumes are in
        // flight.
        let spec = LiveSpec {
            stage: 0,
            floor: 1,
            planned: 3,
        };
        let live = LivePipeline::start(
            "live",
            &defs(page_stage(Some(hold.clone())), 1),
            2,
            None,
            spec,
            live_options(clock.clone()),
        )
        .unwrap();
        assert_eq!(live.width(), 3);
        let order: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
        let router = {
            let (p, order, hold) = (live.clone(), order.clone(), hold.clone());
            std::thread::spawn(move || {
                let mut released = false;
                while let Some(w) = p.take() {
                    let mut seen = order.lock();
                    seen.push((w.vol.claim.clone(), w.index));
                    let a1 = seen.iter().any(|(c, i)| c == "a" && *i == 1);
                    let b = seen.iter().any(|(c, _)| c == "b");
                    drop(seen);
                    if !released && a1 && b {
                        released = true;
                        p.with_tuner(|t, _| ((), t.force_width(1)));
                        hold.release(1);
                    }
                    w.finish();
                }
            })
        };
        let runner = runner_with(
            StagePipeline::Live(live.clone()),
            WidthMode::Live(spec),
            router,
        );
        let a = run_volume_on(&runner, dir.path(), "a", 1);
        hold.wait_entered(1); // A holds the first ticket and is in flight
        let b = run_volume_on(&runner, dir.path(), "b", 2);
        let (a, b) = (a.join().unwrap(), b.join().unwrap());

        let seen = order.lock().clone();
        let at = |c: &str, i: usize| seen.iter().position(|(x, j)| x == c && *j == i).unwrap();
        assert!(at("a", 1) < at("a", 0), "A1 came out before A0: {seen:?}");
        assert!(
            seen[..at("a", 0)].iter().any(|(c, _)| c == "b"),
            "B was in flight before A finished: {seen:?}"
        );
        assert_eq!(live.width(), 1, "the width changed under both volumes");
        assert_eq!((a.pages, a.failed, b.pages, b.failed), (6, 1, 5, 1));
        assert_eq!(a, reference.0, "volume A");
        assert_eq!(b, reference.1, "volume B");
    }

    /// A volume cancelled while none of its pages has come out, with the next volume
    /// in flight, reverts a probe at once: the revert is seen before any page of the
    /// cancelled volume reaches the router (I5). The probe narrows; the revert
    /// returns to the plan.
    #[test]
    fn a_cancelled_volume_reverts_a_probe_before_any_of_its_pages_return() {
        let dir = tempfile::tempdir().unwrap();
        write_cbz(&dir.path().join("a.cbz"), 2);
        write_cbz(&dir.path().join("b.cbz"), 3);
        let hold_a = Gate::new();
        let _open = OpenOnDrop(hold_a.clone());
        let h = hold_a.clone();
        let detect: StageFn<Work> = Arc::new(move |mut w: Work| {
            if w.vol.claim == "a" {
                h.pass();
            }
            w.state = State::Done(page_of(&w));
            w
        });
        let clock = FakeClock::new();
        let spec = LiveSpec {
            stage: 0,
            floor: 1,
            planned: 3,
        };
        let live = LivePipeline::start(
            "cx",
            &defs(detect, 3),
            4,
            None,
            spec,
            live_options(clock.clone()),
        )
        .unwrap();
        let out_a = Arc::new(AtomicU64::new(0));
        let router = {
            let (p, out_a) = (live.clone(), out_a.clone());
            std::thread::spawn(move || {
                while let Some(w) = p.take() {
                    if w.vol.claim == "a" {
                        out_a.fetch_add(1, Ordering::SeqCst);
                    }
                    w.finish();
                }
            })
        };
        let runner = runner_with(
            StagePipeline::Live(live.clone()),
            WidthMode::Live(spec),
            router,
        );
        let cancel = CancelToken::new();
        let a = {
            let (runner, cancel) = (runner.clone(), cancel.clone());
            let (cbz, out) = (dir.path().join("a.cbz"), dir.path().join("a.mokuro"));
            std::thread::spawn(move || {
                runner.run_volume(&cbz, &meta("a", 1), &out, &|_| {}, &cancel)
            })
        };
        hold_a.wait_entered(2); // all of A is held in detect; one worker is free
        let b = run_volume_on(&runner, dir.path(), "b", 2);
        let b = b.join().unwrap(); // B passed A while A was held
        assert_eq!(b.pages, 3);
        live.with_tuner(|t, now| ((), t.force_probe(now, crate::live::Dir::Down, 1.0)));
        assert_eq!(live.width(), 2);
        cancel.cancel();
        within(|| live.width() == 3);
        assert_eq!(out_a.load(Ordering::SeqCst), 0, "no page of A had come out");
        hold_a.open();
        assert!(matches!(a.join().unwrap(), Err(RunError::Cancelled)));
    }

    /// R3 with the production judgement of a page: a page of volume A has left the
    /// last queue and the router is held before the tuner hears of it; A's own
    /// cancel token is cancelled. The tuner judges the page as it counts it, so it
    /// sees a cancelled page (a `Failed` step), whatever A's sink does meanwhile,
    /// and the probe is not confirmed.
    #[test]
    fn the_production_judgement_reads_the_volume_token_at_the_output() {
        use crate::live::{Step, Why};
        let dir = tempfile::tempdir().unwrap();
        write_cbz(&dir.path().join("a.cbz"), 1);
        let clock = FakeClock::new();
        let spec = LiveSpec {
            stage: 0,
            floor: 1,
            planned: 3,
        };
        let detect: StageFn<Work> = Arc::new(|mut w: Work| {
            w.state = State::Done(page_of(&w));
            w
        });
        let live = LivePipeline::start(
            "pj",
            &defs(detect, 3),
            4,
            None,
            spec,
            live_options(clock.clone()),
        )
        .unwrap();
        live.with_tuner(|t, now| ((), t.force_probe(now, crate::live::Dir::Down, 1.0)));
        let out = Gate::new();
        let _open = OpenOnDrop(out.clone());
        let g = out.clone();
        *live.at_output.lock() = Some(Arc::new(move || g.pass()));
        let router = {
            let p = live.clone();
            std::thread::spawn(move || {
                while let Some(w) = p.take() {
                    w.finish();
                }
            })
        };
        let runner = runner_with(
            StagePipeline::Live(live.clone()),
            WidthMode::Live(spec),
            router,
        );
        let cancel = CancelToken::new();
        let a = {
            let (runner, cancel) = (runner.clone(), cancel.clone());
            let (cbz, out) = (dir.path().join("a.cbz"), dir.path().join("a.mokuro"));
            std::thread::spawn(move || {
                runner.run_volume(&cbz, &meta("a", 1), &out, &|_| {}, &cancel)
            })
        };
        out.wait_entered(1); // A's page is out of the pipeline; the tuner has not heard
        cancel.cancel();
        out.open();
        let _ = a.join().unwrap();
        let steps = live.with_tuner(|t, _| (t.steps.clone(), None));
        assert!(
            steps.iter().any(|s| matches!(
                s,
                Step::Reverted {
                    why: Why::Failed,
                    ..
                } | Step::Discarded(Why::Failed)
            )),
            "{steps:?}"
        );
        assert!(!steps.iter().any(|s| matches!(s, Step::Confirmed { .. })));
        assert_eq!(live.width(), 3);
        *live.at_output.lock() = None;
    }
}
