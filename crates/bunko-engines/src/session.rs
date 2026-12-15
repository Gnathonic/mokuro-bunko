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
    CancelToken, OpenPurpose, PageProgress, PipelineReport, ReadyInfo, RunError, VolumeMeta,
    VolumeOutcome, VolumeRunner,
};
use parking_lot::{Condvar, Mutex};
use tracing::{debug, error, info, warn};

use crate::page::{Engines, Finished, State, VolumeCtx, Work};
use crate::plan::{Road, STAGE_DETECT, STAGE_ENGINE, STAGE_LAYOUT, STAGE_POST, StagePlan};
use crate::stages::{PanicFn, Pipeline, StageDef, StageFn};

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

/// Private output destination for [`EngineRunner::run`]. Spool and delivery APIs only
/// call [`VolumeRunner::run_volume`], which unconditionally selects [`OutputTarget::Sidecar`];
/// [`OutputTarget::DiscardPreview`] is reachable only via [`VolumeRunner::run_volume_preview`]
/// on a runner opened with [`OpenPurpose::BenchmarkQuick`].
enum OutputTarget<'a> {
    Sidecar(&'a Path),
    DiscardPreview,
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
    /// True ONLY when opened with [`OpenPurpose::BenchmarkQuick`].
    allow_preview: bool,
    // Keeps the models alive as long as the session.
    _engines: Arc<Engines>,
}

impl EngineRunner {
    pub fn start(
        info: SessionInfo,
        engines: Arc<Engines>,
        road: Road,
        stages: &[StagePlan],
        source_capacity: u32,
        ceilings: BTreeMap<String, u32>,
    ) -> Result<EngineRunner, String> {
        Self::start_for(
            info,
            engines,
            road,
            stages,
            source_capacity,
            ceilings,
            OpenPurpose::Session,
        )
    }

    pub fn start_for(
        info: SessionInfo,
        engines: Arc<Engines>,
        road: Road,
        stages: &[StagePlan],
        source_capacity: u32,
        ceilings: BTreeMap<String, u32>,
        purpose: OpenPurpose,
    ) -> Result<EngineRunner, String> {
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
        let pipeline = Pipeline::start("ocr", defs, source_capacity, on_panic)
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
            allow_preview: purpose == OpenPurpose::BenchmarkQuick,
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
        let result = self.run(
            archive,
            meta,
            OutputTarget::Sidecar(out),
            progress,
            cancel,
            ticket,
        );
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

    fn supports_preview_discard(&self) -> bool {
        self.allow_preview
    }

    fn run_volume_preview(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        fallback_out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &CancelToken,
    ) -> Result<VolumeOutcome, RunError> {
        if !self.allow_preview {
            return self.run_volume(archive, meta, fallback_out, progress, cancel);
        }
        if let Some(e) = self.broken.lock().clone() {
            return Err(RunError::Fatal(e));
        }
        let ticket = self.feed.ticket();
        let started = Instant::now();
        let result = self.run(
            archive,
            meta,
            OutputTarget::DiscardPreview,
            progress,
            cancel,
            ticket,
        );
        match &result {
            Ok(o) => info!(
                claim = %meta.claim,
                "preview pages={} failed_pages={} elapsed={:.1}s",
                o.pages,
                o.failed_pages,
                started.elapsed().as_secs_f64()
            ),
            Err(RunError::Cancelled) => info!(claim = %meta.claim, "preview volume cancelled"),
            Err(e) => warn!(claim = %meta.claim, "preview volume failed: {e}"),
        }
        result
    }
}

impl EngineRunner {
    fn run(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        target: OutputTarget<'_>,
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
            results: Mutex::new(tx),
        });
        let mark: Mutex<Option<PipelineReport>> = Mutex::new(None);
        let fed = AtomicU64::new(0);

