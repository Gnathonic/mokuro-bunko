//! The library server's [`bunko_server::machine::Machine`]: what the admin panel's
//! "This server" tab and the first-run setup's OCR step show and do on the machine
//! the server runs on (hardware, the OCR backend pack, engines and models, `doctor`,
//! the server log). Long work runs as this same program in a child process, as the
//! CLI does it (`install-ocr` through the background installer, `models`, `doctor`).

use crate::gui::jobs::Jobs;
use bunko_core::Config;
use bunko_server::machine::{Machine, MachineHooks};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The desktop welcome page and the library panel share the tray's login item.
pub(crate) fn login_item(
    exe: &Path,
    set: Option<bool>,
) -> Result<Option<bunko_server::machine::Autostart>, String> {
    #[cfg(feature = "tray")]
    {
        // The tray's own login item: the same entry its menu's "Start at login"
        // makes, for this program.
        let env = bunko_tray::paths::ProcessEnv;
        if let Some(on) = set {
            bunko_tray::autostart::set(&env, exe, on).map_err(|e| e.to_string())?;
        }
        let whose = bunko_tray::autostart::entry_is_for(&env, exe);
        Ok(Some(bunko_server::machine::Autostart {
            on: whose.is_some(),
            ours: whose == Some(true),
        }))
    }
    #[cfg(not(feature = "tray"))]
    {
        let _ = (exe, set);
        Ok(None)
    }
}

/// Job kinds the panel may start.
const JOB_KINDS: [&str; 4] = ["doctor", "models-list", "models-download", "models-verify"];

pub struct ServerMachine {
    config_path: PathBuf,
    storage: PathBuf,
    /// `serve --ocr`: the backend this run was started with (it wins over the file).
    cli_backend: Option<String>,
    exe: PathBuf,
    jobs: Jobs,
    hooks: Mutex<Option<MachineHooks>>,
    #[cfg(feature = "ocr")]
    installer: Option<crate::ocr_install::Installer>,
    /// This server's OCR worker: what it loaded and planned when it last started, and
    /// whether one runs now (the overview and the removal read it: the server opens no
    /// OCR backend itself).
    #[cfg(feature = "ocr")]
    worker: std::sync::Arc<crate::local_ocr::state::WorkerState>,
}

impl ServerMachine {
    pub fn new(
        config_path: PathBuf,
        storage: PathBuf,
        cli_backend: Option<String>,
        #[cfg(feature = "ocr")] installer: Option<crate::ocr_install::Installer>,
        #[cfg(feature = "ocr")] worker: std::sync::Arc<crate::local_ocr::state::WorkerState>,
    ) -> ServerMachine {
        ServerMachine {
            config_path,
            storage,
            cli_backend,
            exe: bunko_update::current_exe()
                .or_else(|_| std::env::current_exe())
                .unwrap_or_else(|_| PathBuf::from("mokuro-bunko")),
            jobs: Jobs::default(),
            hooks: Mutex::new(None),
            #[cfg(feature = "ocr")]
            installer,
            #[cfg(feature = "ocr")]
            worker,
        }
    }

    /// The configuration the server runs with (what its scheduler applied, `serve
    /// --generations` included); before the server attached itself, the file's.
    fn config(&self) -> Config {
        if let Some(h) = self.hooks() {
            return h.ocr.core().config.read().clone();
        }
        crate::cfgfile::load_effective_quiet(&self.config_path).unwrap_or_default()
    }

    fn log_path(&self) -> PathBuf {
        self.storage
            .join("logs")
            .join(crate::logging::SERVER_LOG_NAME)
    }

    fn hooks(&self) -> Option<MachineHooks> {
        self.hooks.lock().clone()
    }

    #[cfg_attr(not(feature = "ocr"), allow(dead_code))]
    /// Restart this server's OCR (its local processor) with what the config says now.
    fn restart_local(&self, why: &'static str) {
        let Some(h) = self.hooks() else { return };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { h.ocr.restart_local(why).await });
        }
    }

    fn job_view(job: &crate::gui::jobs::Job, from: u64) -> Value {
        let mut v = job.summary();
        let (lines, next) = job.lines_from(from);
        if let Value::Object(o) = &mut v {
            o.insert(
                "output".into(),
                json!(lines.into_iter().map(|(_, l)| l).collect::<Vec<_>>()),
            );
            o.insert("next".into(), json!(next));
        }
        v
    }
}

// The tray and admin panel share one sampler, started only on the first read.
#[cfg(feature = "ocr")]
pub(crate) fn load_probe() -> std::sync::Arc<bunko_processor::utilization::LiveLoad> {
    static PROBE: std::sync::LazyLock<std::sync::Arc<bunko_processor::utilization::LiveLoad>> =
        std::sync::LazyLock::new(|| {
            std::sync::Arc::new(bunko_processor::utilization::LiveLoad::new(
                std::time::Duration::from_secs(5),
            ))
        });
    PROBE.clone()
}

impl Machine for ServerMachine {
    #[cfg(feature = "ocr")]
    fn utilization(&self) -> Value {
        let (gpu, cpu) = load_probe().read();
        json!({"gpu_busy_percent": gpu, "cpu_cores_busy": cpu})
    }

    fn attach(&self, hooks: MachineHooks) {
        *self.hooks.lock() = Some(hooks);
    }

    fn overview(&self) -> Value {
        let config = self.config();
        #[cfg_attr(not(feature = "ocr"), allow(unused_mut))]
        let mut v = json!({
            "version": bunko_core::VERSION,
            "flavor": crate::FLAVOR,
            "target": bunko_update::TARGET,
            "ocr_build": cfg!(feature = "ocr"),
            "storage": self.storage,
            "log": self.log_path(),
            "local_ocr": config.processes_locally(cfg!(feature = "ocr")),
        });
        #[cfg(feature = "ocr")]
        if let Value::Object(o) = &mut v {
            for (k, x) in full::overview(self, &config) {
                o.insert(k, x);
            }
        }
        v
    }

    fn setup_options(&self) -> Value {
        #[cfg(feature = "ocr")]
        {
            full::setup_options(self)
        }
        #[cfg(not(feature = "ocr"))]
        Value::Null
    }

    fn backend_locked(&self) -> Option<String> {
        if self.cli_backend.is_some() {
            return Some("The OCR backend is set by serve --ocr for this run".into());
        }
        std::env::var("MOKURO_OCR_BACKEND")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| format!("The OCR backend is set by MOKURO_OCR_BACKEND ({v})"))
    }

    fn ocr_changed(&self, config: &Config, backend_changed: bool, from_setup: bool) -> Value {
        #[cfg(feature = "ocr")]
        {
            full::ocr_changed(self, config, backend_changed, from_setup)
        }
        #[cfg(not(feature = "ocr"))]
        {
            let _ = (config, backend_changed, from_setup);
            json!({"installing": false, "restarting": false,
                   "message": "This build runs no OCR of its own: processors read the volumes."})
        }
    }

    fn install(&self, reinstall: bool) -> Result<Value, String> {
        #[cfg(feature = "ocr")]
        {
            full::install(self, reinstall)
        }
        #[cfg(not(feature = "ocr"))]
        {
            let _ = reinstall;
            Err("This build runs no OCR of its own (lite build)".into())
        }
    }

    fn setup_ocr(&self, backend: &str) -> Value {
        #[cfg(feature = "ocr")]
        {
            full::setup_ocr(self, backend)
        }
        #[cfg(not(feature = "ocr"))]
        {
            let _ = backend;
            Value::Null
        }
    }

    fn setup_install(&self, config: &Config) -> Result<Value, String> {
        #[cfg(feature = "ocr")]
        {
            full::setup_install(self, config)
        }
        #[cfg(not(feature = "ocr"))]
        {
            let _ = config;
            Err("This build runs no OCR of its own (lite build)".into())
        }
    }

    fn setup_done(&self) {
        #[cfg(feature = "ocr")]
        full::setup_done(self);
    }

    fn install_status(&self) -> Value {
        #[cfg(feature = "ocr")]
        {
            full::install_status(self)
        }
        #[cfg(not(feature = "ocr"))]
        Value::Null
    }

    #[cfg(feature = "tray")]
    fn open_library(&self) -> Result<(), String> {
        use bunko_core::config::LibraryBackend;
        let storage = self.config().storage;
        let path = match storage.library.backend {
            LibraryBackend::Local => storage.library_path(),
            LibraryBackend::Folder => storage.library.path.ok_or("No library folder selected")?,
            _ => return Err("This library is online".into()),
        };
        bunko_tray::open_library(&bunko_core::storage::expand_user(&path))
    }

    fn autostart(
        &self,
        set: Option<bool>,
    ) -> Result<Option<bunko_server::machine::Autostart>, String> {
        login_item(&self.exe, set)
    }

    fn remove_refused(&self) -> Option<String> {
        #[cfg(feature = "ocr")]
        {
            full::remove_refused(self)
        }
        #[cfg(not(feature = "ocr"))]
        Some("This build runs no OCR of its own (lite build)".into())
    }

    fn remove(&self) -> Result<Value, String> {
        #[cfg(feature = "ocr")]
        {
            full::remove(self)
        }
        #[cfg(not(feature = "ocr"))]
        Err("This build runs no OCR of its own (lite build)".into())
    }

    fn start_job(&self, kind: &str, engine: Option<&str>) -> Result<Value, String> {
        if !JOB_KINDS.contains(&kind) {
            return Err(format!("unknown job: {kind}"));
        }
        if kind != "doctor" && !cfg!(feature = "ocr") {
            return Err("This build has no OCR models (lite build)".into());
        }
        if let Some(j) = self.jobs.running(kind) {
            return Ok(Self::job_view(&j, u64::MAX));
        }
        #[cfg(feature = "ocr")]
        if kind == "models-download"
            && self
                .installer
                .as_ref()
                .is_some_and(bunko_server::ocr::BackgroundInstall::running)
        {
            return Err("The OCR backend install is running (it fetches the models too)".into());
        }
        if let Some(e) = engine
            && !engine_known(e)
        {
            return Err(format!("unknown engine: {e}"));
        }
        let mut args = vec!["-c".to_string(), self.config_path.display().to_string()];
        let title = match kind {
            "doctor" => {
                args.push("doctor".into());
                "Diagnostics"
            }
            "models-list" => {
                args.extend(["models".into(), "list".into()]);
                "Models"
            }
            "models-verify" => {
                args.extend(["models".into(), "verify".into()]);
                "Verify the models"
            }
            _ => {
                args.extend(["models".into(), "download".into()]);
                if let Some(e) = engine {
                    args.extend(["--engine".into(), e.to_string()]);
                }
                "Download the models"
            }
        };
        let mut envs = vec![(crate::cmd::doctor::SERVING_ENV.to_string(), "1".to_string())];
        if let Some(b) = &self.cli_backend {
            envs.push(("MOKURO_OCR_BACKEND".to_string(), b.clone()));
        }
        let job = self.jobs.start(kind, title, &self.exe, args, envs);
        Ok(Self::job_view(&job, 0))
    }

    fn job(&self, id: u64, from: u64) -> Option<Value> {
        self.jobs.get(id).map(|j| Self::job_view(&j, from))
    }

    fn logs(&self, lines: usize) -> Value {
        let path = self.log_path();
        match crate::gui::spawn::tail_file(&path, lines) {
            Ok(text) => json!({"path": path, "text": text}),
            Err(e) => json!({"path": path, "text": "", "error": e.to_string()}),
        }
    }

    #[cfg(feature = "ocr")]
    fn processor_test(&self, form: &Value) -> Result<Value, String> {
        let form = processor_form(form)?;
        block(crate::gui::setup::test_connection(&form))
    }

    #[cfg(feature = "ocr")]
    fn processor_setup(&self, form: &Value) -> Result<Value, String> {
        full::processor_setup(self, processor_form(form)?, full::Pairing::FirstRun)
    }

    #[cfg(feature = "ocr")]
    fn add_processor(&self, form: &Value) -> Result<Value, String> {
        full::processor_setup(self, processor_form(form)?, full::Pairing::Alongside)
    }
}

