//! The Vulkan route (docs/rust-port/VULKAN.md): GPUs no compiled libtorch package covers
//! read with the **Vulkan backend pack** (`<storage>/backends/vulkan-*`, crate
//! `bunko-vulkan`) and its one runtime, ncnn.
//!
//! * Where: with `ocr.backend: auto` only on a GPU no libtorch pack covers ([`covered`],
//!   the installer's rule: a covered card reads in libtorch's formats alone, or on the
//!   CPU when its pack does not start; ncnn is no candidate there and nothing of its is
//!   fetched); with `ocr.backend: vulkan` on every GPU the pack serves.
//! * Per (device, engine) ncnn is used when it loads **and passes the self-test** (the
//!   engine's golden crops read into the golden texts) ([`select`]); otherwise the device
//!   has no Vulkan route and the session's GPU→CPU fallback decides. Verdicts are cached
//!   in `<backends>/vulkan-state.json`, keyed by runtime, pack, driver, device UUID and
//!   model files: a machine tests once per change.
//! * Crash safety: a marker is written before ncnn loads, self-tests and reads its first
//!   batch, and cleared after. A marker left by a process that died demotes ncnn on that
//!   device at the next start.
//! * The first read that fails during a volume demotes ncnn on that device and breaks the
//!   recognizer ([`VulkanRecognizer`]): the session ends with nothing published, and the
//!   next one reads on the CPU.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use bunko_torch::abi::{DeviceEntry, DevicesReport, LoadOptions, PACK_JSON};
use bunko_vlm::crop::{LINE_MARGIN_EM, Quad, SECOND_MARGIN_EM, hayai_line_crops, paddle_quad_crop};
use bunko_vlm::{Bgr, CropSet, Recognizer, RecognizerInfo, Rgb, VlmError, read_flat};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::torch::loader::{Loaded, Pack};

/// `pack.json` `variant` of the Vulkan pack.
pub const VARIANT: &str = "vulkan";
/// hayai-nova's patch budget in the self-test goldens (`vulkan_check golden` reads them
/// at it).
pub const GOLDEN_BUDGET: u32 = 512;
/// Use this pack directory instead of searching the backends directories.
pub const PACK_ENV: &str = "MOKURO_VULKAN_PACK";
/// The verdict cache and crash markers, in the first backends directory.
pub const STATE_FILE: &str = "vulkan-state.json";
/// The pack's runtime: what the host asks `bt_load` for (`LoadOptions.backend`) and what
/// a device's `backends` names when the runtime serves it. A pack from before 0.8.1 also
/// carries WebGPU, which is never asked for.
pub const RUNTIME: &str = "ncnn";

// ---------------------------------------------------------------------------
// Verdicts and crash markers

/// What a runtime proved on a device for an engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub pass: bool,
    pub reason: String,
    pub runtime: String,
    pub engine: String,
    pub device: String,
    /// Unix seconds.
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    key: String,
    runtime: String,
    engine: String,
    device: String,
    stage: String,
    pid: u32,
    /// This process's token (a pid can be reused).
    process: String,
    at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    verdicts: BTreeMap<String, Verdict>,
    #[serde(default)]
    markers: Vec<Marker>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A marker of another process older than this is a crash even where liveness cannot be
/// checked (loads and self-tests take seconds).
const STALE_MARKER_SECS: u64 = 15 * 60;

/// Whether process `pid` exists and has not exited (`None`: cannot tell). The same
/// check as bunko-tray's `discover::pid_alive`.
fn pid_alive(pid: u32) -> Option<bool> {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return Some(false);
        };
        // SAFETY: kill with signal 0 only checks for existence and permission.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return Some(true);
        }
        let err = std::io::Error::last_os_error().raw_os_error();
        Some(err == Some(libc::EPERM))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain Win32 calls on a handle this function owns and closes.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // No such process, or one of another user's that we may not open.
                let err = std::io::Error::last_os_error().raw_os_error();
                return Some(err == Some(ERROR_ACCESS_DENIED as i32));
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            if ok == 0 {
                return None;
            }
            Some(code == STILL_ACTIVE as u32)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

/// The verdict cache and markers of one storage (`<backends>/vulkan-state.json`),
/// shared by the processes using it (each write re-reads the file first).
pub struct VerdictStore {
    path: PathBuf,
    process: String,
    lock: Mutex<()>,
}

impl VerdictStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            process: uuid::Uuid::new_v4().to_string(),
            lock: Mutex::new(()),
        }
    }

    fn read(&self) -> StateFile {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn write(&self, s: &StateFile) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let ok = serde_json::to_vec_pretty(s)
            .ok()
            .is_some_and(|b| std::fs::write(&tmp, b).is_ok());
        if !ok || std::fs::rename(&tmp, &self.path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            warn!("could not write {}", self.path.display());
        }
    }

    fn update<T>(&self, f: impl FnOnce(&mut StateFile) -> T) -> T {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut s = self.read();
        let out = f(&mut s);
        self.write(&s);
        out
    }

    /// Turns markers left by processes that died into failed verdicts; returns them.
    pub fn reap_crashes(&self) -> Vec<Verdict> {
        let me = self.process.clone();
        let t = now();
        self.update(|s| {
            let mut out = Vec::new();
            s.markers.retain(|m| {
                if m.process == me {
                    return true;
                }
                // Another process's marker under this process's pid: that process is gone
                // (on every OS, not only where the pid can be looked up).
                let dead = m.pid == std::process::id()
                    || match pid_alive(m.pid) {
                        Some(alive) => !alive,
                        None => t.saturating_sub(m.at) > STALE_MARKER_SECS,
                    };
                if dead {
                    let v = Verdict {
                        pass: false,
                        reason: format!(
                            "the process stopped while {} was {} (pid {}): a crash in the runtime or the driver",
                            m.runtime, m.stage, m.pid
                        ),
                        runtime: m.runtime.clone(),
                        engine: m.engine.clone(),
                        device: m.device.clone(),
                        at: t,
                    };
                    s.verdicts.insert(m.key.clone(), v.clone());
                    out.push(v);
                }
                !dead
            });
            out
        })
    }

    pub fn verdict(&self, key: &str) -> Option<Verdict> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.read().verdicts.get(key).cloned()
    }

    pub fn record(&self, key: &str, v: Verdict) {
        self.update(|s| {
            s.verdicts.insert(key.to_string(), v);
        });
    }

    /// Every verdict (doctor, the admin panel).
    pub fn all(&self) -> BTreeMap<String, Verdict> {
        let _g = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        self.read().verdicts
    }

    fn mark(&self, key: &str, engine: &str, device: &str, stage: &str) {
        let m = Marker {
            key: key.to_string(),
            runtime: RUNTIME.to_string(),
            engine: engine.to_string(),
            device: device.to_string(),
            stage: stage.to_string(),
            pid: std::process::id(),
            process: self.process.clone(),
            at: now(),
        };
        self.update(|s| {
            s.markers
                .retain(|x| !(x.key == m.key && x.process == m.process));
            s.markers.push(m);
        });
    }

    fn unmark(&self, key: &str) {
        let me = self.process.clone();
        self.update(|s| s.markers.retain(|x| !(x.key == key && x.process == me)));
    }
}