        let outcome = std::thread::scope(|scope| {
            let feeder = scope.spawn(|| {
                if !self.feed.wait(ticket, cancel) {
                    self.feed.done(ticket);
                    return;
                }
                // The volume's window opens when its first page enters.
                *mark.lock() = Some(self.pipeline.report());
                for (index, rel) in pages.iter().enumerate() {
                    if cancel.is_cancelled() || vol.cancelled.load(Ordering::Relaxed) {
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
            if result.is_err() {
                vol.cancelled.store(true, Ordering::SeqCst);
            }
            let _ = feeder.join();
            result
        });
        let (results, failed) = outcome?;
        if results.is_empty() {
            return Err(RunError::Volume("every page failed".into()));
        }
        match target {
            OutputTarget::Sidecar(out) => {
                write_volume_sidecar(out, &self.header(meta), &results)
                    .map_err(|e| RunError::Volume(e.to_string()))?;
            }
            OutputTarget::DiscardPreview => {
                // Non-authoritative quick preview: skip sidecar serialization and file I/O.
            }
        }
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
            let page_ok = match f.outcome {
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
                    true
                }
                Err(failure) => {
                    failed += 1;
                    error!(claim = %vol.claim, "page {}: {}", f.rel, failure.error);
                    if let Some((w, h)) = failure.size {
                        results.push((f.rel, Page::blank(w, h)));
                    }
                    false
                }
            };
            page_started = Instant::now();
            next += 1;
            if page_ok {
                progress(PageProgress::Page {
                    done: next as u32,
                    total: total as u32,
                });
            } else {
                progress(PageProgress::PageFailed {
                    done: next as u32,
                    total: total as u32,
                });
            }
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
        let vol = Arc::new(VolumeCtx {
            claim: "c1".into(),
            cancelled: AtomicBool::new(false),
            results: Mutex::new(tx),
        });
        let pages = vec!["001.png".to_string(), "002.png".to_string()];
        let cancel = CancelToken::new();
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

    #[derive(Debug)]
    struct MockBlockDetector {
        /// Fail pages whose width matches this value (simulating a per-page stage failure
        /// that produces a blank page from its image header).
        fail_width: Option<u32>,
        fail_all: bool,
        delay: Duration,
    }

    impl bunko_ocr::blocks::BlockDetector for MockBlockDetector {
        fn detect(
            &self,
            bgr: &bunko_ocr::image::BgrImage,
        ) -> bunko_ocr::Result<(
            Vec<bunko_ocr::blocks::TextBlock>,
            bunko_ocr::lines::DetectorInfo,
        )> {
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if self.fail_all || self.fail_width == Some(bgr.width() as u32) {
                return Err(bunko_ocr::Error::Decode("injected detect failure".into()));
            }
            let block = bunko_ocr::blocks::TextBlock {
                bbox: [
                    1.0,
                    1.0,
                    (bgr.width().saturating_sub(1)) as f32,
                    (bgr.height().saturating_sub(1)) as f32,
                ],
                score: 0.99,
            };
            let info = bunko_ocr::lines::DetectorInfo {
                side: bgr.width().max(bgr.height()) as u32,
                tile: "mock".into(),
                passes: Vec::new(),
                joined: None,
                recovered_ends: None,
                second_opinions: None,
            };
            Ok((vec![block], info))
        }
    }

    struct MockRecognizer {
        info: bunko_vlm::RecognizerInfo,
    }

    impl MockRecognizer {
        fn new() -> Self {
            MockRecognizer {
                info: bunko_vlm::RecognizerInfo {
                    engine: "hayai-nova",
                    recognizer: "mock-recognizer",
                    repos: vec![("mock/repo", "rev1")],
                    precision: bunko_vlm::Precision::Fp32,
                    device: bunko_vlm::Device::Cpu,
                    token_caps: false,
                    second_read: false,
                    default_max_tokens: 64,
                    batch: 1,
                    patch_budget: Some(512),
                },
            }
        }
    }

    impl bunko_vlm::BlockReader for MockRecognizer {
        fn read_blocks(
            &self,
            blocks: &[bunko_vlm::BlockCrop],
        ) -> Result<Vec<Vec<String>>, bunko_vlm::VlmError> {
            Ok(blocks
                .iter()
                .map(|b| vec!["テスト".to_string(); b.lines.len().max(1)])
                .collect())
        }

        fn read_lines(
            &self,
            crops: &[bunko_vlm::Rgb],
        ) -> Result<Vec<Vec<bunko_vlm::LineRead>>, bunko_vlm::VlmError> {
            Ok(crops
                .iter()
                .map(|c| {
                    vec![bunko_vlm::LineRead {
                        text: format!("line-{}x{}", c.width, c.height),
                        bbox: [0.0, 0.0, c.width as f32, c.height as f32],
                        vertical: false,
                        confs: vec![0.99; 4],
                    }]
                })
                .collect())
        }
    }

    impl bunko_vlm::Recognizer for MockRecognizer {
        fn info(&self) -> &bunko_vlm::RecognizerInfo {
            &self.info
        }

        fn block_reader(&self) -> Option<&dyn bunko_vlm::BlockReader> {
            Some(self)
        }

        fn crop(
            &self,
            _page: &bunko_vlm::Bgr,
            _quad: &bunko_vlm::Quad,
            _vertical: bool,
        ) -> bunko_vlm::CropSet {
            bunko_vlm::CropSet::one(bunko_vlm::Rgb {
                width: 4,
                height: 4,
                data: vec![0; 4 * 4 * 3],
            })
        }

        fn second_crop(
            &self,
            _page: &bunko_vlm::Bgr,
            _quad: &bunko_vlm::Quad,
            _vertical: bool,
        ) -> Option<bunko_vlm::CropSet> {
            None
        }

        fn read(
            &self,
            lines: &[bunko_vlm::CropSet],
            _caps: Option<&[u32]>,
        ) -> Result<Vec<String>, bunko_vlm::VlmError> {
            Ok(vec!["テスト".to_string(); lines.len()])
        }
    }

    fn write_tiny_cbz(path: &Path, dims: &[(u32, u32)]) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (i, &(w, h)) in dims.iter().enumerate() {
            let img = image::RgbImage::from_pixel(w, h, image::Rgb([120, 140, 160]));
            let mut png = Vec::new();
            img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            zip.start_file(format!("{:03}.png", i + 1), opts).unwrap();
            zip.write_all(&png).unwrap();
        }
        zip.finish().unwrap();
    }

    fn mock_runner(purpose: OpenPurpose, detector: MockBlockDetector) -> EngineRunner {
        let info = SessionInfo {
            engine: "hayai-nova".into(),
            detector: "mock-blocks".into(),
            patch_budget: 512,
            generator: "mokuro-bunko test".into(),
            weights: vec![("mock/repo".into(), "rev1".into())],
            precision: Some("fp32".into()),
            ready: ReadyInfo::default(),
        };
        let engines = Arc::new(Engines {
            reader: None,
            blocks: Some(Arc::new(detector)),
            recognizer: Some(Arc::new(MockRecognizer::new())),
        });
        let stages = vec![
            StagePlan {
                key: STAGE_DETECT,
                name: "detect",
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                capacity: 2,
                seconds: 0.01,
            },
            StagePlan {
                key: STAGE_ENGINE,
                name: "engine",
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                capacity: 2,
                seconds: 0.01,
            },
            StagePlan {
                key: STAGE_POST,
                name: "post",
                device: "cpu".into(),
                device_bound: false,
                workers: 1,
                capacity: 2,
                seconds: 0.01,
            },
        ];
        EngineRunner::start_for(
            info,
            engines,
            Road::Reconciled,
            &stages,
            4,
            BTreeMap::new(),
            purpose,
        )
        .unwrap()
    }

    fn fixed_meta(sidecar_name: &str) -> VolumeMeta {
        VolumeMeta {
            claim: "c1".into(),
            title: "Series".into(),
            volume: "Vol 1".into(),
            title_uuid: Some("00000000-0000-4000-8000-000000000001".into()),
            volume_uuid: Some("00000000-0000-4000-8000-000000000002".into()),
            stem: "V1".into(),
            sidecar_name: sidecar_name.into(),
        }
    }

    /// B3 proving test: normal `run_volume` ALWAYS writes identical bytes at `out`
    /// whether `sidecar_name` is ordinary or empty, reports write errors at invalid
    /// destinations, and refuses to discard output when opened for Session or BenchmarkFull.
    #[test]
    fn normal_run_volume_writes_identical_bytes_even_with_empty_sidecar_name_and_reports_write_errors()
     {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("V1.cbz");
        write_tiny_cbz(&cbz, &[(8, 8), (10, 8), (12, 8)]);

        for purpose in [OpenPurpose::Session, OpenPurpose::BenchmarkFull] {
            let runner = mock_runner(
                purpose,
                MockBlockDetector {
                    fail_width: None,
                    fail_all: false,
                    delay: Duration::ZERO,
                },
            );
            assert!(
                !runner.supports_preview_discard(),
                "{purpose:?} must never allow preview discard"
            );
            let out_named = dir.path().join(format!("{purpose:?}-named.mokuro"));
            let out_empty = dir.path().join(format!("{purpose:?}-empty.mokuro"));
            let out_preview_fallback = dir.path().join(format!("{purpose:?}-fallback.mokuro"));
            let cancel = CancelToken::new();

            let o1 = runner
                .run_volume(&cbz, &fixed_meta("V1.mokuro"), &out_named, &|_| {}, &cancel)
                .unwrap();
            let o2 = runner
                .run_volume(&cbz, &fixed_meta(""), &out_empty, &|_| {}, &cancel)
                .unwrap();
            // Even calling run_volume_preview on a Session/BenchmarkFull runner writes `out`.
            let o3 = runner
                .run_volume_preview(
                    &cbz,
                    &fixed_meta(""),
                    &out_preview_fallback,
                    &|_| {},
                    &cancel,
                )
                .unwrap();
            assert_eq!((o1.pages, o1.failed_pages), (3, 0));
            assert_eq!((o2.pages, o2.failed_pages), (3, 0));
            assert_eq!((o3.pages, o3.failed_pages), (3, 0));
            let b1 = std::fs::read(&out_named).unwrap();
            let b2 = std::fs::read(&out_empty).unwrap();
            let b3 = std::fs::read(&out_preview_fallback).unwrap();
            assert!(!b1.is_empty());
            assert_eq!(
                b1, b2,
                "empty sidecar_name must produce identical sidecar bytes"
            );
            assert_eq!(
                b1, b3,
                "non-quick runner must still write identical sidecar bytes"
            );

            // Invalid destination (parent path is a regular file, not a directory) must
            // report a write error even when `sidecar_name` is empty!
            let blocker = dir.path().join(format!("{purpose:?}-not-a-dir"));
            std::fs::write(&blocker, b"x").unwrap();
            let bad = blocker.join("out.mokuro");
            for meta in [fixed_meta("V1.mokuro"), fixed_meta("")] {
                let err = runner
                    .run_volume(&cbz, &meta, &bad, &|_| {}, &cancel)
                    .unwrap_err();
                assert!(
                    matches!(err, RunError::Volume(_)),
                    "expected write error for {meta:?}, got {err:?}"
                );
            }
        }
    }

    /// B3 proving test: a `BenchmarkQuick` runner's `run_volume_preview` performs zero
    /// sidecar opens/creates/removes while preserving exact page order, blanks, counts,
    /// empty-result failures, and cancellation.
    #[test]
    fn quick_preview_skips_sidecar_io_while_preserving_order_blanks_counts_failures_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let cbz = dir.path().join("V1.cbz");
        // Page 2 has width 9 -> MockBlockDetector injects a failure (producing a blank page).
        write_tiny_cbz(&cbz, &[(8, 8), (9, 8), (10, 8), (12, 8)]);

        let normal = mock_runner(
            OpenPurpose::Session,
            MockBlockDetector {
                fail_width: Some(9),
                fail_all: false,
                delay: Duration::ZERO,
            },
        );
        let preview = mock_runner(
            OpenPurpose::BenchmarkQuick,
            MockBlockDetector {
                fail_width: Some(9),
                fail_all: false,
                delay: Duration::ZERO,
            },
        );
        assert!(preview.supports_preview_discard());

        let cancel = CancelToken::new();
        let normal_events = Mutex::new(Vec::new());
        let out_normal = dir.path().join("normal.mokuro");
        let n_out = normal
            .run_volume(
                &cbz,
                &fixed_meta("V1.mokuro"),
                &out_normal,
                &|p| normal_events.lock().push(p),
                &cancel,
            )
            .unwrap();

        // Point fallback_out inside a non-existent directory: any file open/create would fail.
        let untouchable_dir = dir.path().join("never-created");
        let fallback_out = untouchable_dir.join("preview.mokuro");
        let preview_events = Mutex::new(Vec::new());
        let p_out = preview
            .run_volume_preview(
                &cbz,
                &fixed_meta("V1.mokuro"),
                &fallback_out,
                &|p| preview_events.lock().push(p),
                &cancel,
            )
            .unwrap();

        assert!(
            !untouchable_dir.exists(),
            "preview must not create output directory or file"
        );
        assert!(
            !fallback_out.exists(),
            "preview must not create sidecar file"
        );
        assert_eq!(
            p_out.pages, n_out.pages,
            "page count including blank must match"
        );
        assert_eq!(
            p_out.failed_pages, n_out.failed_pages,
            "failed_pages count must match"
        );
        assert_eq!(p_out.pages, 4);
        assert_eq!(p_out.failed_pages, 1);
        assert_eq!(
            *preview_events.lock(),
            *normal_events.lock(),
            "exact page order and Page/PageFailed progress must match"
        );
        assert_eq!(
            *preview_events.lock(),
            vec![
                PageProgress::Started { pages: 4 },
                PageProgress::Page { done: 1, total: 4 },
                PageProgress::PageFailed { done: 2, total: 4 },
                PageProgress::Page { done: 3, total: 4 },
                PageProgress::Page { done: 4, total: 4 },
            ]
        );

        // `every page failed` still fails in preview mode (with corrupted/unreadable pages
        // that have no image size header).
        let bad_cbz = dir.path().join("bad.cbz");
        {
            use std::io::Write;
            let mut z = zip::ZipWriter::new(std::fs::File::create(&bad_cbz).unwrap());
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            z.start_file("001.png", opts).unwrap();
            z.write_all(b"not a png").unwrap();
            z.finish().unwrap();
        }
        let all_fail = mock_runner(
            OpenPurpose::BenchmarkQuick,
            MockBlockDetector {
                fail_width: None,
                fail_all: true,
                delay: Duration::ZERO,
            },
        );
        let err = all_fail
            .run_volume_preview(
                &bad_cbz,
                &fixed_meta("bad.mokuro"),
                &fallback_out,
                &|_| {},
                &cancel,
            )
            .unwrap_err();
        assert_eq!(err, RunError::Volume("every page failed".into()));

        // Cancellation returns RunError::Cancelled in preview mode.
        let slow = mock_runner(
            OpenPurpose::BenchmarkQuick,
            MockBlockDetector {
                fail_width: None,
                fail_all: false,
                delay: Duration::from_millis(30),
            },
        );
        let tok = CancelToken::new();
        tok.cancel();
        let err = slow
            .run_volume_preview(&cbz, &fixed_meta("V1.mokuro"), &fallback_out, &|_| {}, &tok)
            .unwrap_err();
        assert_eq!(err, RunError::Cancelled);
    }
}
