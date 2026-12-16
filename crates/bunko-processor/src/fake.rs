//! A [`PagePipeline`] with no models, for tests and for exercising a server's
//! scheduler end to end: configurable load and page delays and failures, and a
//! minimal valid `.mokuro` sidecar (one page per image member of the archive, blank or
//! with one text block).

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bunko_proto::{Catalog, Device, HostInfo, RowSpec};
use parking_lot::Mutex;
use serde_json::json;

use crate::pipeline::{
    CancelToken, MachineInfo, PagePipeline, PageProgress, PipelineReport, ReadyInfo, RunError,
    StageReport, VolumeMeta, VolumeOutcome, VolumeRunner,
};

/// How the fake behaves.
#[derive(Debug, Clone, Default)]
pub struct FakeConfig {
    /// Model "load" time.
    pub load_delay: Duration,
    /// Time per page.
    pub page_delay: Duration,
    /// `open` fails with this error.
    pub fail_open: Option<String>,
    /// Claims (or archive stems) that fail with `RunError::Volume("every page failed")`.
    pub fail_volumes: HashSet<String>,
    /// Claims (or archive stems) that end the session with `RunError::Fatal`.
    pub fatal_volumes: HashSet<String>,
    /// Volumes allowed to run at once (1 or 2).
    pub overlap: usize,
    /// Engines the catalog lists (default `["fake"]`).
    pub engines: Vec<String>,
    /// The output revision announced for every listed engine and written into its
    /// sidecars' `ocr_engine.revision`, right after the id (default: this build's
    /// [`bunko_layout::sidecar::engine_revision`]), to stand in for an older or newer
    /// processor (`processor-fake --engine-revision`, the rig's upgrade scenarios).
    pub engine_revision: Option<u32>,
    /// Adds a `gpu:0` device computing in these formats; the engine runs there unless
    /// the row pins it to the CPU.
    pub gpu_formats: Option<Vec<String>>,
    /// Time per page at a resolved precision (instead of `page_delay`), for the
    /// precision engines (`hayai-nova`, `paddle-manga`).
    pub precision_page_delay: BTreeMap<String, Duration>,
    /// Time per page when the engine runs on the CPU (instead of `page_delay`), for a
    /// benchmark that tries a GPU row's engine stage on the CPU.
    pub cpu_page_delay: Option<Duration>,
    /// Time per page when a row on the AnimeText block detector (`animetext-blocks`)
    /// detects on the CPU (instead of the engine's page time). With it and a GPU the
    /// fake reports a detect stage, on `gpu:0` unless the row pins it to the CPU, for a
    /// benchmark that tries the detect stage on the CPU.
    pub detect_cpu_page_delay: Option<Duration>,
    /// The engine stage's width (`pools.stage_workers.engine`) divides the page time,
    /// up to this many workers; each worker past it slows a page by a quarter (0:
    /// widths change nothing).
    pub useful_width: u32,
    /// Further quarters of a page each worker past `useful_width` costs. A test that
    /// names the winner of a benchmark sets it so a wider trial is several times
    /// slower: a quarter is a gap a stall on a busy machine can close.
    pub crowding: u32,
    /// What `width_ceilings` says of the engine stage (None: nothing).
    pub width_ceiling: Option<u32>,
    /// Formats the card reports but has no model files for: forcing one fails to load.
    pub missing_formats: Vec<String>,
    /// The GPU's architecture (default `sm_89`, where bf16 is native).
    pub gpu_arch: Option<String>,
    /// While set, a volume waits before its last page (until cleared or cancelled): a
    /// test can act on a volume that is certainly still running, however slow the host.
    pub hold: Option<Arc<AtomicBool>>,
    /// Each volume, once started, waits until this file exists (or it is cancelled): a
    /// test in another process holds a volume mid-OCR, as `processor-fake --hold-file`
    /// does for the interop rig's "rename during OCR".
    pub hold_file: Option<PathBuf>,
    /// Every page gets one text block reading this (`processor-fake --page-text`), so a
    /// reader has a block to correct; without it, pages are blank.
    pub page_text: Option<String>,
    /// A cancelled volume ends with `RunError::Fatal` instead of `Cancelled`, as a page
    /// pipeline whose feeder saw the cancel first may report it.
    pub fatal_on_cancel: bool,
    /// `(n, pause)`: the fake pauses this long once, before the n-th page any of its
    /// runners reads (counted from 1 over every runner and volume), as a host that stops
    /// the process for a moment does. The pause is not made up afterwards
    /// ([`FakePipeline::worst_stall`] reports it).
    pub stall: Option<(u64, Duration)>,
    /// A page a runner on the fake's GPU meets for the first time at its format takes
    /// this long instead of its page time, as a GPU library that searches kernels for
    /// an input shape it has not seen (MIOpen on ROCm keeps what it found per shape).
    /// What was met is shared by every runner of this fake, as that cache is the
    /// process's. None: every page takes its page time.
    pub cold_page_delay: Option<Duration>,
}