// ---------------------------------------------------------------------------
// Self-test goldens

/// One engine's golden crops and the texts libtorch fp32 reads from them
/// (`vulkan/selftest/<engine>.json`, tools/vulkan_selftest).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Golden {
    pub engine: String,
    pub crops: Vec<GoldenCrop>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoldenCrop {
    pub width: u32,
    pub height: u32,
    /// RGB8 rows, base64.
    pub rgb: String,
    pub text: String,
    /// paddle-manga's token cap for this crop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<u32>,
}

impl Golden {
    pub fn load(path: &Path) -> Result<Golden, String> {
        let s = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&s).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn decoded(&self) -> Result<Vec<(Vec<u8>, u32, u32)>, String> {
        use base64::Engine as _;
        self.crops
            .iter()
            .map(|c| {
                let b = base64::engine::general_purpose::STANDARD
                    .decode(&c.rgb)
                    .map_err(|e| format!("golden crop: {e}"))?;
                if b.len() != (c.width * c.height * 3) as usize {
                    return Err("golden crop: wrong size".into());
                }
                Ok((b, c.width, c.height))
            })
            .collect()
    }

    /// Reads the crops with `reader`; None when every text is the golden one, else what
    /// differs.
    pub fn check(&self, reader: &dyn Reader) -> Result<(), String> {
        let crops = self.decoded()?;
        let raw: Vec<(&[u8], u32, u32)> = crops
            .iter()
            .map(|(b, w, h)| (b.as_slice(), *w, *h))
            .collect();
        let caps: Option<Vec<u32>> = self
            .crops
            .iter()
            .map(|c| c.cap)
            .collect::<Option<Vec<u32>>>();
        let texts = reader.read(&raw, caps.as_deref())?;
        let bad: Vec<String> = self
            .crops
            .iter()
            .zip(&texts)
            .enumerate()
            .filter(|(_, (g, t))| g.text != **t)
            .map(|(i, (g, t))| format!("crop {i}: {t:?} instead of {:?}", g.text))
            .collect();
        if bad.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "self-test: {}/{} crops read differently ({})",
                bad.len(),
                self.crops.len(),
                bad.into_iter().take(3).collect::<Vec<_>>().join("; ")
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Selection

/// A loaded recognizer (the pack's handle; fakes in tests).
pub trait Reader: Send + Sync {
    fn read(
        &self,
        crops: &[(&[u8], u32, u32)],
        caps: Option<&[u32]>,
    ) -> Result<Vec<String>, String>;
    fn batch(&self) -> usize;
}

/// Loads an engine with ncnn (the pack; fakes in tests).
pub trait Loader: Send + Sync {
    fn load(
        &self,
        engine: &str,
        device: &str,
        model_dir: &Path,
        opts: &LoadOptions,
    ) -> Result<Box<dyn Reader>, String>;
}

struct PackReader {
    handle: Loaded,
    batch: usize,
}

impl Reader for PackReader {
    fn read(
        &self,
        crops: &[(&[u8], u32, u32)],
        caps: Option<&[u32]>,
    ) -> Result<Vec<String>, String> {
        self.handle.read(crops, caps)
    }

    fn batch(&self) -> usize {
        self.batch
    }
}

impl Loader for Pack {
    fn load(
        &self,
        engine: &str,
        device: &str,
        model_dir: &Path,
        opts: &LoadOptions,
    ) -> Result<Box<dyn Reader>, String> {
        let mut o = opts.clone();
        o.backend = Some(RUNTIME.to_string());
        let handle = Pack::load(self, engine, model_dir, "fp32", device, &o)?;
        let li = handle.info()?;
        info!(
            "{engine} on {device} with {RUNTIME} ({}) loaded in {:.1}s",
            li.torch, li.load_seconds
        );
        Ok(Box::new(PackReader {
            handle,
            batch: li.batch as usize,
        }))
    }
}

/// ncnn for a (device, engine): where its graphs are and its verdict's key.
#[derive(Clone, Debug)]
pub struct Candidate {
    /// ncnn's graphs of the engine; None when they are not here.
    pub model_dir: Option<PathBuf>,
    /// The verdict cache key ([`verdict_key`]).
    pub key: String,
}

/// The cache key of ncnn's verdict: runtime, pack, driver, device UUID, engine and a
/// fingerprint of the model files (sizes and modification times).
pub fn verdict_key(
    pack: &str,
    dev: &DeviceEntry,
    engine: &str,
    model_dir: Option<&Path>,
) -> String {
    let mut files: Vec<(String, u64, u64)> = Vec::new();
    if let Some(d) = model_dir
        && let Ok(rd) = std::fs::read_dir(d)
    {
        for e in rd.flatten() {
            // Follow links (a development models directory links the graphs in).
            if let Ok(m) = std::fs::metadata(e.path()) {
                let t = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                files.push((e.file_name().to_string_lossy().into_owned(), m.len(), t));
            }
        }
    }
    files.sort();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (n, s, t) in &files {
        for b in n.bytes().chain(s.to_le_bytes()).chain(t.to_le_bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
    }
    format!(
        "{RUNTIME}|{pack}|{}|{}|{engine}|{h:016x}",
        dev.driver.as_deref().unwrap_or(""),
        dev.uuid.as_deref().unwrap_or(&dev.id)
    )
}

/// ncnn on `device` for `engine`, when its files are here, it has no failed verdict, it
/// loads and it passes the self-test (unless it passed before under the same key).
/// `Err`: why not.
#[allow(clippy::too_many_arguments)]
pub fn select(
    loader: &dyn Loader,
    store: &VerdictStore,
    c: &Candidate,
    engine: &str,
    device: &DeviceEntry,
    pack_device: &str,
    opts: &LoadOptions,
    golden: Option<&Golden>,
) -> Result<Box<dyn Reader>, String> {
    let Some(dir) = &c.model_dir else {
        return Err(format!("its {engine} files are not here"));
    };
    let cached = store.verdict(&c.key);
    if let Some(v) = cached.as_ref().filter(|v| !v.pass) {
        return Err(v.reason.clone());
    }
    let fail = |reason: String| {
        store.record(
            &c.key,
            Verdict {
                pass: false,
                reason: reason.clone(),
                runtime: RUNTIME.to_string(),
                engine: engine.to_string(),
                device: device.name.clone(),
                at: now(),
            },
        );
        reason
    };
    // The goldens are read at GOLDEN_BUDGET: a recognizer for another patch budget is
    // self-tested by a load at that budget first (the verdict is ncnn's on this device,
    // whatever the budget).
    let golden_opts = opts
        .patch_budget
        .filter(|&b| b != GOLDEN_BUDGET)
        .map(|_| LoadOptions {
            patch_budget: Some(GOLDEN_BUDGET),
            ..opts.clone()
        });
    let pass = |g: &Golden| {
        store.record(
            &c.key,
            Verdict {
                pass: true,
                reason: format!("self-test passed ({} crops)", g.crops.len()),
                runtime: RUNTIME.to_string(),
                engine: engine.to_string(),
                device: device.name.clone(),
                at: now(),
            },
        );
    };
    if cached.is_none()
        && let (Some(g), Some(gopts)) = (golden, &golden_opts)
    {
        store.mark(&c.key, engine, &device.name, "self-testing");
        let checked = loader
            .load(engine, pack_device, dir, gopts)
            .map_err(|e| format!("could not load: {e}"))
            .and_then(|r| g.check(r.as_ref()));
        if let Err(e) = checked {
            store.unmark(&c.key);
            return Err(fail(e));
        }
        pass(g);
    }
    store.mark(&c.key, engine, &device.name, "loading");
    let reader = match loader.load(engine, pack_device, dir, opts) {
        Ok(r) => r,
        Err(e) => {
            store.unmark(&c.key);
            // A pack from before 0.8.0 reads hayai-nova at patch budget 512 only: the
            // pack is to update, ncnn is fine on this device (no verdict).
            return Err(if crate::torch::is_pack_budget_refusal(&e) {
                format!("could not load: {e}")
            } else {
                fail(format!("could not load: {e}"))
            });
        }
    };
    if cached.is_none() {
        match golden {
            Some(g) if golden_opts.is_none() => {
                store.mark(&c.key, engine, &device.name, "self-testing");
                if let Err(e) = g.check(reader.as_ref()) {
                    store.unmark(&c.key);
                    return Err(fail(e));
                }
                pass(g);
            }
            Some(_) => {} // self-tested above, at GOLDEN_BUDGET
            None => warn!(
                "{engine} on {} with {RUNTIME}: no self-test file, not verified",
                device.name
            ),
        }
    }
    // A clean open leaves no marker: the first read puts one up (`VulkanRecognizer`).
    store.unmark(&c.key);
    Ok(reader)
}

/// Demote ncnn on a device (a read failed during a volume).
pub fn demote(store: &VerdictStore, key: &str, engine: &str, device: &str, why: &str) {
    store.unmark(key);
    store.record(
        key,
        Verdict {
            pass: false,
            reason: format!("failed while reading: {why}"),
            runtime: RUNTIME.to_string(),
            engine: engine.to_string(),
            device: device.to_string(),
            at: now(),
        },
    );
}

// ---------------------------------------------------------------------------
// The report (doctor, the admin panel)

/// The Vulkan route on this machine ([`crate::EnginePipeline::vulkan_report`]).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Report {
    /// `benchmark` (ocr.backend auto), `pinned` (vulkan) or `off`.
    pub mode: &'static str,
    /// The pack's folder and runtimes, when it is open.
    pub pack: Option<String>,
    /// Why there is no pack (not installed, failed to open).
    pub error: Option<String>,
    pub warnings: Vec<String>,
    /// Devices where a crash demoted ncnn at this start.
    pub crashes: Vec<Verdict>,
    pub devices: Vec<DeviceReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DeviceReport {
    /// The catalog id (`gpu:<n>`).
    pub id: String,
    pub name: String,
    pub driver: String,
    /// Mesa's RADV (the AMD route was measured on it).
    pub radv: bool,
    pub runtimes: Vec<RuntimeStatus>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RuntimeStatus {
    pub runtime: String,
    pub engine: &'static str,
    /// `candidate` (ncnn reads there) or `skipped`.
    pub status: &'static str,
    pub reason: String,
}

// ---------------------------------------------------------------------------
// The pack in this process

/// The opened Vulkan pack and what it reported.
pub struct VulkanBackend {
    pub pack: Arc<Pack>,
    pub report: DevicesReport,
    pub store: Arc<VerdictStore>,
    /// Crashes found at start (markers of dead processes), for the log and doctor.
    pub crashes: Vec<Verdict>,
    loaded: Mutex<HashMap<(String, String, u32), Weak<VulkanRecognizer>>>,
}

static BACKEND: Mutex<Option<Result<Arc<VulkanBackend>, String>>> = Mutex::new(None);

/// Installed Vulkan packs in the directories, the first directory's first.
pub fn discover(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for d in dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .filter(|p| p.join(PACK_JSON).is_file())
            .filter(|p| crate::torch::loader::read_manifest(p).is_ok_and(|m| m.variant == VARIANT))
            .collect();
        found.sort();
        found.reverse();
        for p in found {
            if !out.contains(&p) {
                out.push(p);
            }
        }
    }
    out
}

/// The process's Vulkan pack (opened on first use, like the libtorch pack).
pub fn backend_in(dirs: &[PathBuf]) -> Result<Arc<VulkanBackend>, String> {
    let mut slot = BACKEND.lock().unwrap_or_else(|e| e.into_inner());
    slot.get_or_insert_with(|| open(dirs)).clone()
}

/// The pack if [`backend_in`] opened it already.
pub fn backend_if_open() -> Option<Arc<VulkanBackend>> {
    BACKEND
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|r| r.as_ref().ok().cloned())
}

/// Let the next call look for a pack again after a failure (installed meanwhile).
pub fn forget_failure() -> bool {
    let mut slot = BACKEND.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_ref() {
        Some(Ok(_)) => false,
        _ => {
            *slot = None;
            true
        }
    }
}

/// The pack's `bv_shutdown`, run from an exit handler of this executable: it tears the
/// runtimes down while the Vulkan driver is still loaded (on Windows the operating system
/// unloads the driver before the pack, whose static destructors then crash the exiting
/// process with 0xC0000005).
static SHUTDOWN: std::sync::OnceLock<extern "C" fn()> = std::sync::OnceLock::new();

extern "C" fn shutdown_at_exit() {
    shutdown();
}

/// Tear the Vulkan pack's runtimes down now when the pack was opened (idempotent): what
/// a process calls before `std::process::exit` (which skips C exit handlers on Windows).
pub fn shutdown() {
    if let Some(f) = SHUTDOWN.get() {
        f();
    }
}

fn register_shutdown(pack: &Pack) {
    let Some(sym) = pack.optional_symbol(b"bv_shutdown\0") else {
        return;
    };
    // SAFETY: `bv_shutdown` is `extern "C" fn()` in every pack that exports it.
    let f = unsafe { std::mem::transmute::<*const std::ffi::c_void, extern "C" fn()>(sym) };
    if SHUTDOWN.set(f).is_ok() {
        unsafe extern "C" {
            fn atexit(cb: extern "C" fn()) -> std::ffi::c_int;
        }
        // SAFETY: registers a static function with this executable's C runtime; it runs
        // before libraries are unloaded (last registered, first run: after the driver's
        // own handler was registered at the pack's start-up).
        unsafe { atexit(shutdown_at_exit) };
    }
}

fn open(dirs: &[PathBuf]) -> Result<Arc<VulkanBackend>, String> {
    let candidates = match std::env::var_os(PACK_ENV).filter(|v| !v.is_empty()) {
        Some(p) => vec![PathBuf::from(p)],
        None => discover(dirs),
    };
    if candidates.is_empty() {
        return Err("no Vulkan backend pack installed".into());
    }
    let state_dir = dirs.first().cloned().unwrap_or_else(|| PathBuf::from("."));
    let mut errors = Vec::new();
    for dir in candidates {
        match Pack::open(&dir, false).and_then(|p| {
            p.devices()
                .map(|r| (p, r))
                .map_err(crate::torch::PackLoadError::Init)
        }) {
            Ok((pack, report)) => {
                register_shutdown(&pack);
                for w in &report.warnings {
                    warn!("Vulkan backend: {w}");
                }
                let store = Arc::new(VerdictStore::new(state_dir.join(STATE_FILE)));
                let crashes = store.reap_crashes();
                for c in &crashes {
                    warn!(
                        "Vulkan backend: {} on {} demoted for {}: {}",
                        c.runtime, c.device, c.engine, c.reason
                    );
                }
                info!(
                    "Vulkan backend ({}) from {}: {}",
                    report.torch,
                    dir.display(),
                    report
                        .devices
                        .iter()
                        .map(|d| format!("{} {} [{}]", d.id, d.name, d.backends.join(",")))
                        .collect::<Vec<_>>()
                        .join("; ")
                );
                return Ok(Arc::new(VulkanBackend {
                    pack: Arc::new(pack),
                    report,
                    store,
                    crashes,
                    loaded: Mutex::new(HashMap::new()),
                }));
            }
            Err(e) => errors.push(e.to_string()),
        }
    }
    Err(errors.join("; "))
}

impl VulkanBackend {
    /// The pack's GPUs this host reads with under `backend`: with `auto` each one no
    /// libtorch pack covers ([`covered`]: on a covered card libtorch's formats are the only
    /// ones, and the CPU reads when its pack does not start), with `vulkan` every one (the
    /// libtorch GPUs are not used then); none otherwise.
    pub fn gpus(&self, backend: crate::Backend, torch: &[DeviceEntry]) -> Vec<DeviceEntry> {
        if !matches!(backend, crate::Backend::Auto | crate::Backend::Vulkan) {
            return Vec::new();
        }
        self.report
            .devices
            .iter()
            .filter(|d| {
                backend == crate::Backend::Vulkan
                    || !covered(d, torch, bunko_torch::abi::kfd_gfx_for_pci)
            })
            .cloned()
            .collect()
    }

    /// ncnn for `engine` on `dev`, when the pack's ncnn serves the device (`model_dir` is
    /// where its graphs are).
    pub fn candidate(
        &self,
        engine: &str,
        dev: &DeviceEntry,
        golden: Option<&Path>,
        model_dir: Option<PathBuf>,
    ) -> Option<Candidate> {
        if !dev.backends.iter().any(|b| b == RUNTIME) {
            return None;
        }
        // The goldens are part of what a verdict proved: new goldens, new tests.
        let pack = format!(
            "{}@{}@{}",
            self.pack.manifest.bunko_version,
            pack_stamp(&self.pack.dir),
            golden.map(file_stamp).unwrap_or_default()
        );
        Some(Candidate {
            key: verdict_key(&pack, dev, engine, model_dir.as_deref()),
            model_dir,
        })
    }

    /// The shared recognizer of `engine` on pack device `dev` (self-testing ncnn there),
    /// kept while anyone holds it.
    #[allow(clippy::too_many_arguments)]
    pub fn recognizer(
        self: &Arc<Self>,
        engine: &'static str,
        dev: &DeviceEntry,
        candidate: Candidate,
        opts: LoadOptions,
        golden: Option<Golden>,
        info: RecognizerInfo,
    ) -> Result<Arc<VulkanRecognizer>, String> {
        let budget = opts.patch_budget.unwrap_or(0);
        let k = (engine.to_string(), dev.id.clone(), budget);
        let mut map = self.loaded.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = map.get(&k).and_then(Weak::upgrade) {
            return Ok(r);
        }
        let r = Arc::new(VulkanRecognizer::start(
            self.pack.as_ref(),
            self.store.clone(),
            engine,
            dev,
            candidate,
            opts,
            golden.as_ref(),
            info,
        )?);
        map.retain(|_, w| w.strong_count() > 0);
        map.insert(k, Arc::downgrade(&r));
        Ok(r)
    }
}

/// Whether a libtorch GPU pack covers the pack's GPU `d`, by the installer's rule
/// (`bunko_core::gpu_packs`), whether or not that pack started: an NVIDIA card whose
/// driver (as the Vulkan driver reports it) is new enough for CUDA 13; an AMD card whose
/// architecture the ROCm pack carries, its `gfx` from the KFD topology (`kfd_gfx`, by PCI
/// address), else from libtorch's entry for the same PCI address in `torch`. Any other
/// card (Intel, an AMD card without a known `gfx`, NVIDIA without its own driver) is not.
pub fn covered(
    d: &DeviceEntry,
    torch: &[DeviceEntry],
    kfd_gfx: impl Fn(&str) -> Option<String>,
) -> bool {
    use bunko_core::gpu_packs::{driver_ok, rocm_covers};
    let vendor = d.arch.split(':').next().unwrap_or("");
    match vendor {
        "10de" => d.driver.as_deref().is_some_and(|drv| {
            let mut words = drv.split_whitespace();
            words
                .next()
                .is_some_and(|w| w.eq_ignore_ascii_case("nvidia"))
                && words
                    .next()
                    .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()) && driver_ok(v))
        }),
        "1002" => {
            let Some(pci) = d.pci.as_deref() else {
                return false;
            };
            kfd_gfx(pci)
                .or_else(|| {
                    torch
                        .iter()
                        .find(|t| t.kind != "cpu" && t.pci.as_deref() == Some(pci))
                        .map(|t| t.arch.clone())
                })
                .is_some_and(|gfx| rocm_covers(&gfx))
        }
        _ => false,
    }
}

