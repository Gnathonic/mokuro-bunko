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

use crate::page::{Engines, Finished, State, VolumeCtx, Work};
use crate::plan::{Road, STAGE_DETECT, STAGE_ENGINE, STAGE_LAYOUT, STAGE_POST, StagePlan};
use crate::stages::{
    PanicFn, Pipeline, PipelineOptions, StageDef, StageFn, SystemClock, host_resource_snapshot,
};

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
    pipeline: Arc<Pipeline<Work>>,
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

/// The stages whose width the pipeline may tune live: only an unpinned CPU `detect`
/// pool feeding a downstream `engine` stage that actually resolved onto a GPU
/// (`gpu:<index>` after any fallback), and only when `live_tuning` is enabled (never
/// during a benchmark). An all-CPU pipeline (including a device-bound CPU engine) or a
/// GPU block detector (`detect` on `gpu:<n>`, even though `device_bound` is false) is
/// never live-tuned.
fn auto_tuned(stages: &[StagePlan], live_tuning: bool) -> Vec<&'static str> {
    if !live_tuning {
        return Vec::new();
    }
    let has_gpu_engine = stages
        .iter()
        .any(|s| s.key == STAGE_ENGINE && is_gpu_device(&s.device));
    if !has_gpu_engine {
        return Vec::new();
    }
    stages
        .iter()
        .filter(|s| s.key == STAGE_DETECT && s.device == "cpu" && !s.pinned && !s.device_bound)
        .map(|s| s.key)
        .collect()
}