/// The fake engine. Cheap to clone (clones share their counters).
#[derive(Debug, Clone, Default)]
pub struct FakePipeline {
    inner: Arc<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    config: FakeConfig,
    opened: AtomicU64,
    ended: AtomicU64,
    ran: Mutex<Vec<String>>,
    /// See [`FakePipeline::worst_stall`].
    worst_stall: Mutex<Duration>,
    /// `(format, page)` pairs a GPU runner has met ([`FakeConfig::cold_page_delay`]).
    warmed: Mutex<HashSet<(String, String)>>,
    /// Pages begun over every runner ([`FakeConfig::stall`]).
    begun: AtomicU64,
}

impl FakeConfig {
    fn revision_of(&self, engine: &str) -> u32 {
        self.engine_revision
            .unwrap_or_else(|| bunko_layout::sidecar::engine_revision(engine))
    }
}

impl FakePipeline {
    pub fn new(config: FakeConfig) -> FakePipeline {
        FakePipeline {
            inner: Arc::new(Inner {
                config,
                opened: AtomicU64::new(0),
                ended: AtomicU64::new(0),
                ran: Mutex::new(Vec::new()),
                worst_stall: Mutex::new(Duration::ZERO),
                warmed: Mutex::new(HashSet::new()),
                begun: AtomicU64::new(0),
            }),
        }
    }

    pub fn config(&self) -> &FakeConfig {
        &self.inner.config
    }

    /// The longest any runner's page came out later than one page time after the page
    /// before it, over every runner so far: how long the host stalled the fake (or the
    /// thread taking its pages) at worst. A runner's pages come out one page time apart
    /// at most, across volume boundaries too, so anything past that is the host's
    /// (waits for `hold` or `hold_file` aside). A
    /// benchmark ends a trial at the first page that fills its window, so a stall
    /// inside the window is never made up and shows as a slower device.
    pub fn worst_stall(&self) -> Duration {
        *self.inner.worst_stall.lock()
    }

    /// How many sessions were opened.
    pub fn opened(&self) -> u64 {
        self.inner.opened.load(Ordering::SeqCst)
    }

    /// How many times [`PagePipeline::session_ended`] was called.
    pub fn sessions_ended(&self) -> u64 {
        self.inner.ended.load(Ordering::SeqCst)
    }

    /// Every claim `run_volume` was called for, in call order.
    pub fn ran(&self) -> Vec<String> {
        self.inner.ran.lock().clone()
    }
}

/// Sleep until `until` (at once if it is past); false when cancelled.
fn sleep_until(until: Instant, cancel: &CancelToken) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let now = Instant::now();
        if now >= until {
            return true;
        }
        std::thread::sleep((until - now).min(Duration::from_millis(5)));
    }
}

