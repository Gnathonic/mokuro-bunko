//! The pack's state behind the C ABI: the device catalog, the GPUs ncnn serves, and
//! loaded recognizers.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

use bunko_torch::abi::{
    BT_ABI_VERSION, DeviceEntry, DevicesReport, InitConfig, LoadInfo, LoadOptions,
};
use bunko_vlm::{Device, Precision, RecognizerInfo, Rgb};

use crate::backend::{DeviceKind, LoadRequest, NCNN, VkDevice, VkRecognizer};
use crate::{VkError, probe};

pub struct State {
    pub catalog: Vec<VkDevice>,
    /// ncnn is built in (the `ncnn` feature).
    pub ncnn: bool,
    /// The catalog entries ncnn serves.
    pub served: Vec<usize>,
    pub warnings: Vec<String>,
}

static STATE: OnceLock<State> = OnceLock::new();

pub fn init(_cfg: &InitConfig) -> Result<(), VkError> {
    STATE.get_or_init(|| {
        let mut warnings = Vec::new();
        let catalog = probe::probe().unwrap_or_else(|e| {
            warnings.push(e);
            Vec::new()
        });
        let ncnn = cfg!(feature = "ncnn");
        if !ncnn {
            warnings.push("this Vulkan pack has no runtime built in".into());
        }
        #[cfg(feature = "ncnn")]
        let served = crate::ncnn::serves(&catalog);
        #[cfg(not(feature = "ncnn"))]
        let served = Vec::new();
        State {
            catalog,
            ncnn,
            served,
            warnings,
        }
    });
    Ok(())
}

pub fn state() -> Result<&'static State, VkError> {
    STATE
        .get()
        .ok_or_else(|| VkError::Arg("bt_init was not called".into()))
}

/// See `bv_shutdown`.
pub fn shutdown() {
    let trace = std::env::var_os("BUNKO_VULKAN_TRACE").is_some();
    if trace {
        eprintln!("bv_shutdown: start");
    }
    #[cfg(feature = "ncnn")]
    if STATE.get().is_some_and(|s| s.ncnn) {
        bunko_ncnn::shutdown();
        if trace {
            eprintln!("bv_shutdown: ncnn instance destroyed");
        }
    }
}

/// The runtime's name and version (empty when none is built in).
pub fn versions(s: &State) -> String {
    #[cfg(feature = "ncnn")]
    if s.ncnn {
        return crate::ncnn::version();
    }
    let _ = s;
    String::new()
}

/// Every catalog GPU ncnn serves, as `gpu:<catalog index>`, its `backends` `["ncnn"]`.
/// No CPU entry: the host's CPU recognizers come from its libtorch pack.
pub fn devices() -> Result<DevicesReport, VkError> {
    let s = state()?;
    let devices = s
        .catalog
        .iter()
        .filter(|d| d.kind != DeviceKind::Cpu)
        .filter(|d| s.served.contains(&d.index))
        .map(|d| DeviceEntry {
            id: format!("gpu:{}", d.index),
            kind: "vulkan".into(),
            name: d.name.clone(),
            arch: d.pci_id(),
            vram_mb: Some(d.vram_mb),
            pci: d.pci.clone(),
            formats: vec!["fp32".into()],
            driver: Some(d.driver.clone()),
            uuid: Some(d.uuid.clone()),
            backends: vec![NCNN.to_string()],
            ..Default::default()
        })
        .collect();
    let mut warnings = s.warnings.clone();
    for d in s.catalog.iter().filter(|d| d.kind == DeviceKind::Cpu) {
        warnings.push(format!("{} is a software rasterizer: not used", d.name));
    }
    Ok(DevicesReport {
        abi: BT_ABI_VERSION,
        torch: versions(s),
        gpu_backend: Some("vulkan".into()),
        devices,
        warnings,
    })
}

pub struct Handle {
    rec: Box<dyn VkRecognizer>,
    info: LoadInfo,
}

/// Test hook (the host's crash-safety tests): `BUNKO_VULKAN_ABORT=ncnn` aborts the
/// process in a read, as a crash in a driver would.
pub const ABORT_ENV: &str = "BUNKO_VULKAN_ABORT";

impl Handle {
    pub fn info(&self) -> &LoadInfo {
        &self.info
    }

    pub fn read(&self, crops: &[&Rgb], caps: Option<&[u32]>) -> Result<Vec<String>, VkError> {
        if std::env::var(ABORT_ENV).is_ok_and(|r| r == NCNN) {
            eprintln!("{ABORT_ENV}={NCNN}: aborting in a read");
            std::process::abort();
        }
        let out = self.rec.read_crops(crops, caps).map_err(VkError::Run)?;
        if out.len() != crops.len() {
            return Err(VkError::Run(format!(
                "{} texts for {} crops",
                out.len(),
                crops.len()
            )));
        }
        Ok(out)
    }
}

