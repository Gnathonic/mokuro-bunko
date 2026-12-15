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
}