/// A volume's pages on a schedule: each is due one page time after the one before it,
/// the first one page time after the volume began, less what the runner still owed
/// then. Pages come out at the configured rate whatever made one late (a timer that
/// woke late, as on a macOS runner that turns a 4 ms sleep into ~25 ms; a thread or a
/// whole VM paused between two sleeps; the archive read before the first page, the
/// sidecar written after the last), a few at once after it, as from a device that kept
/// working meanwhile.
struct Pacer {
    due: Instant,
}

impl Pacer {
    fn start(owed: Duration) -> Pacer {
        let now = Instant::now();
        Pacer {
            due: now.checked_sub(owed).unwrap_or(now),
        }
    }

    /// Wait for the next page; false when cancelled.
    fn next(&mut self, delay: Duration, cancel: &CancelToken) -> bool {
        self.due += delay;
        sleep_until(self.due, cancel)
    }

    /// How far behind its schedule the volume ends: the next volume owes it.
    fn behind(&self) -> Duration {
        Instant::now().saturating_duration_since(self.due)
    }
}

impl PagePipeline for FakePipeline {
    fn describe(&self) -> MachineInfo {
        let config = &self.inner.config;
        let engines = if config.engines.is_empty() {
            vec!["fake".to_string()]
        } else {
            config.engines.clone()
        };
        MachineInfo {
            host: HostInfo {
                cpu: "fake cpu".into(),
                gpu: None,
                backend: "cpu".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                runner_build: format!("bunko-processor {} (fake)", env!("CARGO_PKG_VERSION")),
                os: Some(std::env::consts::OS.into()),
                cores: std::thread::available_parallelism()
                    .ok()
                    .map(|n| n.get() as u32),
                memory_mb: None,
                gpu_memory_mb: None,
                // Said where the processor talks to a library ([`crate::bench::announce`]).
                bench_modes: Vec::new(),
            },
            catalog: Catalog {
                engine_revisions: engines
                    .iter()
                    .map(|e| (e.clone(), config.revision_of(e)))
                    .collect(),
                engines,
                detectors: vec!["ppocr-manga".into()],
                devices: {
                    let mut devices = vec![Device {
                        id: "cpu".into(),
                        label: "CPU".into(),
                        formats: vec!["fp32".into()],
                        provider: Some("cpu".into()),
                        arch: Some(std::env::consts::ARCH.into()),
                        format_engines: Default::default(),
                    }];
                    if let Some(formats) = &config.gpu_formats {
                        devices.push(Device {
                            id: "gpu:0".into(),
                            label: "GPU 0 \u{2014} Fake GPU".into(),
                            formats: formats.clone(),
                            provider: Some("cuda".into()),
                            arch: Some(config.gpu_arch.clone().unwrap_or_else(|| "sm_89".into())),
                            format_engines: Default::default(),
                        });
                    }
                    devices
                },
            },
        }
    }