/// What the recognizer of `engine` reports about itself on a Vulkan GPU.
pub fn recognizer_info(engine: &str, gpu: u8, budget: u32) -> Result<RecognizerInfo, VkError> {
    use bunko_vlm::{hayai, paddle};
    let device = Device::Gpu(gpu);
    Ok(match engine {
        "hayai-nova" => RecognizerInfo {
            engine: "hayai-nova",
            recognizer: hayai::REPO,
            repos: vec![
                (hayai::REPO, hayai::REVISION),
                (hayai::VISION_REPO, hayai::VISION_REVISION),
            ],
            precision: Precision::Fp32,
            device,
            second_read: false,
            token_caps: false,
            default_max_tokens: hayai::MAX_NEW_TOKENS as u32,
            batch: hayai::BATCH,
            patch_budget: Some(budget),
        },
        "paddle-manga" => RecognizerInfo {
            engine: "paddle-manga",
            recognizer: paddle::LORA_REPO,
            repos: vec![
                (paddle::BASE_REPO, paddle::BASE_REVISION),
                (paddle::LORA_REPO, paddle::LORA_REVISION),
            ],
            precision: Precision::Fp32,
            device,
            second_read: true,
            token_caps: true,
            default_max_tokens: paddle::DEFAULT_MAX_NEW_TOKENS,
            batch: 1,
            patch_budget: None,
        },
        other => return Err(VkError::Arg(format!("unknown engine {other}"))),
    })
}

/// `bt_load`: `device` is `gpu:<catalog index>`; `opts.backend` names the runtime (the
/// ABI's field: unset or `ncnn`, the only one). fp32 only.
pub fn load(
    engine: &str,
    model_dir: &Path,
    precision: &str,
    device: &str,
    opts: &LoadOptions,
) -> Result<Handle, VkError> {
    let s = state()?;
    if precision != "fp32" {
        return Err(VkError::Arg(format!(
            "the Vulkan runtime computes in fp32 only (asked for {precision})"
        )));
    }
    let index: usize = device
        .strip_prefix("gpu:")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| VkError::Arg(format!("bad device {device} (want gpu:<n>)")))?;
    let dev = s
        .catalog
        .iter()
        .find(|d| d.index == index)
        .ok_or_else(|| VkError::Arg(format!("no Vulkan device {device}")))?;
    if let Some(b) = opts.backend.as_deref().filter(|&b| b != NCNN) {
        return Err(VkError::Load(format!(
            "this Vulkan pack has no {b} runtime"
        )));
    }
    if !s.ncnn {
        return Err(VkError::Load(format!(
            "this Vulkan pack has no {NCNN} runtime"
        )));
    }
    if !s.served.contains(&index) {
        return Err(VkError::Load(format!(
            "{NCNN} cannot run on {} ({device})",
            dev.name
        )));
    }
    if crate::backend::model_files(engine).is_none() {
        return Err(VkError::Load(format!("{NCNN} has no {engine} loader")));
    }
    let missing = crate::backend::missing_files(engine, model_dir);
    if !missing.is_empty() {
        return Err(VkError::Load(format!(
            "{NCNN} {engine}: {} lacks {}",
            model_dir.display(),
            missing.join(", ")
        )));
    }
    let budget = opts.patch_budget.unwrap_or(512);
    let info = recognizer_info(engine, index.min(255) as u8, budget)?;
    let t0 = Instant::now();
    let rec = load_ncnn(&LoadRequest {
        engine,
        model_dir,
        device: dev,
        opts,
        info,
    })
    .map_err(VkError::Load)?;
    Ok(Handle {
        info: LoadInfo {
            engine: engine.into(),
            precision: "fp32".into(),
            device: device.into(),
            batch: rec.batch() as u32,
            load_seconds: t0.elapsed().as_secs_f64(),
            torch: versions(s),
            io: 0,
            weights: 0,
        },
        rec,
    })
}

#[cfg(feature = "ncnn")]
fn load_ncnn(req: &LoadRequest<'_>) -> Result<Box<dyn VkRecognizer>, String> {
    crate::ncnn::load(req)
}

#[cfg(not(feature = "ncnn"))]
fn load_ncnn(_req: &LoadRequest<'_>) -> Result<Box<dyn VkRecognizer>, String> {
    Err(format!("this Vulkan pack has no {NCNN} runtime"))
}