impl EngineRunner {
    pub fn start(
        info: SessionInfo,
        engines: Arc<Engines>,
        road: Road,
        stages: &[StagePlan],
        source_capacity: u32,
        ceilings: BTreeMap<String, u32>,
        live_tuning: bool,
    ) -> Result<EngineRunner, String> {
        let tuned = auto_tuned(stages, live_tuning);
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
                let auto_tune = tuned.contains(&s.key);
                let ceiling = if auto_tune {
                    ceilings
                        .get(s.key)
                        .copied()
                        .unwrap_or(s.workers)
                        .max(s.workers)
                } else {
                    s.workers
                };
                StageDef {
                    key: s.key.to_string(),
                    name: s.name.to_string(),
                    device: s.device.clone(),
                    device_bound: s.device_bound,
                    workers: s.workers,
                    ceiling,
                    auto_tune,
                    capacity: s.capacity,
                    run,
                }
            })
            .collect();
        // A panicking stage loses its item; the volume's sink then never sees that
        // page, so a panic is turned into nothing here and the sink times the page
        // out (see `run_volume`). Stage functions do not panic in practice.
        let on_panic: Option<PanicFn<Work>> = None;
        let clock = SystemClock::new();
        let probe_clock = clock.clone();
        let options = PipelineOptions {
            clock,
            is_useful: Some(Arc::new(|w: &Work| {
                matches!(w.state, State::Done(_))
                    && !w.vol.cancelled.load(Ordering::Relaxed)
                    && !w.vol.cancel.is_cancelled()
            })),
            resource_probe: Some(Arc::new(move || {
                host_resource_snapshot(probe_clock.as_ref())
            })),
            ..PipelineOptions::default()
        };
        let pipeline =
            Pipeline::start_with_options("ocr", defs, source_capacity, on_panic, options)
                .map_err(|e| format!("could not start the pipeline threads: {e}"))?;
        let router = {
            let p = pipeline.clone();
            std::thread::Builder::new()
                .name("ocr-sink".into())
                .spawn(move || {
                    while let Some(work) = p.take() {
                        work.finish();
                    }
                })
                .map_err(|e| format!("could not start the pipeline sink: {e}"))?
        };
        // Release any model-loading scratch pages before the first volume starts.
        crate::runtime::trim_heap();
        Ok(EngineRunner {
            info,
            pipeline,
            router: Mutex::new(Some(router)),
            feed: Turnstile::default(),
            broken: Mutex::new(None),
            ceilings,
            _engines: engines,
        })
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
                        self.pipeline.invalidate_probe();
                    }
                    self.feed.done(ticket);
                    return;
                }
                // The volume's window opens when its first page enters.
                *mark.lock() = Some(self.pipeline.report());
                for (index, rel) in pages.iter().enumerate() {
                    if cancel.is_cancelled() || vol.cancelled.load(Ordering::Relaxed) {
                        vol.cancelled.store(true, Ordering::SeqCst);
                        self.pipeline.invalidate_probe();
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
                self.pipeline.invalidate_probe();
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
    use crate::plan::{Host, plan as make_plan};
    use bunko_proto::PoolsSpec;

    fn stage(key: &'static str, device: &str, device_bound: bool, pinned: bool) -> StagePlan {
        StagePlan {
            key,
            name: key,
            device: device.into(),
            device_bound,
            workers: 1,
            capacity: 1,
            seconds: 0.1,
            pinned,
        }
    }

    #[test]
    fn only_a_gpu_pipeline_tunes_its_detect_pool() {
        let host = Host {
            budget: 6,
            physical_cores: 8,
            jobs: 1,
            fast_gpu: false,
        };
        let none = PoolsSpec::default();

        // CPU device-bound singleton (hayai-nova on CPU / after GPU fallback): never tuned.
        let cpu_bound = make_plan("hayai-nova", Road::Reconciled, "cpu", "cpu", &none, &host);
        assert!(auto_tuned(&cpu_bound, true).is_empty());

        // CPU pooled text-box engine (nar-small on CPU): never tuned.
        let cpu_pool = make_plan("nar-small", Road::Reconciled, "cpu", "cpu", &none, &host);
        assert!(auto_tuned(&cpu_pool, true).is_empty());

        // Line road (ppocr-manga): no GPU engine, never tuned.
        let line = make_plan("ppocr-manga", Road::Line, "cpu", "cpu", &none, &host);
        assert!(auto_tuned(&line, true).is_empty());

        // Real planned GPU block detector (device_bound == false, device == "gpu:0") beside
        // a GPU engine: MUST NOT be tuned!
        let gpu_detect = make_plan(
            "nar-small",
            Road::Reconciled,
            "gpu:0",
            "gpu:0",
            &none,
            &host,
        );
        assert!(!gpu_detect[0].device_bound);
        assert_eq!(gpu_detect[0].device, "gpu:0");
        assert!(auto_tuned(&gpu_detect, true).is_empty());

        // Real planned GPU block detector beside a CPU engine: MUST NOT be tuned!
        let gpu_detect_cpu_eng =
            make_plan("nar-small", Road::Reconciled, "cpu", "gpu:0", &none, &host);
        assert!(auto_tuned(&gpu_detect_cpu_eng, true).is_empty());

        // Eligible GPU pipeline: unpinned CPU detect feeding GPU engine -> tuned for volumes,
        // frozen for benchmarks (`live_tuning = false`).
        let gpu = make_plan("hayai-nova", Road::Reconciled, "gpu:0", "cpu", &none, &host);
        assert_eq!(auto_tuned(&gpu, true), vec![STAGE_DETECT]);
        assert!(auto_tuned(&gpu, false).is_empty());

        // Pinned detect width (local or saved remote/profile width): never tuned.
        let mut pinned_pools = PoolsSpec::default();
        pinned_pools.stage_workers.insert(STAGE_DETECT.into(), 2);
        let pinned = make_plan(
            "hayai-nova",
            Road::Reconciled,
            "gpu:0",
            "cpu",
            &pinned_pools,
            &host,
        );
        assert!(pinned[0].pinned);
        assert!(auto_tuned(&pinned, true).is_empty());

        // Non-numeric / bogus GPU device label is not admitted as a GPU engine.
        let bogus = [
            stage(STAGE_DETECT, "cpu", false, false),
            stage(STAGE_ENGINE, "gpu:", true, false),
        ];
        assert!(auto_tuned(&bogus, true).is_empty());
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

    fn write_test_cbz(path: &Path, count: usize) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..count {
            zip.start_file(format!("{i:04}.png"), opts).unwrap();
            // Distinct payload per page so stage functions can inspect page identity.
            zip.write_all(format!("page-{i}").as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn test_session_info() -> SessionInfo {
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

    fn test_page(claim: &str, index: usize, rel: &str) -> Page {
        Page {
            version: MOKURO_FORMAT_VERSION.to_string(),
            img_width: 800,
            img_height: 1200,
            blocks: vec![bunko_layout::layout::Block {
                bbox: [10, 20, 100, 200],
                vertical: true,
                font_size: 24,
                lines: vec![format!("{claim}:{index}:{rel}")],
                lines_coords: vec![[[10, 20], [100, 20], [100, 200], [10, 200]]],
            }],
        }
    }

    /// I7: Two overlapping volumes running through the real `EngineRunner` (Turnstile,
    /// `Pipeline<Work>`, `ocr-sink` router, per-volume `sink`, `write_volume_sidecar`)
    /// with fixed UUIDs, a delayed early page forcing out-of-order completion, identifiable
    /// failures (with and without header size), and forced successful live resizes
    /// (`1 -> 3 -> 1 -> 2`) must produce byte-identical sidecars, identical page/failure
    /// counts, and identical unsorted `PageProgress` sequences to a fixed-width run.
    #[test]
    fn i7_overlapping_volumes_under_live_resizing_match_fixed_sidecars_and_progress() {
        let dir = tempfile::tempdir().unwrap();
        let cbz_a = dir.path().join("vol_a.cbz");
        let cbz_b = dir.path().join("vol_b.cbz");
        write_test_cbz(&cbz_a, 12);
        write_test_cbz(&cbz_b, 12);

        struct CaseOut {
            bytes_a: Vec<u8>,
            bytes_b: Vec<u8>,
            counts_a: (u32, u32),
            counts_b: (u32, u32),
            prog_a: Vec<PageProgress>,
            prog_b: Vec<PageProgress>,
        }
        let run_case = |live_resize: bool| -> CaseOut {
            let delay_p0 = Arc::new((Mutex::new(false), Condvar::new()));
            let delay_p0_c = delay_p0.clone();
            let delay_p0_router = delay_p0.clone();
            let p0_entered = Arc::new((Mutex::new(false), Condvar::new()));
            let p0_entered_c = p0_entered.clone();
            let detect_done = Arc::new(AtomicU64::new(0));
            let detect_done_c = detect_done.clone();

            let detect_fn: StageFn<Work> = Arc::new(move |mut w: Work| {
                // In the live-resizing run, hold volume A's page 0 (at width 3) until
                // another worker completes page 1 so detect outputs genuinely finish out
                // of order. Shrinks only begin after page 1 has released page 0.
                if live_resize && w.vol.claim == "claim-a" && w.index == 0 {
                    {
                        let (emu, ecv) = &*p0_entered_c;
                        *emu.lock() = true;
                        ecv.notify_all();
                    }
                    let (mu, cv) = &*delay_p0_c;
                    let mut ready = mu.lock();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !*ready {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for page 1 to overtake page 0"
                        );
                        cv.wait_for(&mut ready, Duration::from_millis(50));
                    }
                }
                if w.index == 3 {
                    // Failure with known image header size -> becomes a blank page in sidecar.
                    w.size = Some((640, 480));
                    w.state = State::Failed("simulated decode error with header".into());
                } else if w.index == 7 {
                    // Failure without image header size -> omitted from sidecar, counted failed.
                    w.size = None;
                    w.state = State::Failed("simulated unreadable header".into());
                } else {
                    w.state = State::Done(test_page(&w.vol.claim, w.index, &w.rel));
                }
                if live_resize && w.vol.claim == "claim-a" && w.index == 1 {
                    let (mu, cv) = &*delay_p0_c;
                    *mu.lock() = true;
                    cv.notify_all();
                }
                detect_done_c.fetch_add(1, Ordering::SeqCst);
                w
            });
            let engine_fn: StageFn<Work> = Arc::new(|w: Work| w);

            let pipeline = Pipeline::start_with_options(
                if live_resize { "i7-live" } else { "i7-fixed" },
                vec![
                    StageDef {
                        key: STAGE_DETECT.into(),
                        name: "detect".into(),
                        device: "cpu".into(),
                        device_bound: false,
                        workers: 1,
                        ceiling: 3,
                        auto_tune: false,
                        capacity: 3,
                        run: detect_fn,
                    },
                    StageDef {
                        key: STAGE_ENGINE.into(),
                        name: "engine".into(),
                        device: "gpu:0".into(),
                        device_bound: true,
                        workers: 1,
                        ceiling: 1,
                        auto_tune: false,
                        capacity: 3,
                        run: engine_fn,
                    },
                ],
                4,
                None,
                PipelineOptions {
                    live_widths: live_resize,
                    ..PipelineOptions::default()
                },
            )
            .unwrap();

            let router_p = pipeline.clone();
            let router = std::thread::Builder::new()
                .name("i7-ocr-sink".into())
                .spawn(move || {
                    let mut seen_after_overtake = 0u64;
                    while let Some(work) = router_p.take() {
                        if live_resize && *delay_p0_router.0.lock() {
                            seen_after_overtake += 1;
                            match seen_after_overtake {
                                2 => assert_eq!(router_p.set_stage_workers(0, 1).unwrap(), 1),
                                8 => assert_eq!(router_p.set_stage_workers(0, 2).unwrap(), 2),
                                _ => {}
                            }
                        }
                        work.finish();
                    }
                })
                .unwrap();

            if live_resize {
                // Widen 1 -> 3 immediately so worker 1 can overtake held page 0 on worker 0!
                assert_eq!(pipeline.set_stage_workers(0, 3).unwrap(), 3);
            }

            let runner = Arc::new(EngineRunner {
                info: test_session_info(),
                pipeline,
                router: Mutex::new(Some(router)),
                feed: Turnstile::default(),
                broken: Mutex::new(None),
                ceilings: BTreeMap::new(),
                _engines: Arc::new(Engines {
                    reader: None,
                    blocks: None,
                    recognizer: None,
                }),
            });
            // Unblock page 0 on unwind BEFORE `runner` drops so `EngineRunner::drop` never hangs.
            struct UnlockOnDrop(Arc<(Mutex<bool>, Condvar)>);
            impl Drop for UnlockOnDrop {
                fn drop(&mut self) {
                    *self.0.0.lock() = true;
                    self.0.1.notify_all();
                }
            }
            let _unlock_p0 = UnlockOnDrop(delay_p0.clone());

            let out_a = dir.path().join(if live_resize {
                "a-live.mokuro"
            } else {
                "a-fixed.mokuro"
            });
            let out_b = dir.path().join(if live_resize {
                "b-live.mokuro"
            } else {
                "b-fixed.mokuro"
            });
            let meta_a = VolumeMeta {
                claim: "claim-a".into(),
                title: "Series".into(),
                volume: "Vol 1".into(),
                title_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
                volume_uuid: Some("00000000-0000-4000-8000-000000000011".into()),
                stem: "vol_a".into(),
                sidecar_name: "Vol 1.mokuro".into(),
            };
            let meta_b = VolumeMeta {
                claim: "claim-b".into(),
                title: "Series".into(),
                volume: "Vol 2".into(),
                title_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
                volume_uuid: Some("00000000-0000-4000-8000-000000000012".into()),
                stem: "vol_b".into(),
                sidecar_name: "Vol 2.mokuro".into(),
            };

            let prog_a: Arc<Mutex<Vec<PageProgress>>> = Arc::new(Mutex::new(Vec::new()));
            let prog_b: Arc<Mutex<Vec<PageProgress>>> = Arc::new(Mutex::new(Vec::new()));
            let (done_tx, done_rx) = std::sync::mpsc::channel();

            let r_a = runner.clone();
            let cbz_a_c = cbz_a.clone();
            let out_a_c = out_a.clone();
            let pa = prog_a.clone();
            let tx_a = done_tx.clone();
            let t_a = std::thread::spawn(move || {
                let cancel = CancelToken::new();
                let res = r_a
                    .run_volume(&cbz_a_c, &meta_a, &out_a_c, &|p| pa.lock().push(p), &cancel)
                    .unwrap();
                let _ = tx_a.send(("a", res.pages, res.failed_pages));
            });

            if live_resize {
                // Wait until Volume A has entered detect before launching Volume B so A
                // always holds ticket 0 while overlapping with B in the pipeline.
                let (emu, ecv) = &*p0_entered;
                let mut entered = emu.lock();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !*entered {
                    assert!(Instant::now() < deadline);
                    ecv.wait_for(&mut entered, Duration::from_millis(50));
                }
            }

            let r_b = runner.clone();
            let cbz_b_c = cbz_b.clone();
            let out_b_c = out_b.clone();
            let pb = prog_b.clone();
            let tx_b = done_tx;
            let t_b = std::thread::spawn(move || {
                let cancel = CancelToken::new();
                let res = r_b
                    .run_volume(&cbz_b_c, &meta_b, &out_b_c, &|p| pb.lock().push(p), &cancel)
                    .unwrap();
                let _ = tx_b.send(("b", res.pages, res.failed_pages));
            });

            let mut counts_a = (0, 0);
            let mut counts_b = (0, 0);
            for _ in 0..2 {
                let (which, pages, failed) = done_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("overlapping volume run timed out");
                if which == "a" {
                    counts_a = (pages, failed);
                } else {
                    counts_b = (pages, failed);
                }
            }
            t_a.join().unwrap();
            t_b.join().unwrap();
            drop(runner);

            let bytes_a = std::fs::read(&out_a).unwrap();
            let bytes_b = std::fs::read(&out_b).unwrap();
            let pa_out = prog_a.lock().clone();
            let pb_out = prog_b.lock().clone();
            CaseOut {
                bytes_a,
                bytes_b,
                counts_a,
                counts_b,
                prog_a: pa_out,
                prog_b: pb_out,
            }
        };

        let fixed = run_case(false);
        let live = run_case(true);

        // 12 total pages: 10 succeeded + 1 blank (idx 3) = 11 written pages, 2 failed pages.
        assert_eq!(fixed.counts_a, (11, 2));
        assert_eq!(fixed.counts_b, (11, 2));
        assert_eq!(live.counts_a, fixed.counts_a);
        assert_eq!(live.counts_b, fixed.counts_b);
        // Exact byte-for-byte sidecar identity!
        assert_eq!(
            live.bytes_a, fixed.bytes_a,
            "volume A sidecar bytes differed under live resizing"
        );
        assert_eq!(
            live.bytes_b, fixed.bytes_b,
            "volume B sidecar bytes differed under live resizing"
        );
        // Exact UNSORTED per-volume progress sequence!
        assert_eq!(
            live.prog_a, fixed.prog_a,
            "volume A progress order differed"
        );
        assert_eq!(
            live.prog_b, fixed.prog_b,
            "volume B progress order differed"
        );
    }

    /// I5: Cancelling Volume A via its real `CancelToken` (even with zero discarded
    /// output reaching `take`) immediately reverts an active probe on the shared pipeline
    /// while overlapping Volume B continues completing.
    #[test]
    fn i5_volume_cancel_invalidates_active_probe_while_overlapping_volume_continues() {
        let dir = tempfile::tempdir().unwrap();
        let cbz_a = dir.path().join("cancel_a.cbz");
        let cbz_b = dir.path().join("cont_b.cbz");
        write_test_cbz(&cbz_a, 4);
        write_test_cbz(&cbz_b, 4);

        let a_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let a_gate_c = a_gate.clone();
        let a_in_detect = Arc::new((Mutex::new(false), Condvar::new()));
        let a_in_detect_c = a_in_detect.clone();

        let detect_fn: StageFn<Work> = Arc::new(move |mut w: Work| {
            if w.vol.claim == "cancel-a" && w.index == 0 {
                let (mu, cv) = &*a_in_detect_c;
                *mu.lock() = true;
                cv.notify_all();
                let (gmu, gcv) = &*a_gate_c;
                let mut open = gmu.lock();
                while !*open {
                    gcv.wait(&mut open);
                }
            }
            w.state = State::Done(test_page(&w.vol.claim, w.index, &w.rel));
            w
        });
        let engine_fn: StageFn<Work> = Arc::new(|w: Work| w);

        let pipeline = Pipeline::start_with_options(
            "i5-cancel",
            vec![
                StageDef {
                    key: STAGE_DETECT.into(),
                    name: "detect".into(),
                    device: "cpu".into(),
                    device_bound: false,
                    workers: 1,
                    ceiling: 3,
                    auto_tune: true,
                    capacity: 4,
                    run: detect_fn,
                },
                StageDef {
                    key: STAGE_ENGINE.into(),
                    name: "engine".into(),
                    device: "gpu:0".into(),
                    device_bound: true,
                    workers: 1,
                    ceiling: 1,
                    auto_tune: false,
                    capacity: 4,
                    run: engine_fn,
                },
            ],
            4,
            None,
            PipelineOptions {
                is_useful: Some(Arc::new(|w: &Work| {
                    matches!(w.state, State::Done(_))
                        && !w.vol.cancelled.load(Ordering::Relaxed)
                        && !w.vol.cancel.is_cancelled()
                })),
                ..PipelineOptions::default()
            },
        )
        .unwrap();

        // Install an active probe at width 2 (simulating an in-flight widen probe).
        pipeline.force_active_probe_for_test(0, 1, 2);
        assert_eq!(pipeline.active_widths()[0], 2);

        let router_p = pipeline.clone();
        let router = std::thread::Builder::new()
            .name("i5-ocr-sink".into())
            .spawn(move || {
                while let Some(work) = router_p.take() {
                    work.finish();
                }
            })
            .unwrap();

        let runner = Arc::new(EngineRunner {
            info: test_session_info(),
            pipeline: pipeline.clone(),
            router: Mutex::new(Some(router)),
            feed: Turnstile::default(),
            broken: Mutex::new(None),
            ceilings: BTreeMap::new(),
            _engines: Arc::new(Engines {
                reader: None,
                blocks: None,
                recognizer: None,
            }),
        });
        struct UnlockOnDrop(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for UnlockOnDrop {
            fn drop(&mut self) {
                *self.0.0.lock() = true;
                self.0.1.notify_all();
            }
        }
        let _unlock_a = UnlockOnDrop(a_gate.clone());

        let cancel_a = CancelToken::new();
        let cancel_a_c = cancel_a.clone();
        let r_a = runner.clone();
        let out_a = dir.path().join("cancel_a.mokuro");
        let meta_a = VolumeMeta {
            claim: "cancel-a".into(),
            title: "S".into(),
            volume: "A".into(),
            title_uuid: None,
            volume_uuid: None,
            stem: "cancel_a".into(),
            sidecar_name: "A.mokuro".into(),
        };
        let t_a = std::thread::spawn(move || {
            r_a.run_volume(&cbz_a, &meta_a, &out_a, &|_| {}, &cancel_a_c)
        });

        // Wait until Volume A's page 0 is inside detect (still held at `a_gate`, so ZERO
        // outputs from Volume A reach `take()`!).
        {
            let (mu, cv) = &*a_in_detect;
            let mut entered = mu.lock();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                assert!(Instant::now() < deadline);
                cv.wait_for(&mut entered, Duration::from_millis(50));
            }
        }

        // Cancel Volume A while page 0 is still held -> `EngineRunner` must directly
        // invalidate and revert the active probe back to width 1 without waiting for any
        // output from Volume A!
        cancel_a.cancel();
        let res_a = t_a.join().unwrap();
        assert!(matches!(res_a, Err(RunError::Cancelled)));
        assert_eq!(
            pipeline.active_widths()[0],
            1,
            "cancelling Volume A must immediately revert active probe to 1"
        );

        // Release Volume A's held page 0 and run Volume B to completion cleanly.
        {
            let (gmu, gcv) = &*a_gate;
            *gmu.lock() = true;
            gcv.notify_all();
        }
        let meta_b = VolumeMeta {
            claim: "cont-b".into(),
            title: "S".into(),
            volume: "B".into(),
            title_uuid: None,
            volume_uuid: None,
            stem: "cont_b".into(),
            sidecar_name: "B.mokuro".into(),
        };
        let out_b = dir.path().join("cont_b.mokuro");
        let cancel_b = CancelToken::new();
        let res_b = runner
            .run_volume(&cbz_b, &meta_b, &out_b, &|_| {}, &cancel_b)
            .unwrap();
        assert_eq!(res_b.pages, 4);
        assert_eq!(res_b.failed_pages, 0);
        drop(runner);
    }
}