    fn open(&self, spec: &RowSpec) -> Result<Box<dyn VolumeRunner>, String> {
        self.inner.opened.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.inner.config.load_delay);
        if let Some(error) = &self.inner.config.fail_open {
            return Err(error.clone());
        }
        let config = &self.inner.config;
        let pinned = spec.pools.stage_device.get("engine").map(String::as_str);
        let device = match (pinned, &config.gpu_formats) {
            (Some("cpu"), _) | (_, None) => "cpu".to_string(),
            _ => "gpu:0".to_string(),
        };
        // As the engines resolve: the shared bf16 rule over the device's formats.
        let formats = match (&config.gpu_formats, device.as_str()) {
            (Some(f), "gpu:0") => bunko_sched::precision::device_formats(
                &spec.precision,
                f,
                Some("cuda"),
                Some(config.gpu_arch.as_deref().unwrap_or("sm_89")),
            ),
            _ => bunko_sched::precision::device_formats(&spec.precision, &[], Some("cpu"), None),
        };
        let precision = if bunko_sched::precision::is_precision_engine(&spec.engine) {
            let r = bunko_sched::precision::resolve_mode(
                &spec.engine,
                &spec.precision,
                Some(&formats),
                spec.precision_pick.as_deref(),
                &spec.precision_why,
            );
            if !r.eligible {
                return Err(format!(
                    "precision not available here: {} is asked for {}, and this device cannot run it ({})",
                    spec.engine, spec.precision, r.why
                ));
            }
            let precision = r.precision.unwrap_or_else(|| "fp32".to_string());
            if config.missing_formats.contains(&precision) {
                return Err(format!(
                    "could not load {}: no {precision} package for this card",
                    spec.engine
                ));
            }
            precision
        } else {
            "fp32".to_string()
        };
        let width = spec
            .pools
            .stage_workers
            .get("engine")
            .copied()
            .unwrap_or(1)
            .max(1);
        let animetext = spec.detector.as_deref() == Some("animetext-blocks");
        let detect =
            (animetext && config.detect_cpu_page_delay.is_some() && config.gpu_formats.is_some())
                .then(
                    || match spec.pools.stage_device.get("detect").map(String::as_str) {
                        Some("cpu") => "cpu".to_string(),
                        _ => "gpu:0".to_string(),
                    },
                );
        Ok(Box::new(FakeRunner {
            pipeline: self.inner.clone(),
            engine: spec.engine.clone(),
            started: Instant::now(),
            items: AtomicU64::new(0),
            behind: Mutex::new(Duration::ZERO),
            last_page: Mutex::new(None),
            device,
            detect,
            precision,
            width,
        }))
    }

    fn session_ended(&self) {
        self.inner.ended.fetch_add(1, Ordering::SeqCst);
    }
}

struct FakeRunner {
    pipeline: Arc<Inner>,
    engine: String,
    started: Instant,
    items: AtomicU64,
    /// How far behind schedule the last volume ended, owed by the next ([`Pacer`]).
    behind: Mutex<Duration>,
    /// When this runner's last page came out ([`FakePipeline::worst_stall`]).
    last_page: Mutex<Option<Instant>>,
    device: String,
    /// The detect stage's device, when the fake reports one (`detect_cpu_page_delay`).
    detect: Option<String>,
    precision: String,
    width: u32,
}

impl FakeRunner {
    /// A page comes out now: how late it is after the one before it goes into
    /// [`FakePipeline::worst_stall`].
    fn note_page(&self, delay: Duration) {
        let now = Instant::now();
        let Some(before) = self.last_page.lock().replace(now) else {
            return;
        };
        let late = now.saturating_duration_since(before).saturating_sub(delay);
        let mut worst = self.pipeline.worst_stall.lock();
        *worst = (*worst).max(late);
    }

    /// This page's time: [`FakeConfig::cold_page_delay`] the first time a runner on the
    /// GPU meets it at this format, else the page time.
    fn delay_for(&self, page: &str) -> Duration {
        match self.pipeline.config.cold_page_delay {
            Some(cold)
                if self.device.starts_with("gpu")
                    && self
                        .pipeline
                        .warmed
                        .lock()
                        .insert((self.precision.clone(), page.to_string())) =>
            {
                cold
            }
            _ => self.page_delay(),
        }
    }

    fn page_delay(&self) -> Duration {
        let config = &self.pipeline.config;
        let cpu = config.cpu_page_delay.filter(|_| self.device == "cpu");
        let detect_cpu = config
            .detect_cpu_page_delay
            .filter(|_| self.detect.as_deref() == Some("cpu"));
        let base = detect_cpu
            .or(cpu)
            .or_else(|| config.precision_page_delay.get(&self.precision).copied())
            .unwrap_or(config.page_delay);
        let useful = self.width.min(config.useful_width).max(1);
        // Workers past the useful width contend: each costs a quarter of a page.
        let over = if config.useful_width > 0 {
            self.width.saturating_sub(config.useful_width)
        } else {
            0
        };
        base / useful * (4 + over * (1 + config.crowding)) / 4
    }
}