/// A pack's identity beyond its release: `pack.json`'s size and modification time (a
/// development pack rebuilt in place gets new verdicts).
fn pack_stamp(dir: &Path) -> String {
    file_stamp(&dir.join(PACK_JSON))
}

/// `<size>-<mtime>` of a file (empty when it is not there).
fn file_stamp(path: &Path) -> String {
    std::fs::metadata(path)
        .ok()
        .map(|m| {
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            format!("{}-{t}", m.len())
        })
        .unwrap_or_default()
}

/// A recognizer on a Vulkan GPU: reads with ncnn. The first read that fails demotes ncnn
/// on the device and breaks the recognizer: that read and every later one return the
/// error, and the session ends ([`Recognizer::broken`]) with nothing published; the next
/// session reads on the CPU.
pub struct VulkanRecognizer {
    store: Arc<VerdictStore>,
    engine: &'static str,
    dev: DeviceEntry,
    info: RecognizerInfo,
    reader: Box<dyn Reader>,
    key: String,
    /// No read has started yet: the first one runs under the crash marker.
    first: AtomicBool,
    /// Why a read failed (set once).
    broken: Mutex<Option<String>>,
}

impl VulkanRecognizer {
    /// Load ncnn for `candidate` with `loader`, self-test it and wrap it (what
    /// [`VulkanBackend::recognizer`] does with the pack).
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        loader: &dyn Loader,
        store: Arc<VerdictStore>,
        engine: &'static str,
        dev: &DeviceEntry,
        candidate: Candidate,
        opts: LoadOptions,
        golden: Option<&Golden>,
        info: RecognizerInfo,
    ) -> Result<VulkanRecognizer, String> {
        let reader = select(
            loader, &store, &candidate, engine, dev, &dev.id, &opts, golden,
        )
        .map_err(|why| format!("{RUNTIME} does not run {engine} on {}: {why}", dev.name))?;
        info!("{engine} on {} reads with {RUNTIME}", dev.name);
        Ok(VulkanRecognizer {
            store,
            engine,
            dev: dev.clone(),
            info,
            reader,
            key: candidate.key,
            first: AtomicBool::new(true),
            broken: Mutex::new(None),
        })
    }

    fn read_crops(&self, crops: &[&Rgb], caps: Option<&[u32]>) -> Result<Vec<String>, VlmError> {
        if let Some(why) = self.broken() {
            return Err(VlmError::Runtime(why));
        }
        let raw: Vec<(&[u8], u32, u32)> = crops
            .iter()
            .map(|c| (c.data.as_slice(), c.width as u32, c.height as u32))
            .collect();
        let first = self.first.swap(false, Ordering::AcqRel);
        if first {
            self.store.mark(
                &self.key,
                self.engine,
                &self.dev.name,
                "reading its first batch",
            );
        }
        match self.reader.read(&raw, caps) {
            Ok(t) => {
                if first {
                    self.store.unmark(&self.key);
                }
                Ok(t)
            }
            Err(e) => {
                let why = format!(
                    "{} on {} with {RUNTIME} failed while reading ({e}): {RUNTIME} is demoted there, the next session reads on the CPU",
                    self.engine, self.dev.name
                );
                let mut broken = self.broken.lock().unwrap_or_else(|p| p.into_inner());
                if broken.is_none() {
                    warn!("{why}");
                    demote(&self.store, &self.key, self.engine, &self.dev.name, &e);
                    *broken = Some(why.clone());
                }
                Err(VlmError::Runtime(why))
            }
        }
    }
}