/// The setup page's processor answers.
#[cfg(feature = "ocr")]
fn processor_form(form: &Value) -> Result<crate::gui::setup::ProcessorForm, String> {
    serde_json::from_value(form.clone()).map_err(|e| format!("Invalid request: {e}"))
}

/// Run `fut` to its end from a blocking thread of the server's runtime (the setup's
/// machine calls come through `spawn_blocking`).
#[cfg(feature = "ocr")]
fn block<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Handle::current().block_on(fut)
}

/// This server's `processor.yaml`: next to its config file (for the default config,
/// [`crate::machine::default_processor_config`]).
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn processor_config_beside(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|d| d.join("processor.yaml"))
        .unwrap_or_else(|| PathBuf::from("processor.yaml"))
}

/// `config_path` is this user's default `config.yaml` (the one the tray and a start
/// without arguments use).
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn is_default_config(config_path: &Path) -> bool {
    let abs = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    abs(config_path) == abs(&bunko_core::storage::default_config_path())
}

/// Move a setup-only server's config file aside (never deleted):
/// `config.yaml` -> `config.yaml.before-processor` (`.2`, `.3`... if taken). None
/// when there is no file (the environment configured the server).
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn move_config_aside(config_path: &Path) -> std::io::Result<Option<PathBuf>> {
    if !config_path.is_file() {
        return Ok(None);
    }
    let base = format!("{}.before-processor", config_path.display());
    let mut to = PathBuf::from(&base);
    let mut n = 2;
    while to.exists() {
        to = PathBuf::from(format!("{base}.{n}"));
        n += 1;
    }
    std::fs::rename(config_path, &to)?;
    Ok(Some(to))
}

fn engine_known(e: &str) -> bool {
    #[cfg(feature = "ocr")]
    {
        bunko_engines::models::ENGINES.contains(&e)
    }
    #[cfg(not(feature = "ocr"))]
    {
        let _ = e;
        false
    }
}