/// Image members of the archive, sorted by name.
fn pages(archive: &Path) -> Result<Vec<String>, String> {
    let file =
        std::fs::File::open(archive).map_err(|e| format!("could not open the archive: {e}"))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| format!("BadZipFile: {e}"))?;
    let mut names = Vec::new();
    for i in 0..zip.len() {
        let mut member = zip.by_index(i).map_err(|e| e.to_string())?;
        // A name the zip crate cannot decode is not a page.
        let Ok(name) = member.name().map(|n| n.into_owned()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if member.is_dir()
            || ![
                ".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".avif", ".jxl",
            ]
            .iter()
            .any(|e| lower.ends_with(e))
        {
            continue;
        }
        // Read it through: a damaged member fails like a page that will not decode.
        std::io::copy(&mut member, &mut std::io::sink()).map_err(|e| format!("{name}: {e}"))?;
        let _ = member.read(&mut [0u8; 0]);
        names.push(name);
    }
    names.sort();
    Ok(names)
}

impl VolumeRunner for FakeRunner {
    fn ready(&self) -> ReadyInfo {
        let mut weights = BTreeMap::new();
        weights.insert("fake/model".to_string(), "0000000".to_string());
        let mut stage_workers = BTreeMap::new();
        stage_workers.insert("engine".to_string(), self.width);
        let mut stage_device = BTreeMap::new();
        stage_device.insert("engine".to_string(), self.device.clone());
        if let Some(d) = &self.detect {
            stage_device.insert("detect".to_string(), d.clone());
        }
        ReadyInfo {
            weights,
            stage_workers,
            queue_capacity: BTreeMap::new(),
            stage_device,
            pipeline: format!("engine ({} x{})", self.device, self.width),
            precision: Some(self.precision.clone()),
        }
    }

    fn overlap(&self) -> usize {
        self.pipeline.config.overlap.max(1)
    }

    fn width_ceilings(&self) -> BTreeMap<String, u32> {
        self.pipeline
            .config
            .width_ceiling
            .map(|c| BTreeMap::from([("engine".to_string(), c)]))
            .unwrap_or_default()
    }

    fn run_volume(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &CancelToken,
    ) -> Result<VolumeOutcome, RunError> {
        match self.run(archive, meta, out, progress, cancel) {
            Err(RunError::Cancelled) if self.pipeline.config.fatal_on_cancel => Err(
                RunError::Fatal("the OCR pipeline stopped before this volume did".into()),
            ),
            other => other,
        }
    }

    fn stats(&self) -> Option<PipelineReport> {
        self.counters()
    }
}