impl Recognizer for VulkanRecognizer {
    fn info(&self) -> &RecognizerInfo {
        &self.info
    }

    fn crop(&self, page: &Bgr, quad: &Quad, vertical: bool) -> CropSet {
        if self.engine == crate::models::PADDLE {
            CropSet::one(paddle_quad_crop(page, quad, LINE_MARGIN_EM))
        } else {
            CropSet {
                crops: hayai_line_crops(page, quad, vertical),
            }
        }
    }

    fn second_crop(&self, page: &Bgr, quad: &Quad, _vertical: bool) -> Option<CropSet> {
        (self.engine == crate::models::PADDLE)
            .then(|| CropSet::one(paddle_quad_crop(page, quad, SECOND_MARGIN_EM)))
    }

    fn broken(&self) -> Option<String> {
        self.broken
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn read(&self, lines: &[CropSet], caps: Option<&[u32]>) -> Result<Vec<String>, VlmError> {
        let paddle = self.engine == crate::models::PADDLE;
        read_flat(lines, caps, self.info.default_max_tokens, |crops, caps| {
            self.read_crops(crops, paddle.then_some(caps))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A runtime that reads every crop as `text` (or fails), counting loads and reads.
    struct Fake {
        text: String,
        load_err: Option<String>,
        read_err_after: Option<usize>,
        /// The process dies in this read and later ones (a driver crash: a panic here).
        read_dies_after: Option<usize>,
        /// A pack from before 0.8.0: hayai-nova at patch budget 512 only (its text).
        budget_512_only: bool,
        loads: AtomicUsize,
        /// The patch budget of every load.
        budgets: Mutex<Vec<Option<u32>>>,
        reads: Arc<AtomicUsize>,
    }

    impl Fake {
        fn new(text: &str) -> Arc<Fake> {
            Arc::new(Fake {
                text: text.into(),
                load_err: None,
                read_err_after: None,
                read_dies_after: None,
                budget_512_only: false,
                loads: AtomicUsize::new(0),
                budgets: Mutex::new(Vec::new()),
                reads: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    struct FakeReader {
        text: String,
        fail_after: Option<usize>,
        dies_after: Option<usize>,
        reads: Arc<AtomicUsize>,
    }

    impl Reader for FakeReader {
        fn read(
            &self,
            crops: &[(&[u8], u32, u32)],
            _caps: Option<&[u32]>,
        ) -> Result<Vec<String>, String> {
            let n = self.reads.fetch_add(1, Ordering::SeqCst);
            if self.dies_after.is_some_and(|f| n >= f) {
                panic!("the driver crashed");
            }
            if self.fail_after.is_some_and(|f| n >= f) {
                return Err("VK_ERROR_DEVICE_LOST".into());
            }
            Ok(vec![self.text.clone(); crops.len()])
        }

        fn batch(&self) -> usize {
            16
        }
    }

    /// The pack's ncnn, faked.
    struct Ncnn(Arc<Fake>);

    impl Loader for Ncnn {
        fn load(
            &self,
            _engine: &str,
            _device: &str,
            _model_dir: &Path,
            opts: &LoadOptions,
        ) -> Result<Box<dyn Reader>, String> {
            assert!(
                opts.backend.is_none(),
                "the pack sets the backend, not the caller"
            );
            let f = &self.0;
            f.loads.fetch_add(1, Ordering::SeqCst);
            f.budgets.lock().unwrap().push(opts.patch_budget);
            if let Some(e) = &f.load_err {
                return Err(e.clone());
            }
            if let Some(b) = opts.patch_budget.filter(|&b| f.budget_512_only && b != 512) {
                return Err(format!(
                    "hayai-nova's ncnn graphs read patch budget 512, not {b}"
                ));
            }
            Ok(Box::new(FakeReader {
                text: f.text.clone(),
                fail_after: f.read_err_after,
                dies_after: f.read_dies_after,
                reads: f.reads.clone(),
            }))
        }
    }

    fn golden(text: &str) -> Golden {
        use base64::Engine as _;
        Golden {
            engine: "hayai-nova".into(),
            crops: vec![GoldenCrop {
                width: 2,
                height: 1,
                rgb: base64::engine::general_purpose::STANDARD.encode([0u8; 6]),
                text: text.into(),
                cap: None,
            }],
        }
    }

    fn dev() -> DeviceEntry {
        DeviceEntry {
            id: "gpu:0".into(),
            kind: "vulkan".into(),
            name: "AMD Radeon RX 580 (RADV POLARIS10)".into(),
            arch: "1002:67df".into(),
            driver: Some("radv Mesa 25.2".into()),
            uuid: Some("00000000030000000000000000000000".into()),
            backends: vec!["ncnn".into()],
            formats: vec!["fp32".into()],
            ..Default::default()
        }
    }

    fn cand(dir: &Path) -> Candidate {
        Candidate {
            model_dir: Some(dir.to_path_buf()),
            key: verdict_key("pack", &dev(), "hayai-nova", Some(dir)),
        }
    }

    fn pick_at(
        f: &Arc<Fake>,
        store: &VerdictStore,
        c: &Candidate,
        g: Option<&Golden>,
        budget: Option<u32>,
    ) -> Result<Box<dyn Reader>, String> {
        let opts = LoadOptions {
            patch_budget: budget,
            ..Default::default()
        };
        select(
            &Ncnn(f.clone()),
            store,
            c,
            "hayai-nova",
            &dev(),
            "gpu:0",
            &opts,
            g,
        )
    }

    fn pick(
        f: &Arc<Fake>,
        store: &VerdictStore,
        c: &Candidate,
        g: Option<&Golden>,
    ) -> Result<Box<dyn Reader>, String> {
        pick_at(f, store, c, g, None)
    }

    fn info() -> RecognizerInfo {
        crate::torch::recognizer_info(
            "hayai-nova",
            bunko_vlm::Precision::Fp32,
            bunko_vlm::Device::Gpu(0),
            16,
            512,
        )
    }

    #[test]
    fn ncnn_that_passes_its_self_test_is_used_and_remembered() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VerdictStore::new(tmp.path().join(STATE_FILE));
        let ncnn = Fake::new("こんにちは");
        let c = cand(tmp.path());
        let g = golden("こんにちは");
        pick(&ncnn, &store, &c, Some(&g)).unwrap();
        assert_eq!(ncnn.reads.load(Ordering::SeqCst), 1, "self-tested once");
        let v = store.verdict(&c.key).unwrap();
        assert!(v.pass && v.runtime == "ncnn", "{v:?}");
        assert!(c.key.starts_with("ncnn|"), "the key format is unchanged");
        // Again (a new session): no second self-test under the same key.
        pick(&ncnn, &store, &c, Some(&g)).unwrap();
        assert_eq!(ncnn.reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_self_test_mismatch_leaves_the_device_without_vulkan_until_the_key_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VerdictStore::new(tmp.path().join(STATE_FILE));
        let ncnn = Fake::new("");
        let c = cand(tmp.path());
        let g = golden("おはよう");
        let err = pick(&ncnn, &store, &c, Some(&g)).err().unwrap();
        assert!(err.contains("self-test: 1/1 crops"), "{err}");
        let v = store.verdict(&c.key).unwrap();
        assert!(
            !v.pass && v.reason.contains("self-test: 1/1 crops"),
            "{v:?}"
        );
        // ncnn is not loaded again: the stored verdict answers.
        let again = pick(&ncnn, &store, &c, Some(&g)).err().unwrap();
        assert_eq!(again, v.reason);
        assert_eq!(ncnn.loads.load(Ordering::SeqCst), 1);
        // ... until something under the key changes (a driver update: a new key).
        let mut d = dev();
        d.driver = Some("radv Mesa 25.3".into());
        let k = verdict_key("pack", &d, "hayai-nova", Some(tmp.path()));
        assert_ne!(k, c.key);
        assert!(store.verdict(&k).is_none());
    }

    #[test]
    fn a_load_failure_says_why_and_missing_files_are_no_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VerdictStore::new(tmp.path().join(STATE_FILE));
        let ncnn = Arc::new(Fake {
            load_err: Some("vkCreateDevice failed".into()),
            ..Arc::into_inner(Fake::new("x")).unwrap()
        });
        let mut c = cand(tmp.path());
        let err = pick(&ncnn, &store, &c, Some(&golden("right")))
            .err()
            .unwrap();
        assert!(err.starts_with("could not load: vkCreateDevice"), "{err}");
        assert!(!store.verdict(&c.key).unwrap().pass);
        // Missing files are a reason too, not a verdict.
        c.model_dir = None;
        c.key = "other".into();
        let err = pick(&ncnn, &store, &c, None).err().unwrap();
        assert!(err.contains("files are not here"), "{err}");
        assert!(store.verdict("other").is_none());
    }

    /// The goldens are read at 512: a recognizer for another budget self-tests a load at
    /// 512 once, then reads with its own; the verdict serves every budget.
    #[test]
    fn another_patch_budget_self_tests_at_the_goldens_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VerdictStore::new(tmp.path().join(STATE_FILE));
        let ncnn = Fake::new("こんにちは");
        let c = cand(tmp.path());
        let g = golden("こんにちは");
        pick_at(&ncnn, &store, &c, Some(&g), Some(256)).unwrap();
        assert_eq!(
            *ncnn.budgets.lock().unwrap(),
            vec![Some(GOLDEN_BUDGET), Some(256)]
        );
        assert_eq!(ncnn.reads.load(Ordering::SeqCst), 1, "self-tested once");
        assert!(store.verdict(&c.key).unwrap().pass);
        // Then 384, and 512 itself: one load each, no second self-test.
        pick_at(&ncnn, &store, &c, Some(&g), Some(384)).unwrap();
        pick_at(&ncnn, &store, &c, Some(&g), Some(512)).unwrap();
        assert_eq!(
            *ncnn.budgets.lock().unwrap(),
            vec![Some(512), Some(256), Some(384), Some(512)]
        );
        assert_eq!(ncnn.reads.load(Ordering::SeqCst), 1);
    }

    /// A pack from before 0.8.0 refuses budgets other than 512: a reason, never a verdict
    /// against ncnn (it still reads 512 on this device).
    #[test]
    fn an_old_packs_budget_refusal_is_no_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let store = VerdictStore::new(tmp.path().join(STATE_FILE));
        let ncnn = Arc::new(Fake {
            budget_512_only: true,
            ..Arc::into_inner(Fake::new("right")).unwrap()
        });
        let c = cand(tmp.path());
        let g = golden("right");
        let err = pick_at(&ncnn, &store, &c, Some(&g), Some(256))
            .err()
            .unwrap();
        assert!(
            err.starts_with("could not load: hayai-nova's ncnn graphs read patch budget"),
            "{err}"
        );
        assert!(crate::torch::is_pack_budget_refusal(&err));
        // The self-test at 512 passed; the refusal recorded nothing against ncnn.
        assert!(store.verdict(&c.key).unwrap().pass);
        pick_at(&ncnn, &store, &c, Some(&g), Some(512)).unwrap();
    }

    #[test]
    fn pid_alive_tells_a_running_process_from_an_exited_one() {
        assert_eq!(pid_alive(std::process::id()), Some(true));
        let mut child = if cfg!(windows) {
            std::process::Command::new("cmd")
                .args(["/C", "exit"])
                .spawn()
        } else {
            std::process::Command::new("true").spawn()
        }
        .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // Reaped (and its handle closed by `wait` on Windows): the pid is gone.
        drop(child);
        assert_eq!(pid_alive(pid), Some(false));
    }

    /// The recognizer of `ncnn` on `dev()` (self-tested against `golden("a")`).
    fn start(
        ncnn: &Arc<Fake>,
        store: &Arc<VerdictStore>,
        c: &Candidate,
    ) -> Result<VulkanRecognizer, String> {
        VulkanRecognizer::start(
            &Ncnn(ncnn.clone()),
            store.clone(),
            "hayai-nova",
            &dev(),
            c.clone(),
            LoadOptions::default(),
            Some(&golden("a")),
            info(),
        )
    }

    fn two_lines() -> Vec<CropSet> {
        let crop = Rgb::from_raw(2, 1, vec![0; 6]).unwrap();
        vec![CropSet::one(crop.clone()), CropSet::one(crop)]
    }

    /// A process that died in ncnn's first read (a driver crash) left the marker: the
    /// next start demotes ncnn on the device, and it is not loaded again.
    #[test]
    fn a_crash_in_the_first_read_demotes_ncnn_at_the_next_start() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(STATE_FILE);
        let c = cand(tmp.path());
        {
            let store = Arc::new(VerdictStore::new(path.clone()));
            // Read 0 is the self-test; the process dies in read 1, the first page's.
            let ncnn = Arc::new(Fake {
                read_dies_after: Some(1),
                ..Arc::into_inner(Fake::new("a")).unwrap()
            });
            let r = start(&ncnn, &store, &c).unwrap();
            let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = r.read(&two_lines(), None);
            }));
            assert!(died.is_err());
            assert!(store.reap_crashes().is_empty(), "its own markers are live");
        }
        // The next process (a new token; on Linux the old pid is checked).
        let store = Arc::new(VerdictStore::new(path));
        let crashed = store.reap_crashes();
        assert_eq!(crashed.len(), 1, "{crashed:?}");
        assert!(crashed[0].reason.contains("reading its first batch"));
        assert_eq!(crashed[0].runtime, "ncnn");
        let ncnn = Fake::new("a");
        let err = pick(&ncnn, &store, &c, Some(&golden("a"))).err().unwrap();
        assert!(err.contains("reading its first batch"), "{err}");
        assert_eq!(ncnn.loads.load(Ordering::SeqCst), 0, "not loaded again");
        assert!(store.reap_crashes().is_empty(), "reaped once");
    }

    /// Review I3: a process that opens ncnn and closes again without reading (the
    /// installer's start-up check) leaves no marker, so the next start finds nothing to
    /// demote: the passed self-test stands.
    #[test]
    fn a_clean_open_and_close_leaves_no_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(STATE_FILE);
        let c = cand(tmp.path());
        {
            let store = Arc::new(VerdictStore::new(path.clone()));
            drop(start(&Fake::new("a"), &store, &c).unwrap());
        }
        let store = Arc::new(VerdictStore::new(path));
        assert!(store.reap_crashes().is_empty());
        assert!(store.verdict(&c.key).unwrap().pass);
        start(&Fake::new("a"), &store, &c).unwrap();
    }