/// A card as a person names it: `NVIDIA GeForce RTX 3070` as it is (the name already
/// starts with its vendor), `AMD card (gfx1201)` for a name that does not.
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn card_name(vendor: &str, name: &str) -> String {
    let name = name.trim();
    let starts = name
        .get(..vendor.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(vendor))
        && name[vendor.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
    if starts {
        name.to_string()
    } else {
        format!("{vendor} card ({name})")
    }
}

/// The installed size of a directory tree.
#[cfg_attr(not(feature = "ocr"), allow(dead_code))]
fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

#[cfg(feature = "ocr")]
mod full {
    use super::*;

    pub(super) enum Pairing {
        FirstRun,
        Alongside,
    }

    pub(super) fn processor_setup(
        m: &ServerMachine,
        mut form: crate::gui::setup::ProcessorForm,
        pairing: Pairing,
    ) -> Result<Value, String> {
        let path = processor_config_beside(&m.config_path);
        let default = is_default_config(&m.config_path);
        if !default && form.storage.trim().is_empty() {
            // A server with a config of its own keeps the processor beside it, not in
            // this user's default processor storage.
            if let Some(dir) = path.parent() {
                form.storage = dir.join("processor").display().to_string();
            }
        }
        let written = block(crate::gui::setup::write_processor(&form, &path))?;
        let loaded = bunko_processor::load_processor_config(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // The tray runs what the default config names: it takes the processor over and
        // stops running this server. A server with its own config is not the tray's.
        let tray_log = default.then(|| m.storage.join("logs").join("tray-start-console.log"));
        let retire = matches!(pairing, Pairing::FirstRun);
        if default && retire {
            drop_tray_server(&m.exe);
        }
        let started = block(crate::gui::api::start_processor(&m.exe, &path, tray_log))?;
        let moved = if retire {
            let moved = move_config_aside(&m.config_path)
                .map_err(|e| format!("could not move {} aside: {e}", m.config_path.display()))?;
            stop_soon(m, "this computer now reads OCR for another library");
            moved
        } else {
            None
        };
        Ok(json!({
            "url": loaded.library.url,
            "username": loaded.library.username,
            "name": loaded.processor.name,
            "config": path,
            "connection": written["connection"],
            "warning": written["warning"],
            "start": started,
            "config_moved_to": moved,
            "stopping": retire,
        }))
    }

    /// Take the library server off the tray's list (it is no longer set up here).
    fn drop_tray_server(exe: &Path) {
        use crate::gui::tray;
        let path = tray::config_path(exe);
        let Ok(mut conf) = tray::load(&path) else {
            return;
        };
        if conf.managed.iter().any(|e| e.role == "server") {
            tray::set_role(&mut conf, "server", None);
            if let Err(e) = tray::save(&path, &conf) {
                tracing::warn!("could not take the server off the tray's list: {e}");
            }
        }
    }

    /// Stop this server for good in a moment (after the current answer went out).
    fn stop_soon(m: &ServerMachine, why: &str) {
        let Some(h) = m.hooks() else { return };
        tracing::info!("Stopping the server: {why}");
        let stop = h.stop.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                stop();
            });
        }
    }
    use crate::cmd::install_ocr;
    use crate::hwdetect;
    use crate::ocr_install::InstallRequest;
    use crate::ocr_target::{OcrTarget, Role};
    use bunko_server::ocr::BackgroundInstall;

    fn target(m: &ServerMachine, config: &Config) -> OcrTarget {
        let mut library = config.clone();
        if let Some(b) = &m.cli_backend {
            library.ocr.backend = b.clone();
        }
        OcrTarget {
            role: Role::Library,
            storage: m.storage.clone(),
            processor_config: None,
            library: Some(library),
            reason: String::new(),
        }
    }

    fn hardware_json(hw: &hwdetect::Hardware) -> Value {
        let choice = hwdetect::choose(hw, bunko_update::TARGET);
        json!({
            "nvidia_driver": hw.nvidia_driver,
            "nvidia_gpus": hw.nvidia_gpus,
            "amd_gfx": hw.amd_gfx,
            "vulkan_gpus": hw.vulkan_gpus.iter().map(hwdetect::Adapter::label).collect::<Vec<_>>(),
            "vulkan_pack": hwdetect::vulkan_wanted("auto", hw, bunko_update::TARGET),
            "hidden": hw.hidden,
            "auto_variant": choice.variant,
            "reason": choice.reason,
            "hint": choice.hint,
            "container": hwdetect::in_container(),
        })
    }

    /// The backends a page offers: auto, cpu, and the GPU kinds found here (plus the
    /// configured one, so the select always shows it).
    fn choices(hw: &hwdetect::Hardware, current: &str) -> Vec<Value> {
        let mut out = vec![
            json!({"id": "auto", "label": "Auto"}),
            json!({"id": "cpu", "label": "CPU"}),
        ];
        // No pack is used on a CPU without AVX2 and FMA: no GPU kind is offered there,
        // whatever the card (the configured one is shown, as not detected).
        let packs = !hw.cpu_below_v3;
        let nvidia = packs && (hw.nvidia_driver.is_some() || !hw.nvidia_gpus.is_empty());
        let amd = packs && !hw.amd_gfx.is_empty();
        let vulkan = nvidia || amd || (packs && !hw.vulkan_gpus.is_empty());
        if nvidia || current == "cuda" {
            out.push(json!({"id": "cuda", "label": "NVIDIA (CUDA)", "detected": nvidia}));
        }
        if amd || current == "rocm" {
            out.push(json!({"id": "rocm", "label": "AMD (ROCm)", "detected": amd}));
        }
        if vulkan || current == "vulkan" {
            out.push(json!({"id": "vulkan", "label": "Vulkan (ncnn)", "detected": vulkan}));
        }
        out
    }

    /// ONNX Runtime's GPU execution providers are in this build (none ships one in
    /// 0.7): what the models plan assumes before a worker has said.
    const GPU_PROVIDERS_BUILT: bool = cfg!(any(
        feature = "cuda",
        feature = "directml",
        feature = "coreml"
    ));

    /// How long the removal waits for this server's OCR worker to exit. The admin panel
    /// turned OCR on this machine off and waited for its OCR to stop first; the process
    /// itself is gone a moment later.
    const REMOVE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

    fn same_dir(a: &Path, b: &Path) -> bool {
        let c = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        c(a) == c(b)
    }

    /// This server's page of the machine. The server opens no OCR backend for it: the
    /// models are planned here on each request (the configuration and the files as they
    /// are now); what only an open backend knows (what the recognizers run on, the
    /// Vulkan runtimes) is what this server's OCR worker said when it last started
    /// (`as_of`: how long ago; null before the first start, or when the packs it spoke
    /// of were removed or replaced since, and then the compiled packages are not
    /// known), and a pack is in use only while the worker that said so runs (also once
    /// the backend preference changed under it: then only what its backend compiled
    /// for is not taken from its report).
    pub(super) fn overview(m: &ServerMachine, config: &Config) -> Vec<(String, Value)> {
        let t = target(m, config);
        let hw = hwdetect::detect();
        let pref = t.backend_preference();
        let wanted = install_ocr::wanted_choice(&t, &hw, &t.backends_dir());
        // The last report, while the packs it saw are the ones installed.
        let last = m.worker.report().filter(|h| {
            h.report.installed == crate::local_ocr::state::installed_packs(&t.backends_dirs())
        });
        // What its backend compiled for holds for the preference it ran with only.
        let report = last.clone().filter(|h| h.report.backend == pref);
        let running = m.worker.running().is_some();
        // The worker that said it and runs still, whatever the preference is now: its
        // packs are in use and its runtimes are what it found.
        let open_now = last
            .as_ref()
            .filter(|h| m.worker.is_running(h.pid))
            .map(|h| &h.report);
        let shown = report
            .as_ref()
            .or(last.as_ref().filter(|_| open_now.is_some()));
        let in_use = |p: &Path| {
            open_now.is_some_and(|r| {
                r.torch_pack.as_ref().is_some_and(|t| same_dir(&t.dir, p))
                    || r.vulkan_pack.as_ref().is_some_and(|v| same_dir(v, p))
            })
        };
        let mut packs = Vec::new();
        let mut seen: Vec<PathBuf> = Vec::new();
        let own = t.backends_dir();
        for dir in t.backends_dirs() {
            for (p, man) in bunko_update::backend::installed(&dir) {
                if seen.contains(&p) {
                    continue;
                }
                seen.push(p.clone());
                packs.push(json!({
                    "name": man.name,
                    "variant": man.variant,
                    "version": man.bunko_version,
                    "dir": p,
                    "size": super::dir_size(&p),
                    // The part NVIDIA's CUDA wheels added (fetched from PyPI at install).
                    "external_size": man.external.iter().flat_map(|e| &e.files).map(|f| f.size).sum::<u64>(),
                    "external": man.external.iter().map(|e| e.name.clone()).collect::<Vec<_>>(),
                    "complete": install_ocr::pack_complete(&p, &man),
                    "current": man.bunko_version == bunko_core::VERSION,
                    "removable": dir == own,
                    "in_use": in_use(&p),
                }));
            }
        }
        let (auto, _) = install_ocr::auto_install_setting(|n| std::env::var(n).ok());
        let need = match install_ocr::need(&t, &hw) {
            install_ocr::Need::Off(why) => json!({"state": "off", "text": why}),
            install_ocr::Need::Install { variant, reason } => {
                json!({"state": "install", "variant": variant, "text": reason})
            }
            install_ocr::Need::Satisfied(why) => json!({"state": "ok", "text": why}),
            // The backend serves; the optional pack shows beside it, not as missing.
            install_ocr::Need::Extra {
                variant,
                reason,
                have,
                ..
            } => {
                json!({"state": "ok", "text": have, "extra": {"variant": variant, "text": reason}})
            }
        };
        // What the enabled generations need here, engine by engine: the same plan as
        // `models list` / `models download`, made now; the compiled packages from what
        // the worker's backend runs them on (not known before a worker has said).
        let models = {
            let store = t.engine_config(bunko_engines::Backend::Auto).store();
            let rows = crate::cmd::models::wanted_rows(&t, None);
            let gpu = report
                .as_ref()
                .map_or(GPU_PROVIDERS_BUILT, |h| h.report.gpu_providers);
            match report.as_ref().and_then(|h| h.report.packages.as_ref()) {
                Some(reported) => crate::cmd::models::plan_reported(&t, &rows, reported, gpu),
                None => crate::cmd::models::plan_unopened(&t, &rows, gpu),
            }
            .overview_json(store.can_download())
        };
        let loaded = open_now.and_then(|r| r.torch_pack.as_ref()).map(|p| {
            json!({
                "name": p.dir.file_name().map(|n| n.to_string_lossy().into_owned()),
                "variant": p.variant,
                "version": p.bunko_version,
            })
        });
        vec![
            ("hardware".into(), hardware_json(&hw)),
            (
                "backend".into(),
                json!({
                    "preference": pref,
                    "locked": m.backend_locked(),
                    "choices": choices(&hw, &pref),
                    "wants": wanted.variant,
                    "reason": wanted.reason,
                    "hint": wanted.hint,
                    "need": need,
                    "auto_install": auto,
                    // The libtorch pack the running worker has open (null: none runs).
                    "loaded": loaded,
                }),
            ),
            ("packs".into(), Value::Array(packs)),
            (
                // The Vulkan runtimes per GPU (candidates / skipped and why), as the
                // worker found them.
                "vulkan".into(),
                shown.map_or(Value::Null, |h| h.report.vulkan.clone()),
            ),
            ("as_of".into(), json!(shown.map(|h| h.age().as_secs_f64()))),
            ("worker_running".into(), json!(running)),
            (
                // How the last worker ended (null: none did yet): its exit status, and
                // who ended it (`left` as told, `by_itself`, or `killed` by this server
                // for `reason`).
                "worker_last_exit".into(),
                json!(m.worker.last_exit().map(|e| {
                    use bunko_processor::worker::EndedBy;
                    let (ended, reason) = match &e.by {
                        EndedBy::Leaving => ("left", None),
                        EndedBy::Itself => ("by_itself", None),
                        EndedBy::Host(why) => ("killed", Some(why.clone())),
                    };
                    json!({
                        "code": e.status.code,
                        "signal": e.status.signal,
                        "ended": ended,
                        "reason": reason,
                    })
                })),
            ),
            (
                "install".into(),
                serde_json::to_value(m.installer.as_ref().and_then(|i| i.view()))
                    .unwrap_or(Value::Null),
            ),
            ("models".into(), models),
        ]
    }

    pub(super) fn setup_options(m: &ServerMachine) -> Value {
        let config = m.config();
        let hw = hwdetect::detect();
        let auto_choice = hwdetect::choose(&hw, bunko_update::TARGET);
        let gpu = auto_choice.variant != "cpu";
        let (auto, _) = install_ocr::auto_install_setting(|n| std::env::var(n).ok());
        json!({
            "hardware": hardware_json(&hw),
            "default_on": gpu,
            "choices": choices(&hw, &config.ocr.backend),
            "backend": config.ocr.backend,
            "backend_locked": m.backend_locked(),
            "local_locked": std::env::var("MOKURO_OCR_LOCAL_PROCESSING").ok().filter(|v| !v.trim().is_empty()),
            "auto_install": auto,
        })
    }

    /// The backend pack's download, roughly, when nothing better is known (the docs'
    /// figures: the CPU pack about 80 MB; NVIDIA's about 2 GB with its CUDA libraries;
    /// AMD's about 3 GB), in MB.
    fn pack_about_mb(variant: &str) -> Option<u64> {
        match variant {
            "cpu" => Some(80),
            "cu130" => Some(2048),
            "rocm7.1" => Some(3072),
            "vulkan" => Some(20),
            _ => None,
        }
    }

    /// What this computer reads with, in plain words.
    fn uses_text(hw: &hwdetect::Hardware, variant: &str, vulkan: bool) -> String {
        let named = |kind: &str, names: &[String]| match names.first() {
            Some(n) => format!("your {}", super::card_name(kind, n)),
            None => format!("your {kind} card"),
        };
        match variant {
            "cu130" => named("NVIDIA", &hw.nvidia_gpus),
            "rocm7.1" => named("AMD", &hw.amd_gfx),
            _ if vulkan => {
                let names: Vec<String> = hw
                    .vulkan_gpus
                    .iter()
                    .map(hwdetect::Adapter::label)
                    .collect();
                match names.first() {
                    Some(n) => format!("the CPU, and your card ({n}) through Vulkan"),
                    None => "the CPU, and your card through Vulkan".into(),
                }
            }
            _ => "the CPU".into(),
        }
    }

    /// The settings `config` with OCR here on, preferring `backend`.
    fn with_backend(config: &Config, backend: &str) -> Config {
        let mut c = config.clone();
        c.ocr.local_processing = true;
        if !backend.trim().is_empty() {
            c.ocr.backend = backend.trim().to_string();
        }
        c
    }

    /// The setup's answer when OCR was turned on with automatic installs off, as the
    /// installer's start went (`started`: an install runs, the one the setup asked for).
    pub(super) fn auto_off_answer(started: bool, tab: &str) -> Value {
        if started {
            return json!({"installing": true, "restarting": false,
                "message": "Installing in the background."});
        }
        json!({"installing": false, "restarting": false,
            "message": format!("Automatic OCR installs are off here: install the backend in the admin panel ({tab}).")})
    }

    pub(super) fn setup_ocr(m: &ServerMachine, backend: &str) -> Value {
        let config = with_backend(&m.config(), backend);
        let t = target(m, &config);
        let hw = hwdetect::detect();
        let root = t.backends_dir();
        let choice = install_ocr::wanted_choice(&t, &hw, &root);
        let variant = choice.variant;
        let vulkan =
            hwdetect::vulkan_wanted(&t.backend_preference(), &hw, bunko_update::TARGET).is_some();
        let in_place = install_ocr::already_fits(&t.backends_dirs(), variant).is_some();
        // The install folder (`ocr.install_from`) is the source when it is set, also when
        // it lacks this variant's archive: the install takes nothing else then (it
        // fails, naming the file), and this step says so before Install.
        let folder = install_ocr::install_from_setting(&t);
        let mut missing = None;
        // A pack archive here: what its install fetches on top of it (NVIDIA's CUDA
        // wheels from PyPI), read from its pack.json; None: not known.
        let external_of = |dir: &Path| {
            let parts =
                install_ocr::local_parts(dir, bunko_update::TARGET, variant, bunko_core::VERSION);
            install_ocr::external_fetch_bytes(&parts, Some(dir), &root)
        };
        // `external`: the bytes fetched on top of `bytes` (None: not known);
        // `included`: `bytes` is the release's rough figure, CUDA libraries included.
        let (bytes, about, source, external, from, included) =
            match install_ocr::install_from_pack(&t, variant) {
                Some((dir, size)) => (
                    Some(size),
                    false,
                    "folder",
                    external_of(&dir),
                    Some(dir),
                    false,
                ),
                None if folder.is_some() => {
                    missing = Some(install_ocr::pack_file_name(
                        bunko_update::TARGET,
                        variant,
                        bunko_core::VERSION,
                    ));
                    (None, false, "folder", Some(0), folder, false)
                }
                None => match install_ocr::bundled_offline_dir() {
                    Some(dir) => {
                        let parts = install_ocr::local_parts(
                            &dir,
                            bunko_update::TARGET,
                            variant,
                            bunko_core::VERSION,
                        );
                        let size: u64 = parts
                            .iter()
                            .filter_map(|p| std::fs::metadata(p).ok())
                            .map(|m| m.len())
                            .sum();
                        let external = external_of(&dir);
                        (
                            (size > 0).then_some(size),
                            false,
                            "bundled",
                            external,
                            Some(dir),
                            false,
                        )
                    }
                    None => (
                        pack_about_mb(variant).map(|mb| mb * 1024 * 1024),
                        true,
                        "release",
                        Some(0),
                        None,
                        variant.starts_with("cu"),
                    ),
                },
            };
        // The models already on disk (a model whose files are all there downloads
        // nothing).
        let store = t.engine_config(bunko_engines::Backend::Auto).store();
        // The files this machine reads a model with: an engine's download plan (its own
        // files only), a detector's files.
        let gpu = bunko_ocr::runtime::ep_compiled().len() > 1;
        let present: Vec<&str> = bunko_core::engines::FOOTPRINTS
            .iter()
            .map(|f| f.id)
            .filter(|id| {
                let ids: Vec<&str> = if bunko_engines::models::ENGINES.contains(id) {
                    bunko_engines::models::download_plan(Some(id), gpu)
                        .into_iter()
                        .filter(|f| {
                            store
                                .manifest()
                                .get(f)
                                .is_some_and(|m| m.engine.is_empty() || m.engine == *id)
                        })
                        .collect()
                } else {
                    bunko_engines::models::detector_ids(id)
                };
                !ids.is_empty() && ids.iter().all(|f| store.locate(f).is_some())
            })
            .collect();
        let (auto, _) = install_ocr::auto_install_setting(|n| std::env::var(n).ok());
        json!({
            "backend": t.backend_preference(),
            "backend_locked": m.backend_locked(),
            "choices": choices(&hw, &config.ocr.backend),
            "hardware": hardware_json(&hw),
            "variant": variant,
            "reason": choice.reason,
            "uses": uses_text(&hw, variant, vulkan),
            "card": variant != "cpu" || vulkan,
            "pack": {
                "variant": variant,
                "bytes": bytes,
                "about": about,
                "in_place": in_place,
                "source": source,
                "from": from,
                // Where `from` was set (the variable or the configuration key).
                "from_set_by": (source == "folder")
                    .then(|| install_ocr::install_from_named_by(|k| std::env::var(k).ok())),
                // NVIDIA's CUDA libraries the install fetches from PyPI on top of
                // `bytes` (0: none; null: not known before the install starts), and
                // whether `bytes` (the release's rough figure) includes them already.
                "external_bytes": if in_place { Some(0) } else { external },
                "external_included": included,
                // The archive the install folder lacks (the install would fail).
                "missing": missing.filter(|_| !in_place),
            },
            "memory": {
                "ram_mb": bunko_core::engines::system_memory_mb(),
                "card_mb": null,
                "has_card": variant != "cpu",
            },
            "models_present": present,
            "licence_classes": crate::license_classes().iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            "auto_install": auto,
            "local_locked": std::env::var("MOKURO_OCR_LOCAL_PROCESSING").ok().filter(|v| !v.trim().is_empty()),
        })
    }

    pub(super) fn setup_install(m: &ServerMachine, config: &Config) -> Result<Value, String> {
        let installer = m
            .installer
            .clone()
            .ok_or("This server installs no OCR backend")?;
        // The scheduler takes the settings: OCR here on, with the chosen layers.
        if let Some(h) = m.hooks() {
            h.ocr.apply_config(config);
        }
        // Asked for: until it succeeds, a restart (the end of setup) finishes it; and
        // the wizard resumes into it.
        let backends = target(m, config).backends_dir();
        InstallRequest {
            asked: true,
            asked_failures: 0,
            ..InstallRequest::read(&backends).unwrap_or_default()
        }
        .write(&backends)
        .map_err(|e| format!("{}: {e}", backends.display()))?;
        let _ = std::fs::write(backends.join(crate::ocr_install::SETUP_INSTALL_FILE), "");
        if installer.running() {
            return Ok(json!({"installing": true, "message": ""}));
        }
        let running = installer.start_manual()?;
        Ok(json!({
            "installing": running,
            "message": if running { "" } else { "Nothing to install: OCR here has what it needs." },
        }))
    }

    /// Setup ended: the wizard's install is no longer something to resume into. What
    /// it asked of the install stays only while that install has not succeeded (a
    /// success removes the request, `asked` with it); one that keeps failing stops
    /// running by itself after `ASKED_STARTS` failures.
    pub(super) fn setup_done(m: &ServerMachine) {
        let config = m.config();
        let backends = target(m, &config).backends_dir();
        let _ = std::fs::remove_file(backends.join(crate::ocr_install::SETUP_INSTALL_FILE));
    }

    pub(super) fn install_status(m: &ServerMachine) -> Value {
        let Some(installer) = m.installer.as_ref() else {
            return Value::Null;
        };
        let config = m.config();
        let local = config.processes_locally(true);
        let running = installer.running();
        let ready = local && !running && installer.nothing_to_install().unwrap_or(false);
        let (auto, _) = install_ocr::auto_install_setting(|n| std::env::var(n).ok());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // This server's OCR scheduler answers (the queue's status does then): not while
        // the server is still starting, after a restart.
        let ocr_up = m.hooks().is_some_and(|h| {
            h.ocr
                .ask_blocking(std::time::Duration::from_millis(500), |_| ())
                .is_some()
        });
        // The setup wizard asked for this install (what it resumes into).
        let asked = target(m, &config)
            .backends_dir()
            .join(crate::ocr_install::SETUP_INSTALL_FILE)
            .is_file();
        json!({
            "install": installer.view(),
            "running": running,
            "ready": ready,
            "asked": asked,
            "local": local,
            "auto_install": auto,
            "ocr_up": ocr_up,
            "now": now,
        })
    }

    /// The admin panel's tab for this machine: "This server" while readers connect,
    /// "This computer" otherwise.
    fn machine_tab(config: &Config) -> &'static str {
        if config.server.serve_readers {
            "This server"
        } else {
            "This computer"
        }
    }

    pub(super) fn ocr_changed(
        m: &ServerMachine,
        config: &Config,
        backend_changed: bool,
        from_setup: bool,
    ) -> Value {
        let Some(installer) = m.installer.clone() else {
            return json!({"installing": false, "restarting": false, "message": ""});
        };
        let on = config.processes_locally(true);
        let (auto, _) = install_ocr::auto_install_setting(|n| std::env::var(n).ok());
        let hooks = m.hooks();
        if from_setup {
            if on && !auto {
                // The setup's own install step started it, or it is in place.
                if installer.running() {
                    return json!({"installing": true, "restarting": false,
                        "message": "Installing in the background."});
                }
                if installer.nothing_to_install().unwrap_or(false) {
                    if let Some(h) = &hooks {
                        h.ocr.apply_config(config);
                    }
                    return json!({"installing": false, "restarting": false, "message": ""});
                }
                // Automatic installs are off: an install the setup asked for goes on
                // all the same; otherwise say what is missing (an Install button).
                return auto_off_answer(installer.start_if_needed(), machine_tab(config));
            }
            // The scheduler takes OCR on or off (turning it on starts the install).
            if let Some(h) = &hooks {
                h.ocr.apply_config(config);
            }
            if !on {
                return json!({"installing": false, "restarting": false, "message": ""});
            }
        }
        // The server never restarts for a backend: its OCR runs in a worker process that
        // gets the backend from the server each time it starts. `true` only for an install whose end is
        // waited for (its end restarts this server's OCR on what it installed); a fetch
        // of the optional pack on the side never ends with `finished`.
        match installer.start_for_settings() {
            Ok(true) => json!({"installing": true, "restarting": false,
                               "message": "Installing in the background."}),
            Ok(false) => {
                if backend_changed {
                    m.restart_local("the OCR backend preference changed");
                }
                json!({"installing": false, "restarting": false, "message": ""})
            }
            Err(e) => json!({"installing": false, "restarting": false, "message": e}),
        }
    }

    pub(super) fn install(m: &ServerMachine, reinstall: bool) -> Result<Value, String> {
        let installer = m
            .installer
            .clone()
            .ok_or("This server installs no OCR backend")?;
        let config = m.config();
        let t = target(m, &config);
        if let Some(why) = t.local_ocr_off() {
            return Err(format!(
                "OCR on this machine is off ({why}): turn it on first"
            ));
        }
        if installer.running() {
            return Ok(json!({"installing": true, "install": installer.view()}));
        }
        if reinstall {
            InstallRequest {
                force: true,
                ..InstallRequest::default()
            }
            .write(&t.backends_dir())
            .map_err(|e| e.to_string())?;
        }
        let running = installer.start_manual()?;
        let message = if running {
            ""
        } else if installer.fetching_extra() {
            "The backend is in place; the optional Vulkan pack downloads in the background, and OCR runs without it meanwhile."
        } else {
            "Nothing to install: the backend is in place."
        };
        Ok(json!({"installing": running, "install": installer.view(), "message": message}))
    }

    /// Why the packs cannot be removed now: an install, or the optional pack's fetch
    /// on the side, would put one back (or is writing one).
    pub(super) fn remove_refused(m: &ServerMachine) -> Option<String> {
        let i = m.installer.as_ref()?;
        if i.running() {
            Some("An install is running: wait for it to end".into())
        } else if i.fetching_extra() {
            Some("The optional Vulkan pack is being fetched: wait for it to end".into())
        } else {
            None
        }
    }

    /// Remove this server's packs. The admin panel turned OCR on this machine off and
    /// waited for it to stop first; nothing installs a pack again while it is off (the
    /// installer reads the saved setting). The packs go only once no OCR worker runs
    /// (it has them open), then all at once; a worker still running after
    /// [`REMOVE_WAIT`] refuses the removal. A pack never stays half deleted: see
    /// [`crate::pack_removal`].
    pub(super) fn remove(m: &ServerMachine) -> Result<Value, String> {
        remove_after(m, REMOVE_WAIT)
    }

    /// [`remove`], waiting at most `wait` for the worker to be gone.
    pub(super) fn remove_after(
        m: &ServerMachine,
        wait: std::time::Duration,
    ) -> Result<Value, String> {
        if let Some(why) = remove_refused(m) {
            return Err(why);
        }
        // None starts until the packs are gone (the guard is held to the end).
        let Some(_no_worker) = m.worker.lock_out_when_gone_blocking(wait) else {
            return Err("This server's OCR is still stopping: try again in a moment".into());
        };
        let config = m.config();
        let t = target(m, &config);
        let root = t.backends_dir();
        let r = crate::pack_removal::remove_installed(
            &root,
            &crate::ocr_target::storages_here(&t.storage),
        );
        if !r.removed.is_empty() {
            // What the last worker said of its backend was about these packs.
            m.worker.clear_report();
        }
        if r.failed.is_empty() {
            let _ = std::fs::remove_file(InstallRequest::path(&root));
            let _ = std::fs::remove_file(root.join(install_ocr::HardwareRecord::FILE));
        }
        let mut notes = Vec::new();
        for (name, why) in &r.failed {
            notes.push(format!(
                "{name} could not be removed ({why}); it is left as it was."
            ));
        }
        if !r.kept.is_empty() {
            let name = |k: &crate::pack_removal::Kept| {
                let name = k.path.file_name().unwrap_or_default().to_string_lossy();
                format!("{name} ({})", crate::cmd::models::size(k.size))
            };
            notes.push(format!(
                "Left in {} for you to look at: {}.",
                root.display(),
                r.kept.iter().map(name).collect::<Vec<_>>().join(", ")
            ));
        }
        Ok(json!({
            "removed": r.removed,
            "failed": r.failed.iter().map(|(n, e)| json!({"name": n, "error": e})).collect::<Vec<_>>(),
            "freed": r.freed,
            "message": notes.join(" "),
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn choices_offer_found_gpus_and_the_current_one() {
            let none = hwdetect::Hardware::default();
            let ids = |v: Vec<Value>| -> Vec<String> {
                v.iter()
                    .map(|c| c["id"].as_str().unwrap().to_string())
                    .collect()
            };
            assert_eq!(ids(choices(&none, "auto")), ["auto", "cpu"]);
            assert_eq!(ids(choices(&none, "rocm")), ["auto", "cpu", "rocm"]);
            let amd = hwdetect::Hardware {
                amd_gfx: vec!["gfx1201".into()],
                ..Default::default()
            };
            assert_eq!(
                ids(choices(&amd, "auto")),
                ["auto", "cpu", "rocm", "vulkan"]
            );
            assert_eq!(ids(choices(&none, "vulkan")), ["auto", "cpu", "vulkan"]);
            // C1: a CPU without AVX2 and FMA is offered no Vulkan pack for its GPU; the
            // configured `vulkan` still shows, as not detected.
            let old = hwdetect::Hardware {
                vulkan_gpus: vec![hwdetect::Adapter {
                    vendor_id: hwdetect::VENDOR_INTEL,
                    name: "Intel(R) HD Graphics 3000".into(),
                    ..Default::default()
                }],
                cpu_below_v3: true,
                ..Default::default()
            };
            assert_eq!(ids(choices(&old, "auto")), ["auto", "cpu"]);
            // A card no libtorch pack covers (Polaris) neither.
            let polaris = hwdetect::Hardware {
                amd_gfx: vec!["gfx803".into()],
                cpu_below_v3: true,
                ..Default::default()
            };
            assert_eq!(ids(choices(&polaris, "auto")), ["auto", "cpu"]);
            let forced = choices(&old, "vulkan");
            assert_eq!(ids(forced.clone()), ["auto", "cpu", "vulkan"]);
            assert_eq!(forced[2]["detected"], false);
            let hint = hwdetect::choose(&old, "x86_64-pc-windows-msvc").hint;
            assert!(hint.is_none(), "{hint:?}");
            assert_eq!(
                uses_text(
                    &old,
                    "cpu",
                    hwdetect::vulkan_wanted("auto", &old, "x86_64-pc-windows-msvc").is_some()
                ),
                "the CPU"
            );
            // Round 2: no pack runs there whatever the card, a covered NVIDIA or AMD one
            // too: only Auto and CPU are offered; a forced GPU backend shows, not detected.
            for (card, kind) in [
                (
                    hwdetect::Hardware {
                        nvidia_driver: Some("595.58.03".into()),
                        nvidia_gpus: vec!["NVIDIA GeForce RTX 3060".into()],
                        cpu_below_v3: true,
                        ..Default::default()
                    },
                    "cuda",
                ),
                (
                    hwdetect::Hardware {
                        amd_gfx: vec!["gfx1100".into()],
                        cpu_below_v3: true,
                        ..Default::default()
                    },
                    "rocm",
                ),
            ] {
                assert_eq!(ids(choices(&card, "auto")), ["auto", "cpu"]);
                let forced = choices(&card, kind);
                assert_eq!(ids(forced.clone()), ["auto", "cpu", kind]);
                assert_eq!(forced[2]["detected"], false);
                let target = "x86_64-unknown-linux-gnu";
                let c = hwdetect::choose(&card, target);
                assert_eq!((c.variant, c.hint), ("cpu", None));
                assert_eq!(
                    uses_text(
                        &card,
                        c.variant,
                        hwdetect::vulkan_wanted("auto", &card, target).is_some()
                    ),
                    "the CPU"
                );
            }
        }

        use crate::local_ocr::state::{LoadedPack, WorkerReport, WorkerState};
        use std::sync::Arc;

        /// A server over `dir/storage` with OCR on this machine on, and its worker state.
        fn server(dir: &Path) -> (ServerMachine, Arc<WorkerState>, PathBuf) {
            let storage = dir.join("storage");
            let config = dir.join("config.yaml");
            std::fs::write(
                &config,
                format!(
                    "storage:\n  base_path: {:?}\nocr:\n  local_processing: true\n  backend: cpu\n  autobench: false\n",
                    storage.display().to_string()
                ),
            )
            .unwrap();
            let worker = Arc::new(WorkerState::new());
            let m = ServerMachine::new(config, storage.clone(), None, None, worker.clone());
            (m, worker, storage.join("backends"))
        }

        fn overview_of(m: &ServerMachine) -> Value {
            m.overview()
        }

        /// Before any worker said hello: nothing is in use, no Vulkan report, no `as_of`,
        /// and the models are planned here without the backend (the compiled packages
        /// are not known yet).
        #[test]
        fn the_overview_before_a_worker_started_plans_without_the_backend() {
            let dir = tempfile::tempdir().unwrap();
            let (m, _, root) = server(dir.path());
            crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            let v = overview_of(&m);
            assert!(v["as_of"].is_null(), "{v:#}");
            assert_eq!(v["worker_running"], false);
            assert!(v["backend"]["loaded"].is_null(), "{v:#}");
            assert!(v["vulkan"].is_null(), "{v:#}");
            let packs = v["packs"].as_array().unwrap();
            assert_eq!(packs.len(), 1, "{v:#}");
            assert_eq!(packs[0]["in_use"], false);
            assert!(packs[0].get("removing").is_none(), "{v:#}");
            let engines = v["models"]["engines"].as_array().unwrap();
            assert!(!engines.is_empty(), "{v:#}");
            let text = v["models"].to_string();
            assert!(
                text.contains("not known until the OCR backend has loaded"),
                "{text}"
            );
            assert!(
                bunko_engines::torch::backend_if_open().is_none(),
                "no backend opened here"
            );
        }

        /// What a worker that opened `torch` (and `vulkan`) reports, its backend running
        /// hayai-nova on the CPU (`installed`: the packs it saw installed).
        fn report_of(torch: &Path, vulkan: Option<&Path>, root: &Path) -> WorkerReport {
            use crate::cmd::models::{NeedFacts, ReportedNeed, ReportedPackages};
            let needs = bunko_core::engines::PRECISION_MODES
                .iter()
                .map(|mode| ReportedNeed {
                    engine: "hayai-nova".into(),
                    mode: mode.to_string(),
                    need: Ok(NeedFacts {
                        device: "cpu".into(),
                        label: "Made-up CPU".into(),
                        precision: "fp32".into(),
                        targets: vec!["made-up-target".into()],
                        fallback: None,
                        vulkan_runtimes: None,
                    }),
                })
                .collect();
            WorkerReport {
                torch_pack: Some(LoadedPack {
                    dir: torch.to_path_buf(),
                    variant: "cpu".into(),
                    bunko_version: bunko_core::VERSION.into(),
                }),
                vulkan_pack: vulkan.map(Path::to_path_buf),
                vulkan: json!({"mode": "auto", "devices": []}),
                packages: Some(ReportedPackages {
                    backend_error: None,
                    needs,
                }),
                backend: "cpu".into(),
                installed: crate::local_ocr::state::installed_packs(&[root.to_path_buf()]),
                gpu_providers: false,
                load_seconds: 2.5,
            }
        }

        fn engine<'a>(v: &'a Value, name: &str) -> &'a Value {
            v["models"]["engines"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["engine"] == name)
                .unwrap_or_else(|| panic!("no {name} in {v:#}"))
        }

        fn in_use(v: &Value) -> Vec<bool> {
            let mut packs: Vec<(String, bool)> = v["packs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| (p["name"].as_str().unwrap().to_string(), p["in_use"] == true))
                .collect();
            packs.sort();
            packs.into_iter().map(|(_, u)| u).collect()
        }

        /// Once a worker said hello, the overview shows what only its open backend knows
        /// (the compiled packages' devices, the Vulkan runtimes) as of then (`as_of`),
        /// and its packs as in use only while that worker runs.
        #[test]
        fn the_overview_shows_the_last_workers_report_and_its_packs_only_while_it_runs() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, root) = server(dir.path());
            let torch = crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            let vulkan = crate::pack_removal::tests::pack(&root, "vulkan-0.8.0", "vulkan");
            let report = report_of(&torch, Some(&vulkan), &root);
            worker.hello(4242, &serde_json::to_value(&report).unwrap());

            // It said hello, and has gone since.
            let idle = overview_of(&m);
            assert!(idle["as_of"].as_f64().is_some_and(|a| a >= 0.0), "{idle:#}");
            assert_eq!(idle["worker_running"], false);
            assert!(idle["backend"]["loaded"].is_null(), "{idle:#}");
            assert_eq!(in_use(&idle), [false, false]);
            assert_eq!(idle["vulkan"], report.vulkan);
            let hayai = engine(&idle, "hayai-nova");
            assert_eq!(hayai["packages"][0]["device"], "cpu", "{hayai:#}");
            assert_eq!(hayai["packages"][0]["label"], "Made-up CPU", "{hayai:#}");
            assert!(hayai["package_error"].is_null(), "{hayai:#}");

            // It runs.
            worker.spawned(4242);
            let running = overview_of(&m);
            assert_eq!(running["worker_running"], true);
            assert_eq!(
                running["backend"]["loaded"],
                json!({"name": "torch-cpu-2.13.0", "variant": "cpu", "version": bunko_core::VERSION})
            );
            assert_eq!(in_use(&running), [true, true]);

            // It exits; a new one is starting (no hello yet): what the old one had open
            // is not shown as in use by the new one.
            worker.exited(4242);
            let after = overview_of(&m);
            assert!(after["backend"]["loaded"].is_null(), "{after:#}");
            assert_eq!(in_use(&after), [false, false]);
            worker.spawned(4343);
            let starting = overview_of(&m);
            assert_eq!(starting["worker_running"], true);
            assert!(starting["backend"]["loaded"].is_null(), "{starting:#}");
            assert_eq!(in_use(&starting), [false, false]);
        }

        /// The backend preference changed (saved) while the worker that started with the
        /// old one still runs: that worker is still shown running, its packs in use and
        /// its Vulkan runtimes; only the compiled packages, which its backend found for
        /// the old preference, are not taken for the new one's. Once it exits, nothing
        /// of it is shown.
        #[test]
        fn a_changed_backend_preference_still_shows_the_worker_that_runs() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, root) = server(dir.path());
            let torch = crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            let vulkan = crate::pack_removal::tests::pack(&root, "vulkan-0.8.0", "vulkan");
            let report = report_of(&torch, Some(&vulkan), &root);
            worker.hello(4242, &serde_json::to_value(&report).unwrap());
            worker.spawned(4242);
            let config = dir.path().join("config.yaml");
            let text = std::fs::read_to_string(&config).unwrap();
            std::fs::write(&config, text.replace("backend: cpu", "backend: auto")).unwrap();

            let v = overview_of(&m);
            assert_eq!(v["backend"]["preference"], "auto", "{v:#}");
            assert_eq!(v["worker_running"], true);
            assert_eq!(
                v["backend"]["loaded"],
                json!({"name": "torch-cpu-2.13.0", "variant": "cpu", "version": bunko_core::VERSION}),
                "{v:#}"
            );
            assert_eq!(in_use(&v), [true, true]);
            assert_eq!(v["vulkan"], report.vulkan);
            assert!(v["as_of"].as_f64().is_some(), "{v:#}");
            let models = v["models"].to_string();
            assert!(
                models.contains("not known until the OCR backend has loaded"),
                "{models}"
            );

            worker.exited(4242);
            let after = overview_of(&m);
            assert!(after["backend"]["loaded"].is_null(), "{after:#}");
            assert_eq!(in_use(&after), [false, false]);
            assert!(after["vulkan"].is_null(), "{after:#}");
            assert!(after["as_of"].is_null(), "{after:#}");
        }

        /// The overview says how the last worker ended (null before one did).
        #[test]
        fn the_overview_says_how_the_last_worker_ended() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, _) = server(dir.path());
            use bunko_processor::worker::{EndedBy, ExitInfo, WorkerEnd};
            assert!(overview_of(&m)["worker_last_exit"].is_null());
            let end = |by, status| WorkerEnd {
                by,
                status,
                pid: None,
            };
            worker.ended(&end(EndedBy::Leaving, ExitInfo::code(0)));
            assert_eq!(
                overview_of(&m)["worker_last_exit"],
                json!({"code": 0, "signal": null, "ended": "left", "reason": null})
            );
            worker.ended(&end(EndedBy::Itself, ExitInfo::signal(11)));
            assert_eq!(
                overview_of(&m)["worker_last_exit"],
                json!({"code": null, "signal": 11, "ended": "by_itself", "reason": null})
            );
            worker.ended(&end(
                EndedBy::Host("it did not leave in time".into()),
                ExitInfo::signal(9),
            ));
            assert_eq!(
                overview_of(&m)["worker_last_exit"],
                json!({"code": null, "signal": 9, "ended": "killed", "reason": "it did not leave in time"})
            );
        }

        /// The models are planned on each request from the configuration and the files
        /// as they are now: a model downloaded since the worker started shows at once,
        /// and so does a generation turned off.
        #[test]
        fn the_models_are_planned_from_the_current_config_and_files() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, root) = server(dir.path());
            let torch = crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            worker.hello(
                7,
                &serde_json::to_value(report_of(&torch, None, &root)).unwrap(),
            );
            let before = overview_of(&m);
            let ppocr = engine(&before, bunko_engines::models::PPOCR);
            assert_eq!(ppocr["present"], 0, "{ppocr:#}");
            assert_eq!(engine(&before, "hayai-nova")["used"], true);

            // A model file arrives (the admin page's download).
            let store = bunko_ocr::models::ModelStore::new(
                bunko_ocr::models::StoreOptions {
                    root: dir.path().join("storage/models"),
                    override_dir: None,
                    download: false,
                },
                bunko_ocr::models::Manifest::builtin(),
            );
            let id = bunko_engines::models::ppocr_ids()[2];
            let file = store.manifest().get(id).unwrap().clone();
            let at = store.store_path(&file);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(&at, vec![0u8; file.size as usize]).unwrap();
            let now = overview_of(&m);
            assert_eq!(
                engine(&now, bunko_engines::models::PPOCR)["present"],
                1,
                "{:#}",
                engine(&now, bunko_engines::models::PPOCR)
            );
            // The compiled packages are still the worker's.
            assert_eq!(
                engine(&now, "hayai-nova")["packages"][0]["label"],
                "Made-up CPU"
            );

            // The generations changed in the config file: paddle-manga instead.
            assert_eq!(engine(&now, "paddle-manga")["used"], false);
            let config = dir.path().join("config.yaml");
            let text = std::fs::read_to_string(&config).unwrap();
            std::fs::write(
                &config,
                format!(
                    "{text}  generations: [{{name: paddle, engine: paddle-manga, primary: true}}]\n"
                ),
            )
            .unwrap();
            let changed = overview_of(&m);
            assert_eq!(engine(&changed, "hayai-nova")["used"], false, "{changed:#}");
            assert_eq!(engine(&changed, "paddle-manga")["used"], true);
        }

        /// A report whose packs are no longer what is installed (removed, replaced by an
        /// update or an install) says nothing any more: no Vulkan report, no compiled
        /// packages, no `as_of`. A removal forgets it at once.
        #[test]
        fn a_report_of_packs_since_removed_or_replaced_is_not_shown() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, root) = server(dir.path());
            let torch = crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            worker.hello(
                7,
                &serde_json::to_value(report_of(&torch, None, &root)).unwrap(),
            );
            assert!(overview_of(&m)["as_of"].is_number());

            // Replaced: another release's pack in its place.
            let man = torch.join(bunko_update::backend::PACK_JSON);
            let text = std::fs::read_to_string(&man).unwrap();
            std::fs::write(
                &man,
                text.replace(
                    &format!("\"bunko_version\":\"{}\"", bunko_core::VERSION),
                    "\"bunko_version\":\"0.0.1-made-up\"",
                ),
            )
            .unwrap();
            let replaced = overview_of(&m);
            assert!(replaced["as_of"].is_null(), "{replaced:#}");
            assert!(replaced["vulkan"].is_null(), "{replaced:#}");
            let hayai = engine(&replaced, "hayai-nova");
            assert!(
                hayai["package_error"]
                    .as_str()
                    .is_some_and(|e| e.contains("not known until the OCR backend has loaded")),
                "{hayai:#}"
            );

            // Back as reported, then removed: the report is forgotten.
            std::fs::write(&man, text).unwrap();
            assert!(overview_of(&m)["as_of"].is_number());
            remove_after(&m, std::time::Duration::from_secs(1)).unwrap();
            assert!(worker.report().is_none());
            let removed = overview_of(&m);
            assert!(removed["as_of"].is_null(), "{removed:#}");
            assert!(removed["vulkan"].is_null(), "{removed:#}");
        }

        /// A worker that is still running after the wait (it has the packs open)
        /// refuses the removal and nothing goes; one that exits during the wait lets
        /// it go ahead.
        #[test]
        fn remove_waits_for_the_worker_and_refuses_while_it_runs() {
            let dir = tempfile::tempdir().unwrap();
            let (m, worker, root) = server(dir.path());
            crate::pack_removal::tests::pack(&root, "torch-cpu-2.13.0", "cpu");
            worker.spawned(77);
            let e = remove_after(&m, std::time::Duration::from_millis(100)).unwrap_err();
            assert!(e.contains("still stopping"), "{e}");
            assert_eq!(bunko_update::backend::installed(&root).len(), 1);

            let leaving = worker.clone();
            let t = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                leaving.exited(77);
            });
            let v = remove_after(&m, std::time::Duration::from_secs(10)).unwrap();
            t.join().unwrap();
            assert_eq!(v["removed"], json!(["torch-cpu-2.13.0"]));
            assert!(v.get("deferred").is_none(), "{v:#}");
            assert!(bunko_update::backend::installed(&root).is_empty());
        }

        /// A local processor that counts its starts and does nothing.
        struct Counting {
            starts: Arc<std::sync::atomic::AtomicUsize>,
            held: Mutex<Vec<Box<dyn Send>>>,
        }

        impl bunko_server::ocr::LocalProcessorFactory for Counting {
            fn start(
                &self,
                _results_dir: &Path,
                _cancel: tokio_util::sync::CancellationToken,
            ) -> bunko_server::ocr::LocalStart {
                self.starts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (ops, ops_rx) = tokio::sync::mpsc::channel(8);
                let (events_tx, events) = tokio::sync::mpsc::channel(8);
                self.held.lock().push(Box::new((ops_rx, events_tx)));
                Box::pin(std::future::ready(Ok(bunko_server::ocr::LocalChannels {
                    ops,
                    events,
                    catalog: Default::default(),
                    host: Default::default(),
                    finished: None,
                    changed: None,
                })))
            }
        }

        /// Another backend chosen in This server, with nothing to install, restarts this
        /// server's OCR (its next worker gets the backend), never the server, and the
        /// answer says no restart.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_backend_change_restarts_only_this_servers_ocr() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            let dir = tempfile::tempdir().unwrap();
            let (_, worker, _) = server(dir.path());
            let config_path = dir.path().join("config.yaml");
            let installer = crate::ocr_install::Installer::isolated(
                crate::ocr_install::Who::Library {
                    config_path: config_path.clone(),
                    backend: None,
                },
                dir.path().join("no-such-program"),
            )
            .with_probe(|_| crate::ocr_install::Lack {
                need: install_ocr::Need::Satisfied("the cpu pack is in place".into()),
                models: false,
                variant: "cpu".into(),
            });
            let m = ServerMachine::new(
                config_path,
                dir.path().join("storage"),
                None,
                Some(installer),
                worker,
            );
            let config = m.config();
            let layout = config.storage.layout();
            layout.ensure_directories().unwrap();
            let db = Arc::new(
                bunko_db::Database::open_with(
                    layout.database(),
                    &bunko_db::DbOptions {
                        bcrypt_cost: 4,
                        ..bunko_db::DbOptions::default()
                    },
                )
                .unwrap(),
            );
            let backend = Arc::new(bunko_server::backend::DbAuthBackend::new(
                db.clone(),
                layout.clone(),
            ));
            let core = bunko_server::core::Core::new(
                Arc::new(parking_lot::RwLock::new(config.clone())),
                None,
                backend,
            );
            let starts = Arc::new(AtomicUsize::new(0));
            let ocr = bunko_server::ocr::OcrControl::new(bunko_server::ocr::OcrDeps {
                core,
                db: Some(db),
                facts: Arc::new(bunko_server::ocr::FileFacts),
                locks: Arc::new(bunko_server::ocr::DavLocks(bunko_dav::PathWriteLocks::new())),
                local: Some(Arc::new(Counting {
                    starts: starts.clone(),
                    held: Mutex::new(Vec::new()),
                })),
                clock: None,
            });
            let stop = tokio_util::sync::CancellationToken::new();
            ocr.start(stop.clone());
            let until = |n: usize| {
                let starts = starts.clone();
                async move {
                    let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
                    while starts.load(Ordering::SeqCst) < n {
                        assert!(std::time::Instant::now() < end, "start {n} not within 20 s");
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
            };
            until(1).await;
            let restarts = Arc::new(AtomicUsize::new(0));
            let counted = restarts.clone();
            m.attach(MachineHooks {
                restart: Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                }),
                stop: Arc::new(|| {}),
                ocr: ocr.clone(),
            });
            let m = Arc::new(m);
            let asked = m.clone();
            let answer =
                bunko_core::mem::spawn_blocking(move || asked.ocr_changed(&config, true, false))
                    .await
                    .unwrap();
            assert_eq!(
                answer,
                json!({"installing": false, "restarting": false, "message": ""})
            );
            until(2).await;
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            assert_eq!(
                restarts.load(Ordering::SeqCst),
                0,
                "the server is not restarted"
            );
            assert_eq!(starts.load(Ordering::SeqCst), 2);
            stop.cancel();
            ocr.stop().await;
        }

        /// The page reads the configuration the server runs with (what its scheduler
        /// applied, `serve --generations` included), not the file: here the server runs
        /// paddle-manga while the file still names the default generation.
        #[test]
        fn the_overview_reads_the_configuration_the_server_runs_with() {
            let dir = tempfile::tempdir().unwrap();
            let (m, _, _) = server(dir.path());
            let mut running = m.config();
            running.ocr.generations = vec![bunko_core::generations::Generation {
                engine: "paddle-manga".into(),
                ..bunko_core::generations::default_generation("g-paddle")
            }];
            let layout = running.storage.layout();
            layout.ensure_directories().unwrap();
            let db = Arc::new(
                bunko_db::Database::open_with(
                    layout.database(),
                    &bunko_db::DbOptions {
                        bcrypt_cost: 4,
                        ..bunko_db::DbOptions::default()
                    },
                )
                .unwrap(),
            );
            let backend = Arc::new(bunko_server::backend::DbAuthBackend::new(
                db.clone(),
                layout.clone(),
            ));
            let core = bunko_server::core::Core::new(
                Arc::new(parking_lot::RwLock::new(running)),
                None,
                backend,
            );
            let ocr = bunko_server::ocr::OcrControl::new(bunko_server::ocr::OcrDeps {
                core,
                db: Some(db),
                facts: Arc::new(bunko_server::ocr::FileFacts),
                locks: Arc::new(bunko_server::ocr::DavLocks(bunko_dav::PathWriteLocks::new())),
                local: None,
                clock: None,
            });
            let file = overview_of(&m);
            assert_eq!(
                engine(&file, "hayai-nova")["used"],
                true,
                "unattached: the file"
            );
            m.attach(MachineHooks {
                restart: Arc::new(|| {}),
                stop: Arc::new(|| {}),
                ocr,
            });
            let v = overview_of(&m);
            assert_eq!(engine(&v, "paddle-manga")["used"], true, "{v:#}");
            assert_eq!(engine(&v, "hayai-nova")["used"], false, "{v:#}");
        }

        /// With automatic installs off, an install that started anyway (the one the
        /// setup asked for) is said to run, never "installs are off".
        #[test]
        fn the_setup_says_an_install_it_started_runs() {
            let v = auto_off_answer(true, "Machine");
            assert_eq!(v["installing"], true);
            assert!(!v["message"].as_str().unwrap().contains("off here"));
            let v = auto_off_answer(false, "Machine");
            assert_eq!(v["installing"], false);
            assert!(
                v["message"]
                    .as_str()
                    .unwrap()
                    .contains("Automatic OCR installs are off here")
            );
        }

        /// An install folder without this computer's pack archive is the source all
        /// the same (nothing falls back to the release), and the step names the file
        /// it looked for.
        #[test]
        fn an_install_folder_without_the_pack_is_named_before_install() {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("packs");
            std::fs::create_dir_all(&folder).unwrap();
            let storage = dir.path().join("storage");
            let config = dir.path().join("config.yaml");
            std::fs::write(
                &config,
                format!(
                    "storage:\n  base_path: {:?}\nocr:\n  local_processing: true\n  backend: cpu\n  autobench: false\n  install_from: {:?}\n",
                    storage.display().to_string(),
                    folder.display().to_string()
                ),
            )
            .unwrap();
            let m = ServerMachine::new(config, storage, None, None, Default::default());
            let v = setup_ocr(&m, "cpu");
            let pack = &v["pack"];
            assert_eq!(pack["source"], "folder", "{v:#}");
            assert_eq!(pack["from"], json!(folder), "{v:#}");
            assert_eq!(pack["bytes"], Value::Null);
            // Set in the file here (the test's environment has no such variable).
            if std::env::var_os(install_ocr::INSTALL_FROM_ENV).is_none() {
                assert_eq!(pack["from_set_by"], "ocr.install_from", "{v:#}");
            }
            assert_eq!(
                pack["missing"],
                json!(install_ocr::pack_file_name(
                    bunko_update::TARGET,
                    "cpu",
                    bunko_core::VERSION
                )),
                "{v:#}"
            );
        }

        /// A pack archive in the install folder: its size, and what the install would
        /// fetch on top of it read from its pack.json; an archive whose pack.json cannot
        /// be read leaves that unknown (null), never 0.
        #[test]
        fn the_install_folders_pack_says_what_it_fetches_on_top() {
            // The host's own install folder or backends folder would be used instead.
            for var in [install_ocr::INSTALL_FROM_ENV, "MOKURO_BACKENDS_DIR"] {
                if std::env::var_os(var).is_some_and(|v| !v.is_empty()) {
                    eprintln!("skipped: {var} is set here");
                    return;
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("packs");
            std::fs::create_dir_all(&folder).unwrap();
            let name =
                install_ocr::pack_file_name(bunko_update::TARGET, "cpu", bunko_core::VERSION);
            std::fs::write(folder.join(&name), b"not a pack archive").unwrap();
            let storage = dir.path().join("storage");
            let config = dir.path().join("config.yaml");
            std::fs::write(
                &config,
                format!(
                    "storage:\n  base_path: {:?}\nocr:\n  local_processing: true\n  backend: cpu\n  autobench: false\n  install_from: {:?}\n",
                    storage.display().to_string(),
                    folder.display().to_string()
                ),
            )
            .unwrap();
            let m = ServerMachine::new(config, storage, None, None, Default::default());
            let v = setup_ocr(&m, "cpu");
            let pack = &v["pack"];
            assert_eq!(pack["source"], "folder", "{v:#}");
            assert_eq!(pack["bytes"], json!(18), "{v:#}");
            // Said, and said to be unknown (not merely left out).
            assert_eq!(pack.get("external_bytes"), Some(&Value::Null), "{v:#}");
            assert_eq!(pack["external_included"], false, "{v:#}");
        }

        /// The install the setup asked for is the wizard's to resume into (`asked`)
        /// until setup ends; an asked-for install that has not succeeded stays asked
        /// for (its retries are capped by `ASKED_STARTS`).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_setups_install_is_its_own_until_setup_ends() {
            let dir = tempfile::tempdir().unwrap();
            let (_, worker, root) = server(dir.path());
            let config_path = dir.path().join("config.yaml");
            let installer = crate::ocr_install::Installer::isolated(
                crate::ocr_install::Who::Library {
                    config_path: config_path.clone(),
                    backend: None,
                },
                dir.path().join("no-such-program"),
            )
            .with_probe(|_| crate::ocr_install::Lack {
                need: install_ocr::Need::Install {
                    variant: "cpu".into(),
                    reason: "no pack".into(),
                },
                models: false,
                variant: "cpu".into(),
            });
            let m = ServerMachine::new(
                config_path,
                dir.path().join("storage"),
                None,
                Some(installer),
                worker,
            );
            // Nothing asked: an install of this server is no step of the setup.
            assert_eq!(install_status(&m)["asked"], false);
            std::fs::create_dir_all(&root).unwrap();
            InstallRequest {
                asked: true,
                asked_failures: 1,
                ..InstallRequest::default()
            }
            .write(&root)
            .unwrap();
            std::fs::write(root.join(crate::ocr_install::SETUP_INSTALL_FILE), "").unwrap();
            assert_eq!(install_status(&m)["asked"], true);
            setup_done(&m);
            assert_eq!(install_status(&m)["asked"], false);
            assert!(InstallRequest::read(&root).is_some_and(|r| r.asked));
        }

        /// Remove takes every pack of this server's storage out and says what it did;
        /// what the setup asked of the next install goes with them.
        #[test]
        fn remove_takes_every_pack_and_says_so() {
            let dir = tempfile::tempdir().unwrap();
            let storage = dir.path().join("storage");
            let root = storage.join("backends");
            crate::pack_removal::tests::pack(&root, "torch-rocm7.1-2.13.0", "rocm7.1");
            crate::pack_removal::tests::pack(&root, "vulkan-0.8.0", "vulkan");
            InstallRequest::default().write(&root).unwrap();
            let m = ServerMachine::new(
                dir.path().join("config.yaml"),
                storage.clone(),
                None,
                None,
                Default::default(),
            );
            assert_eq!(target(&m, &m.config()).backends_dir(), root);
            assert_eq!(m.remove_refused(), None);
            let v = m.remove().unwrap();
            let mut removed: Vec<String> = v["removed"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_string())
                .collect();
            removed.sort();
            assert_eq!(removed, ["torch-rocm7.1-2.13.0", "vulkan-0.8.0"]);
            assert_eq!(v["failed"], json!([]));
            assert!(bunko_update::backend::installed(&root).is_empty());
            assert!(!InstallRequest::path(&root).exists());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vendor_the_card_name_carries_is_not_said_twice() {
        assert_eq!(
            card_name("NVIDIA", "NVIDIA GeForce RTX 3070"),
            "NVIDIA GeForce RTX 3070"
        );
        assert_eq!(
            card_name("NVIDIA", "nvidia GeForce GTX 1080"),
            "nvidia GeForce GTX 1080"
        );
        assert_eq!(
            card_name("NVIDIA", "GeForce RTX 3070"),
            "NVIDIA card (GeForce RTX 3070)"
        );
        assert_eq!(card_name("AMD", "gfx1201"), "AMD card (gfx1201)");
        assert_eq!(
            card_name("AMD", "AMD Radeon RX 9070 XT"),
            "AMD Radeon RX 9070 XT"
        );
        // A vendor that is only the start of a word is no vendor prefix.
        assert_eq!(card_name("AMD", "AMDX 1"), "AMD card (AMDX 1)");
    }

    #[test]
    fn jobs_are_a_fixed_list() {
        let dir = tempfile::tempdir().unwrap();
        let m = ServerMachine::new(
            dir.path().join("config.yaml"),
            dir.path().to_path_buf(),
            None,
            #[cfg(feature = "ocr")]
            None,
            #[cfg(feature = "ocr")]
            Default::default(),
        );
        assert!(m.start_job("rm", None).is_err());
        assert!(m.start_job("models-download", Some("../x")).is_err());
        let log = m.logs(5);
        assert_eq!(log["text"], "");
        assert!(log["error"].is_string());
        assert!(m.job(1, 0).is_none());
    }

    #[test]
    fn a_setup_only_config_moves_aside_and_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.yaml");
        // Configured by the environment only: nothing to move.
        assert_eq!(move_config_aside(&cfg).unwrap(), None);
        std::fs::write(&cfg, "server: {}\n").unwrap();
        let first = move_config_aside(&cfg).unwrap().unwrap();
        assert_eq!(first, dir.path().join("config.yaml.before-processor"));
        assert!(!cfg.exists());
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "server: {}\n");
        std::fs::write(&cfg, "second\n").unwrap();
        let second = move_config_aside(&cfg).unwrap().unwrap();
        assert_eq!(second, dir.path().join("config.yaml.before-processor.2"));
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "server: {}\n");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second\n");
    }

    #[test]
    fn processor_yaml_goes_beside_the_servers_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("x").join("config.yaml");
        assert_eq!(
            processor_config_beside(&cfg),
            dir.path().join("x").join("processor.yaml")
        );
        assert!(!is_default_config(&cfg));
        let default = bunko_core::storage::default_config_path();
        assert!(is_default_config(&default));
        assert_eq!(
            processor_config_beside(&default),
            crate::machine::default_processor_config()
        );
    }
}