impl FakeRunner {
    fn run(
        &self,
        archive: &Path,
        meta: &VolumeMeta,
        out: &Path,
        progress: &dyn Fn(PageProgress),
        cancel: &CancelToken,
    ) -> Result<VolumeOutcome, RunError> {
        let config = &self.pipeline.config;
        self.pipeline.ran.lock().push(meta.claim.clone());
        let mut pacer = Pacer::start(std::mem::take(&mut *self.behind.lock()));
        let names = pages(archive).map_err(RunError::Volume)?;
        progress(PageProgress::Started {
            pages: names.len() as u32,
        });
        if names.is_empty() {
            return Err(RunError::Volume(format!(
                "no page images found in {}.cbz",
                meta.stem
            )));
        }
        if let Some(file) = &config.hold_file {
            while !file.exists() {
                if cancel.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // The page schedule starts after the wait, not before it.
            pacer = Pacer::start(Duration::ZERO);
            *self.last_page.lock() = None;
        }
        let total = names.len() as u32;
        let mut out_pages = Vec::new();
        for (i, name) in names.iter().enumerate() {
            let delay = self.delay_for(name);
            if !pacer.next(delay, cancel) {
                return Err(RunError::Cancelled);
            }
            if i + 1 == names.len()
                && let Some(hold) = &config.hold
                && hold.load(Ordering::SeqCst)
            {
                while hold.load(Ordering::SeqCst) {
                    if cancel.is_cancelled() {
                        return Err(RunError::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                // A test's hold, not the host's stall.
                *self.last_page.lock() = None;
            }
            let begun = self.pipeline.begun.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some((n, pause)) = config.stall
                && begun == n
            {
                std::thread::sleep(pause);
            }
            if config.fatal_volumes.contains(&meta.claim)
                || config.fatal_volumes.contains(&meta.stem)
            {
                return Err(RunError::Fatal(
                    "fake failed to load: the recognizer is gone".to_string(),
                ));
            }
            self.items.fetch_add(1, Ordering::SeqCst);
            self.note_page(delay);
            let blocks = match &config.page_text {
                Some(text) => json!([{
                    "box": [10, 10, 40, 110],
                    "vertical": true,
                    "font_size": 30,
                    "lines_coords": [[[10.0, 10.0], [40.0, 10.0], [40.0, 110.0], [10.0, 110.0]]],
                    "lines": [text],
                }]),
                None => json!([]),
            };
            out_pages.push(json!({"version": "0.2.5", "img_width": 0, "img_height": 0, "blocks": blocks, "img_path": name}));
            progress(PageProgress::Page {
                done: i as u32 + 1,
                total,
            });
        }
        if config.fail_volumes.contains(&meta.claim) || config.fail_volumes.contains(&meta.stem) {
            *self.behind.lock() += pacer.behind();
            return Err(RunError::Volume("every page failed".to_string()));
        }
        let sidecar = json!({
            "version": "0.2.5",
            "title": meta.title,
            "title_uuid": meta.title_uuid,
            "volume": meta.volume,
            "volume_uuid": meta.volume_uuid,
            "ocr_engine": {"id": self.engine, "revision": config.revision_of(&self.engine), "generator": "mokuro-bunko", "precision": self.precision},
            "pages": out_pages,
        });
        let tmp = out.with_file_name(format!(
            "{}.tmp",
            out.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("sidecar.mokuro")
        ));
        std::fs::write(
            &tmp,
            serde_json::to_vec(&sidecar).map_err(|e| e.to_string())?,
        )
        .map_err(|e| RunError::Volume(format!("could not write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, out)
            .map_err(|e| RunError::Volume(format!("could not write {}: {e}", out.display())))?;
        *self.behind.lock() += pacer.behind();
        Ok(VolumeOutcome {
            pages: total,
            failed_pages: 0,
            stats: self.counters(),
        })
    }

    fn counters(&self) -> Option<PipelineReport> {
        let elapsed = self.started.elapsed().as_secs_f64();
        let items = self.items.load(Ordering::SeqCst);
        Some(PipelineReport {
            elapsed_seconds: elapsed,
            items,
            stages: vec![StageReport {
                key: "engine".into(),
                name: "fake".into(),
                device: self.device.clone(),
                workers: self.width,
                items,
                busy_seconds: elapsed * f64::from(self.width),
                utilisation: 1.0,
                ..Default::default()
            }],
            queues: vec![crate::pipeline::QueueReport {
                name: "engine->out".into(),
                capacity: 1,
                puts: items,
                gets: items,
                ..Default::default()
            }],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// The fake reads the pages the real engines read: JPEG XL included.
    #[test]
    fn jxl_members_are_pages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.cbz");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for name in ["v/002.jxl", "v/001.JXL", "v/info.txt"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"x").unwrap();
        }
        zip.finish().unwrap();
        assert_eq!(pages(&path).unwrap(), ["v/001.JXL", "v/002.jxl"]);
    }
}