    /// Review C1: the first read that fails, whether the first of the session or a
    /// later one, demotes ncnn on the device and breaks the recognizer: every read after
    /// it fails without touching the GPU, the session sees `broken()` and ends, and the
    /// next session's recognizer does not start on the device (it opens on the CPU).
    #[test]
    fn a_failed_read_breaks_the_recognizer_and_the_next_open_skips_ncnn() {
        for ok_reads in [0, 1] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(VerdictStore::new(tmp.path().join(STATE_FILE)));
            // Read 0 is the self-test; then `ok_reads` pages read before the device is lost.
            let ncnn = Arc::new(Fake {
                read_err_after: Some(1 + ok_reads),
                ..Arc::into_inner(Fake::new("a")).unwrap()
            });
            let c = cand(tmp.path());
            let r = start(&ncnn, &store, &c).unwrap();
            assert_eq!(r.broken(), None);
            for _ in 0..ok_reads {
                assert_eq!(r.read(&two_lines(), None).unwrap(), vec!["a", "a"]);
            }
            let err = r.read(&two_lines(), None).err().unwrap().to_string();
            assert!(err.contains("VK_ERROR_DEVICE_LOST"), "{err}");
            let why = r.broken().expect("broken after a failed read");
            assert!(why.contains("VK_ERROR_DEVICE_LOST"), "{why}");
            // Later reads fail at once, without the GPU.
            let reads = ncnn.reads.load(Ordering::SeqCst);
            assert!(r.read(&two_lines(), None).is_err());
            assert_eq!(ncnn.reads.load(Ordering::SeqCst), reads);
            let v = store.verdict(&c.key).unwrap();
            assert!(
                !v.pass && v.reason.contains("VK_ERROR_DEVICE_LOST"),
                "{v:?}"
            );
            let file = std::fs::read_to_string(tmp.path().join(STATE_FILE)).unwrap();
            assert!(!file.contains("first batch"), "no marker left: {file}");
            assert_eq!(ncnn.loads.load(Ordering::SeqCst), 1, "no reload");
            assert!(
                start(&ncnn, &store, &c).is_err(),
                "the next open skips ncnn"
            );
        }
    }

    fn gpu(arch: &str, driver: &str, pci: Option<&str>) -> DeviceEntry {
        DeviceEntry {
            id: "gpu:0".into(),
            kind: "vulkan".into(),
            arch: arch.into(),
            driver: Some(driver.into()),
            pci: pci.map(str::to_string),
            backends: vec!["ncnn".into()],
            ..Default::default()
        }
    }

    fn torch_gpu(arch: &str, pci: &str) -> DeviceEntry {
        DeviceEntry {
            id: "gpu:0".into(),
            kind: "rocm".into(),
            arch: arch.into(),
            pci: Some(pci.into()),
            ..Default::default()
        }
    }

    /// Review I6/I7: "covered" is the installer's rule, not "libtorch listed the card".
    /// A covered card stays libtorch's (the CPU reads if its pack did not start); an AMD
    /// card the ROCm pack has nothing for is ncnn's even when HIP lists it.
    #[test]
    fn covered_is_the_installers_rule_not_libtorchs_list() {
        let cpu_only = [DeviceEntry {
            id: "cpu".into(),
            kind: "cpu".into(),
            ..Default::default()
        }];
        let no_kfd = |_: &str| None;
        // NVIDIA with a CUDA 13 driver, its pack not started (a CPU-only report): covered.
        let rtx = gpu("10de:2786", "NVIDIA 580.95.05", Some("0000:01:00.0"));
        assert!(covered(&rtx, &cpu_only, no_kfd));
        // ... also without a PCI address.
        assert!(covered(
            &gpu("10de:2786", "NVIDIA 590.44.01", None),
            &[],
            no_kfd
        ));
        // A driver too old for CUDA 13, or no NVIDIA driver (NVK): not covered.
        assert!(!covered(
            &gpu("10de:2786", "NVIDIA 550.54.14", None),
            &[],
            no_kfd
        ));
        assert!(!covered(
            &gpu("10de:2786", "NVK Mesa 25.2", None),
            &[],
            no_kfd
        ));
        // AMD: the architecture from the KFD topology, the ROCm pack not started.
        let pci = "0000:03:00.0";
        let navi31 = gpu("1002:744c", "radv Mesa 25.2", Some(pci));
        let kfd = |gfx: &'static str| move |p: &str| (p == "0000:03:00.0").then(|| gfx.to_string());
        assert!(covered(&navi31, &cpu_only, kfd("gfx1100")));
        // An RX 5700 (gfx1010) that HIP lists beside a covered card: not covered.
        let navi10 = gpu("1002:731f", "radv Mesa 25.2", Some(pci));
        assert!(!covered(
            &navi10,
            &[torch_gpu("gfx1010", pci)],
            kfd("gfx1010")
        ));
        assert!(!covered(&navi10, &[torch_gpu("gfx1010", pci)], no_kfd));
        // Without the topology, libtorch's entry at the same address says.
        assert!(covered(&navi31, &[torch_gpu("gfx1100", pci)], no_kfd));
        // An AMD card with no known architecture, and Intel: not covered.
        assert!(!covered(&navi31, &cpu_only, no_kfd));
        assert!(!covered(
            &gpu("8086:56a0", "Intel open-source Mesa driver", None),
            &[],
            no_kfd
        ));
    }
}
