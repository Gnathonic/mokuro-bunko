//! The C ABI between `mokuro-bunko` (which never links libtorch) and `libbunko_torch`
//! (built per backend pack against exactly that pack's libtorch), plus the `pack.json`
//! that describes a pack. Always built (no libtorch needed): the loader in
//! `bunko-engines` uses these types, the cdylib implements them.
//!
//! ```c
//! uint32_t bt_abi_version(void);
//! int32_t  bt_init(const char *config_json, char **err);          // once, before anything else
//! int32_t  bt_devices(char **json_out, char **err);               // DevicesReport
//! void    *bt_load(const char *engine, const char *model_dir, const char *precision,
//!                  const char *device, const char *opts_json, char **err);   // NULL on error
//! int32_t  bt_info(void *handle, char **json_out, char **err);    // LoadInfo
//! int32_t  bt_read(void *handle, const BtCrop *crops, size_t n, const uint32_t *caps,
//!                  char **json_out, char **err);                  // ["text", ...], one per crop
//! void     bt_free(void *handle);
//! void     bt_free_str(char *s);
//!
//! // Optional (a pack may lack them; the loader looks each up by name).
//! // Text-box engines:
//! int32_t  bt_read_chars(void *handle, const BtCrop *crops, size_t n,
//!                        char **json_out, char **err);            // [CharsRead, ...], one per crop
//! // The block detector (animetext-blocks):
//! int32_t  bt_detect_blocks(void *handle, const BtCrop *canvases, size_t n, float min_score,
//!                           char **json_out, char **err);         // [DetectOut, ...], one per canvas
//! // For tests and leak checks:
//! int32_t  bt_live_objects(char **json_out, char **err);           // LiveObjects
//! ```
//!
//! `bt_read_chars` answers one [`CharsRead`] per crop, in crop order:
//! `{"text":"...","chars":[["字",x0,y0,x1,y1,score], ...] | null}`, boxes in crop
//! pixels, `chars` null for nar-small. charspot-small's `text` is its characters joined;
//! its `chars` is null only for a crop the pack did not read (more characters than its
//! tail graph takes, which a prepared crop never has): the caller reads that crop on
//! its CPU route. A crop of zero width or height (its `data` may be null) reads `""`
//! without a model call. On a hayai-nova or paddle-manga handle it is [`BT_ERR_ARG`].
//! `bt_read` on a text-box handle returns the texts.
//!
//! `bt_detect_blocks` answers one [`DetectOut`] per canvas, in canvas order:
//! `{"n":N,"cand":[[cx,cy,w,h,score], ...]}`, the network's `N` candidates scored
//! `min_score` or more, in its output's index order, in canvas pixels. A canvas is the
//! host's letterboxed page, RGB8, both sides positive multiples of 32 and at most 640;
//! any other is [`BT_ERR_ARG`]. `bt_read` and `bt_read_chars` on a detector handle, and
//! `bt_detect_blocks` on a recognizer handle, are [`BT_ERR_ARG`].
//!
//! Rules: no tensor crosses the boundary, only RGB8 crops in and UTF-8 JSON out. Every
//! string the library hands out (`json_out`, `err`) is freed with `bt_free_str`. A
//! handle may be used by any number of threads at once (`bt_read` serialises the device
//! work inside); `bt_free` must not race a `bt_read` on the same handle. A panic never
//! crosses the boundary (it becomes [`BT_ERR_PANIC`]).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The ABI this crate implements. Bumped on any change to the functions above or to
/// the meaning of their JSON.
pub const BT_ABI_VERSION: u32 = 1;

/// Success.
pub const BT_OK: i32 = 0;
/// Bad arguments (null pointers, unknown engine/precision/device, malformed JSON).
pub const BT_ERR_ARG: i32 = 1;
/// A model or library could not be loaded.
pub const BT_ERR_LOAD: i32 = 2;
/// Inference failed.
pub const BT_ERR_RUN: i32 = 3;
/// The library panicked (a bug); the handle should be dropped.
pub const BT_ERR_PANIC: i32 = 4;

/// Exported symbol names, as the loader looks them up.
pub mod symbols {
    pub const ABI_VERSION: &[u8] = b"bt_abi_version\0";
    pub const INIT: &[u8] = b"bt_init\0";
    pub const DEVICES: &[u8] = b"bt_devices\0";
    pub const LOAD: &[u8] = b"bt_load\0";
    pub const INFO: &[u8] = b"bt_info\0";
    pub const READ: &[u8] = b"bt_read\0";
    pub const FREE: &[u8] = b"bt_free\0";
    pub const FREE_STR: &[u8] = b"bt_free_str\0";
    /// Optional: packs before 0.8 lack it.
    pub const READ_CHARS: &[u8] = b"bt_read_chars\0";
    /// Optional: packs before 0.8 lack it.
    pub const DETECT_BLOCKS: &[u8] = b"bt_detect_blocks\0";
    /// Optional: packs before 0.8.0-beta.4 lack it.
    pub const LIVE_OBJECTS: &[u8] = b"bt_live_objects\0";
}

/// `bt_live_objects`.
pub type LiveObjectsFn =
    unsafe extern "C" fn(*mut *mut std::ffi::c_char, *mut *mut std::ffi::c_char) -> i32;

/// What a pack holds for the engines loaded now, as `bt_live_objects` answers. All 0 once
/// every handle is freed; anything else is a leak.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveObjects {
    /// Handles of `bt_load` not freed.
    pub engines: i64,
    /// Compiled packages (graphs) loaded.
    pub packages: i64,
    /// Tensor handles made for the weights bound to those packages.
    pub weight_handles: i64,
}

/// `bt_read_chars`.
pub type ReadCharsFn = unsafe extern "C" fn(
    *mut std::ffi::c_void,
    *const BtCrop,
    usize,
    *mut *mut std::ffi::c_char,
    *mut *mut std::ffi::c_char,
) -> i32;

/// `bt_detect_blocks`.
pub type DetectBlocksFn = unsafe extern "C" fn(
    *mut std::ffi::c_void,
    *const BtCrop,
    usize,
    f32,
    *mut *mut std::ffi::c_char,
    *mut *mut std::ffi::c_char,
) -> i32;

/// The package I/O id (`bunko.io`) of the block detector's graph (animetext-blocks).
/// `bt_info` reports `io: 0` for its handles.
pub const DETECT_IO: &str = "detect-1";

/// One canvas's `bt_detect_blocks` result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DetectOut {
    /// The network's candidate count for this canvas (before the score filter).
    pub n: usize,
    /// The candidates scored `min_score` or more, in the output's index order:
    /// `[cx, cy, w, h, score]` in canvas pixels.
    pub cand: Vec<[f32; 5]>,
}

/// The package I/O id (`bunko.io`) of the text-box engines' graphs (nar-small,
/// charspot-small). `bt_info` reports `io: 0` for their handles.
pub const TEXTBOX_IO: &str = "textbox-1";

/// One crop's `bt_read_chars` result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CharsRead {
    pub text: String,
    /// Each character with its box in crop pixels; `None` for nar-small (no boxes), and
    /// for a charspot-small crop this pack did not read (the caller's CPU route reads it).
    pub chars: Option<Vec<CharEntry>>,
}

/// A character and its box in crop pixels: `(char, x0, y0, x1, y1, score)`, a JSON array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CharEntry(pub String, pub f32, pub f32, pub f32, pub f32, pub f32);

/// One crop: tightly packed RGB8 rows (`width * 3` bytes each), `height` rows.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BtCrop {
    pub data: *const u8,
    pub width: u32,
    pub height: u32,
}

/// `bt_init` configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitConfig {
    /// The pack's `lib/` directory: the GPU half of libtorch (`libtorch_cuda` /
    /// `libtorch_hip`) and the vendor runtime are loaded from here. `None`: by name
    /// through the library's own search path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_dir: Option<String>,
    /// Skip the GPU half even when the pack has one (CPU-only use of a GPU pack).
    #[serde(default)]
    pub cpu_only: bool,
    /// The GPU architectures the pack's ROCm kernels were built for
    /// (`pack.json` `requires.gpu_archs`); decides `HSA_OVERRIDE_GFX_VERSION`
    /// ([`prepare_rocm_env`]). Empty: [`ROCM_DEFAULT_ARCHS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_archs: Vec<String>,
}

/// What `bt_devices` reports.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DevicesReport {
    pub abi: u32,
    /// The libtorch the library was built against, e.g. `2.13.0+rocm7.1`.
    pub torch: String,
    /// `cuda`, `rocm` or none: the GPU half that `bt_init` loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_backend: Option<String>,
    /// The CPU first, then every GPU in libtorch's order (`gpu:<n>` = torch device n).
    pub devices: Vec<DeviceEntry>,
    /// Why the GPU half or a probe failed, for the log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One device.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceEntry {
    /// `cpu` or `gpu:<n>` (n = the libtorch device index).
    pub id: String,
    /// `cpu`, `cuda` or `rocm`.
    pub kind: String,
    /// Marketing name (`NVIDIA GeForce RTX 4090`, `AMD Radeon RX 9070 XT`) or CPU model.
    pub name: String,
    /// `sm_89`, `gfx1201` (HSA_OVERRIDE_GFX_VERSION applied), `x86_64` / `aarch64`.
    pub arch: String,
    /// CPU features that decide which compiled package runs (`avx2`, `fma`, `avx512f`,
    /// `avx512_bf16`, `amx_bf16`, `neon`, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isa: Vec<String>,
    /// Device memory in MiB (GPUs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vram_mb: Option<u64>,
    /// PCI bus id (GPUs), e.g. `0000:03:00.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci: Option<String>,
    /// The precisions this device computes in: `fp32` always; GPUs `fp16` and `bf16`
    /// (0.5.2's torch probe said yes on every CUDA/ROCm card); the CPU `bf16` only on
    /// x86-64-v4 hosts with AVX512_BF16 (what the bf16 CPU packages are compiled for).
    pub formats: Vec<String>,
    /// The driver (Vulkan pack: `radv Mesa 25.2.4`), when the library knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// A stable identity of the GPU across runs (Vulkan pack: the device UUID), for
    /// caching what was learned about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// Vulkan pack: the sub-backends that can run on this device (`ncnn`),
    /// in the library's own order. Empty for a libtorch pack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backends: Vec<String>,
}

/// `bt_load` options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadOptions {
    /// The model's `tokenizer.json`.
    pub tokenizer: String,
    /// Vulkan pack: which sub-backend loads the engine (`ncnn`); a libtorch
    /// pack ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// hayai-nova: f32 SigLIP2 position table (`hayai-nova/pos-table`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos_table: Option<String>,
    /// hayai-nova: f32 decoder token embeddings; paddle-manga: the f32 (or f16) input
    /// embedding table, cast to the model precision on load (not needed when the
    /// packages' weights carry it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embeddings: Option<String>,
    /// hayai-nova `max_num_patches`, 1 to 512 (the packages' patch axis; packs before
    /// 0.8.0 read 512 only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_budget: Option<u32>,
    /// CPU threads for the AOTInductor CPU kernels and ATen (OpenMP), set on every
    /// `bt_read` thread. 0 = libtorch's default.
    #[serde(default)]
    pub threads: u32,
    /// Graph files when they are not `<model_dir>/{vision,prefill,step}.pt2`. A `.pt2`
    /// may be the zip AOTInductor writes or that zip unpacked into a directory (loaded
    /// in place, no extraction to the temp directory).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// Where `.pt2` zips are unpacked (once, then loaded in place). Default:
    /// `<model_dir>/.unpacked`. Unpacked package directories need none of this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    /// The shared weights files of weightless (GPU) packages. Default: every
    /// `weights-*.safetensors` in the parent of `model_dir` (`<engine>/<precision>/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<Vec<String>>,
    /// Text-box engines: the largest batch of one graph run, below the package's own
    /// (`bunko.max_batch`) on small GPUs. `None`: the package's. Never serialised when
    /// unset, so packs before it see the options they know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_batch: Option<u32>,
}

/// `bt_info`: what a loaded handle is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadInfo {
    pub engine: String,
    pub precision: String,
    pub device: String,
    /// Crops per generation batch.
    pub batch: u32,
    pub load_seconds: f64,
    pub torch: String,
    /// The packages' graph I/O contract (`bunko.io`; 1 = the shootout's).
    #[serde(default)]
    pub io: u32,
    /// Weight tensors bound from the weights files (0: the packages carry their own).
    #[serde(default)]
    pub weights: u32,
}

/// `pack.json` format this build reads.
pub const PACK_FORMAT: u32 = 1;
/// The file name of a pack's description.
pub const PACK_JSON: &str = "pack.json";

/// A backend pack: `<storage>/backends/torch-<variant>-<torch version>/pack.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackManifest {
    /// [`PACK_FORMAT`].
    pub format: u32,
    /// `cpu`, `cu130` or `rocm7.1`.
    pub variant: String,
    /// The libtorch version, e.g. `2.13.0`.
    pub torch: String,
    /// The [`BT_ABI_VERSION`] the library implements.
    pub abi: u32,
    /// `std::env::consts::OS` / `ARCH` of the build: `linux`, `windows`, `macos`;
    /// `x86_64`, `aarch64`.
    pub os: String,
    pub arch: String,
    /// The cdylib, relative to the pack (`libbunko_torch.so`, `bunko_torch.dll`, ...).
    pub library: String,
    /// The libtorch runtime directory, relative to the pack.
    #[serde(default = "default_lib_dir")]
    pub lib_dir: String,
    /// Every file of the pack (for install-time verification).
    #[serde(default)]
    pub files: Vec<PackFile>,
    /// What the host must provide (only the fields the loader reads).
    #[serde(default)]
    pub requires: PackRequires,
    /// The mokuro-bunko release the pack was built by. A build opens the packs of
    /// [`OLDEST_PACK_RELEASE`] up to its own release ([`PackManifest::check_release`]);
    /// empty in a pack built outside a release (a development pack), which any build
    /// accepts.
    #[serde(default)]
    pub bunko_version: String,
}

/// The oldest mokuro-bunko release whose backend packs (libtorch and Vulkan) a build of
/// this source opens. A pack is compiled from bunko-torch, bunko-vlm, bunko-vulkan and
/// bunko-ncnn, with the libtorch, wheels, ncnn and layout that xtask's `torch_specs.rs`,
/// `torch_pack.rs` and `vulkan_pack.rs` pin; bunko-ocr is no part of its cdylib and is an
/// input only for its model manifests (`torch_models.json`, `vulkan_models.json`). While
/// none of that changes, the packs of earlier releases are the packs this release would
/// build, and an update keeps the installed one instead of downloading gigabytes again.
///
/// When a change to those sources is one an older pack lacks (a fix inside the cdylib, a
/// new libtorch), set this to the release being made: older packs are then refused and
/// `install-ocr` fetches this release's. The test `pack_inputs` (bunko-torch) fails on
/// any change to those files until it is decided either way. Packs of 0.7.0 differ (0.7.1
/// changed bunko-torch and the pack script); packs of 0.7.1 to 0.7.3 leak a libtorch
/// recognizer's weights on every session (0.7.4 frees them when the recognizer is dropped).
///
/// 0.8 adds the text-box and block-detector routes and hayai budgets below 512, which
/// older packs lack: backend packs are tied to the release, so a 0.7.x pack is refused
/// and the install paths (start-up, `install-ocr --if-needed`, an update's prefetch)
/// bring this release's pack before OCR uses the backend. The floor first moved to
/// 0.8.0-beta.1, the workspace version of the commit that moved it.
///
/// 0.8.0-beta.2 moves it again: beta.1's NVIDIA (`cu130`) pack carries only cuDNN's
/// dispatcher library, but the 0.8 CUDA graphs with convolutions (the AnimeText block
/// detector, charspot-small's dense graph) make the dispatcher load cuDNN's component
/// libraries by name on the first convolution, and without them it ends the process.
/// beta.2's pack carries them, so a beta.2 build refuses beta.1's packs (every variant:
/// the floor is per release) and installs its own.
pub const OLDEST_PACK_RELEASE: &str = "0.8.0-beta.2";

/// Whether a build of mokuro-bunko `release` opens a pack built by `pack_version`: a
/// release from [`OLDEST_PACK_RELEASE`] up to `release` itself (never a later one: an
/// older build cannot know what a newer pack changed), a leading `v` ignored. An empty
/// version is a development pack and passes; a version that is not semver passes only
/// when it is exactly `release`.
pub fn release_opens_pack(pack_version: &str, release: &str) -> bool {
    opens(pack_version, release, OLDEST_PACK_RELEASE)
}

fn opens(pack_version: &str, release: &str, oldest: &str) -> bool {
    let p = pack_version.trim().trim_start_matches('v');
    let r = release.trim().trim_start_matches('v');
    if p.is_empty() || p == r {
        return true;
    }
    let (Ok(p), Ok(r), Ok(oldest)) = (
        semver::Version::parse(p),
        semver::Version::parse(r),
        semver::Version::parse(oldest),
    ) else {
        return false;
    };
    oldest <= p && p <= r
}

/// `pack.json` `requires` (the loader's part of it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackRequires {
    /// GPU architectures the ROCm runtime's kernels were built for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_archs: Vec<String>,
}

fn default_lib_dir() -> String {
    "lib".into()
}

/// One file of a pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackFile {
    /// Relative to the pack, `/`-separated.
    pub path: String,
    pub size: u64,
    /// Lowercase hex sha256.
    pub sha256: String,
}

/// Why a pack cannot be used here.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackError {
    #[error("pack.json is not valid: {0}")]
    Malformed(String),
    #[error("pack.json format {0} is not supported (this build reads format {PACK_FORMAT})")]
    Format(u32),
    #[error(
        "the backend pack is from mokuro-bunko {found}, this is {wanted}, which opens the packs of {OLDEST_PACK_RELEASE} to {wanted}; run 'mokuro-bunko install-ocr' (with automatic updates on, an update installs it)"
    )]
    Release { found: String, wanted: String },
    #[error("the pack implements backend ABI {found}, this mokuro-bunko needs ABI {wanted}")]
    Abi { found: u32, wanted: u32 },
    #[error("the pack is for {found}, this machine is {wanted}")]
    Platform { found: String, wanted: String },
    #[error("unsafe path in pack.json: {0}")]
    Path(String),
}

/// A pack-relative path with no way out of the pack (no `..`, not absolute).
pub fn safe_relative(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('\\')
        && !p.contains(':')
        && p.split(['/', '\\']).all(|c| !c.is_empty() && c != "..")
}

impl PackManifest {
    pub fn parse(text: &str) -> Result<PackManifest, PackError> {
        serde_json::from_str(text).map_err(|e| PackError::Malformed(e.to_string()))
    }

    /// Whether this pack can be loaded by this build on this machine (ABI, format, OS,
    /// architecture, paths). It does not touch the files.
    pub fn check(&self) -> Result<(), PackError> {
        if self.format != PACK_FORMAT {
            return Err(PackError::Format(self.format));
        }
        // The ABI is the second line after the release (`check_release`, which the
        // loader runs first with its own version): a development pack (no release) of
        // another generation still cannot be called into.
        if self.abi != BT_ABI_VERSION {
            return Err(PackError::Abi {
                found: self.abi,
                wanted: BT_ABI_VERSION,
            });
        }
        let here = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let pack = format!("{}-{}", self.os, self.arch);
        if pack != here {
            return Err(PackError::Platform {
                found: pack,
                wanted: here,
            });
        }
        for p in std::iter::once(&self.library)
            .chain(std::iter::once(&self.lib_dir))
            .chain(self.files.iter().map(|f| &f.path))
        {
            if !safe_relative(p) {
                return Err(PackError::Path(p.clone()));
            }
        }
        Ok(())
    }

    /// [`release_opens_pack`] for `release` (the loading binary's version; the loader in
    /// bunko-engines runs this before [`PackManifest::check`]).
    pub fn check_release(&self, release: &str) -> Result<(), PackError> {
        if release_opens_pack(&self.bunko_version, release) {
            Ok(())
        } else {
            Err(PackError::Release {
                found: self.bunko_version.trim().to_string(),
                wanted: release.to_string(),
            })
        }
    }

    /// The directory name packs are installed under: `torch-<variant>-<torch>`.
    pub fn dir_name(&self) -> String {
        format!("torch-{}-{}", self.variant, self.torch)
    }

    /// Whether this is a GPU variant (CUDA or ROCm), which also runs on the CPU.
    pub fn is_gpu(&self) -> bool {
        self.variant != "cpu"
    }
}

/// The platform file name of the cdylib (`libbunko_torch.so`, `bunko_torch.dll`,
/// `libbunko_torch.dylib`).
pub fn library_file_name() -> String {
    format!(
        "{}bunko_torch{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

// ---------------------------------------------------------------------------
// Loading a pack's libtorch (used by the cdylib's `bt_init` and by the loader)

/// The CPU half, in dependency order, loaded from the pack before anything else: the
/// AOTInductor model libraries name these (and `libtorch` itself) as plain sonames and
/// carry no run path, so whatever is loaded under that name is what they bind to. If
/// the pack's copy were not loaded first, a system libtorch (`/usr/lib/libtorch.so`)
/// would be picked up.
pub fn core_libraries() -> &'static [&'static str] {
    if cfg!(target_os = "windows") {
        &["c10.dll", "torch_cpu.dll"]
    } else if cfg!(target_os = "macos") {
        &["libomp.dylib", "libc10.dylib", "libtorch_cpu.dylib"]
    } else {
        &["libgomp.so.1", "libc10.so", "libtorch_cpu.so"]
    }
}

/// The umbrella library the model libraries also need (it links the GPU half, so it is
/// loaded after it).
pub fn umbrella_library() -> &'static str {
    if cfg!(target_os = "windows") {
        "torch.dll"
    } else if cfg!(target_os = "macos") {
        "libtorch.dylib"
    } else {
        "libtorch.so"
    }
}

/// libtorch / c10 libraries mapped into this process from anywhere but `lib_dir`
/// (Linux: `/proc/self/maps`; elsewhere nothing is checked).
pub fn foreign_libraries(lib_dir: Option<&Path>) -> Vec<String> {
    let Some(dir) = lib_dir.and_then(|d| std::fs::canonicalize(d).ok()) else {
        return Vec::new();
    };
    let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    // address perms offset dev inode [path, which may contain spaces]
    let path_of = |l: &str| {
        let mut rest = l;
        for _ in 0..5 {
            rest = rest.trim_start().split_once(char::is_whitespace)?.1;
        }
        Some(rest.trim().to_string()).filter(|p| p.starts_with('/'))
    };
    for path in maps.lines().filter_map(path_of) {
        let p = Path::new(&path);
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        if !(name.starts_with("libtorch") || name.starts_with("libc10")) {
            continue;
        }
        let parent = p
            .parent()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .unwrap_or_default();
        if parent != dir && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// An error with its sources (`libloading` puts the dynamic loader's message in the
/// source: its own text is only "dlopen failed").
pub fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(src) = cur {
        let t = src.to_string();
        if !s.contains(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        cur = src.source();
    }
    s
}

/// A plain-language reason for a shared-library load failure that means "built for a
/// newer or different system", or `None` for anything else.
pub fn explain_load_error(msg: &str) -> Option<String> {
    let version_after = |tag: &str| {
        msg.find(tag).map(|i| {
            msg[i..]
                .split(|c: char| c == '\'' || c == '`' || c.is_whitespace() || c == ')')
                .next()
                .unwrap_or(tag)
                .to_string()
        })
    };
    if msg.contains("not found") {
        if let Some(v) = version_after("GLIBCXX_").or_else(|| version_after("CXXABI_")) {
            return Some(format!(
                "built for a newer system: needs the C++ runtime's {v}, which this system's libstdc++ lacks ({msg})"
            ));
        }
        if let Some(v) = version_after("GLIBC_") {
            return Some(format!(
                "built for a newer system: needs {v}, newer than this system's glibc ({msg})"
            ));
        }
    }
    if let Some(i) = msg.find(": cannot open shared object file") {
        let lib = msg[..i].rsplit([' ', '/']).next().unwrap_or("a library");
        return Some(format!(
            "{lib} is missing: neither the pack nor this system provides it (reinstall the pack with 'mokuro-bunko install-ocr'; 'mokuro-bunko doctor' lists missing host libraries) ({msg})"
        ));
    }
    if msg.contains("cannot enable executable stack") {
        return Some(format!(
            "the library asks for an executable stack, which this system refuses (glibc 2.41+, SELinux or a hardened kernel); it must be rebuilt with -z noexecstack ({msg})"
        ));
    }
    // Windows `LoadLibraryExW` errors (libloading's chain ends in "(os error N)").
    if msg.contains("(os error 126)") {
        return Some(format!(
            "a DLL it needs is missing: neither the pack's lib folder nor Windows provides it (reinstall the pack with 'mokuro-bunko install-ocr') ({msg})"
        ));
    }
    if msg.contains("(os error 193)") {
        return Some(format!(
            "not a valid 64-bit Windows DLL: the file is damaged or for another platform (reinstall the pack with 'mokuro-bunko install-ocr') ({msg})"
        ));
    }
    if msg.contains("(os error 1114)") {
        return Some(format!(
            "the DLL's start-up code failed (Windows error 1114): reinstall the pack with 'mokuro-bunko install-ocr --force'; if it keeps failing, damaged Windows system files ('sfc /scannow') or security software blocking it are the usual causes ({msg})"
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// The ROCm runtime's environment (set before it starts: before the pack's GPU half,
// and before `libtorch_cpu` of a ROCm build, which links the HIP runtime)

/// The variable that makes the ROCm runtime treat a card as another target.
pub const HSA_OVERRIDE_VAR: &str = "HSA_OVERRIDE_GFX_VERSION";
/// Where libdrm_amdgpu looks for `amdgpu.ids` (`:`-separated directories).
pub const ASIC_ID_PATHS_VAR: &str = "AMDGPU_ASIC_ID_TABLE_PATHS";
/// How MIOpen picks a convolution method for an input shape it has not met.
pub const MIOPEN_FIND_MODE_VAR: &str = "MIOPEN_FIND_MODE";
/// The find mode set when the user sets none: a shape with a find-db entry uses it, a
/// new one takes MIOpen's heuristic choice at once instead of timing every candidate
/// method first (the default, which costs seconds per new page size).
pub const MIOPEN_FIND_MODE: &str = "FAST";

/// The find mode [`prepare_rocm_env`] sets, given the variable's current value: None
/// when the user set one (an empty value counts as unset).
pub fn miopen_find_mode_for(current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    current
        .is_none_or(|v| v.is_empty())
        .then_some(MIOPEN_FIND_MODE)
}

/// The HIP runtime's (ROCclr's) size, in MiB, from which a copy between pageable host
/// memory and the card pins the host pages on the fly and lets the card's copy engine
/// read them directly; smaller copies go through the runtime's own staging buffers. A
/// `size_t` flag the runtime multiplies by 1 MiB (unset, it pins from 1 MiB).
pub const GPU_PINNED_MIN_XFER_VAR: &str = "GPU_PINNED_MIN_XFER_SIZE";
/// The size set when the user sets none: 1000000 MiB (about 1 TB), which no copy reaches,
/// so every upload is staged. Times 1 MiB it is far inside a 64-bit `size_t`. Without
/// it, a model's weights uploaded from pageable memory are read by the copy engine
/// while `malloc_trim` (the worker trims its C heap after loading and between pages)
/// may hand pages of that range back to the system: the card faults on an unmapped
/// page ("Memory access fault by GPU node"), the process aborts and the OCR worker
/// starts again. Staged copies run at the same speed.
pub const GPU_PINNED_MIN_XFER: &str = "1000000";

/// The pinning threshold [`prepare_rocm_env`] sets, given the variable's current value:
/// None when the user set one (an empty value counts as unset).
pub fn gpu_pinned_min_xfer_for(current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    current
        .is_none_or(|v| v.is_empty())
        .then_some(GPU_PINNED_MIN_XFER)
}

/// Whether the ROCm runtime offers itself to profilers (`0`: no).
pub const ROCPROFILER_REGISTER_VAR: &str = "ROCPROFILER_REGISTER_ENABLED";
/// The value set when the user sets none. libtorch's ROCm build carries a profiler that
/// attaches to every process and keeps a record of each GPU kernel a model registers,
/// also after the model is unloaded: a worker that loads engine after engine grew by it.
/// Nothing here reads those records.
pub const ROCPROFILER_REGISTER: &str = "0";

/// What [`prepare_rocm_env`] sets [`ROCPROFILER_REGISTER_VAR`] to, given its current
/// value: None when the user set one (an empty value counts as unset).
pub fn rocprofiler_register_for(current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    current
        .is_none_or(|v| v.is_empty())
        .then_some(ROCPROFILER_REGISTER)
}
/// The ROCm targets the packs' kernels are built for when `pack.json` does not say.
pub const ROCM_DEFAULT_ARCHS: &[&str] = &[
    "gfx1030", "gfx1100", "gfx1101", "gfx1102", "gfx1200", "gfx1201",
];

/// KFD's `gfx_target_version` (`100302`) → `gfx1032`.
pub fn gfx_from_target_version(v: u32) -> Option<String> {
    (v > 0).then(|| format!("gfx{}{}{:x}", v / 10000, (v / 100) % 100, v % 100))
}

/// `HSA_OVERRIDE_GFX_VERSION=10.3.0` → `gfx1030` (the code objects the runtime picks).
pub fn gfx_from_override(v: &str) -> Option<String> {
    let parts: Vec<u32> = v
        .trim()
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [ma, mi, st] => Some(format!("gfx{ma}{mi}{st:x}")),
        _ => None,
    }
}

/// The GPU targets the kernel's ROCm driver sees (`/sys/class/kfd/kfd/topology`),
/// CPU nodes left out.
pub fn kfd_gfx_targets(sysfs: &Path) -> Vec<String> {
    let nodes = sysfs.join("class/kfd/kfd/topology/nodes");
    let Ok(rd) = std::fs::read_dir(nodes) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.iter()
        .filter_map(|d| std::fs::read_to_string(d.join("properties")).ok())
        .filter_map(|props| {
            props.lines().find_map(|l| {
                let (k, v) = l.split_once(' ')?;
                (k == "gfx_target_version").then(|| v.trim().parse::<u32>().ok())?
            })
        })
        .filter_map(gfx_from_target_version)
        .collect()
}

/// 0.5.2's `rocm_gfx.override_for`: a card whose own target is not in the build but
/// whose family's `…0` target is (an RX 6600 is gfx1032, run as gfx1030) gets
/// `HSA_OVERRIDE_GFX_VERSION` = that family (`10.3.0`).
pub fn rocm_override_for(targets: &[String], built: &[String]) -> Option<String> {
    for t in targets {
        if built.contains(t) {
            continue;
        }
        let digits = t.strip_prefix("gfx")?;
        if digits.len() < 3 {
            continue;
        }
        let (major, minor) = (
            &digits[..digits.len() - 2],
            &digits[digits.len() - 2..digits.len() - 1],
        );
        if built.iter().any(|b| *b == format!("gfx{major}{minor}0")) {
            let (Ok(ma), Ok(mi)) = (major.parse::<u32>(), u32::from_str_radix(minor, 16)) else {
                continue;
            };
            return Some(format!("{ma}.{mi}.0"));
        }
    }
    None
}

/// What [`prepare_rocm_env`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RocmEnv {
    /// The variables set, as (name, value): for the log and `doctor`.
    pub set: Vec<(String, String)>,
    /// What went wrong and how it was worked around, for the log and the devices report.
    pub warnings: Vec<String>,
    /// Set when the process must not touch the GPU (the reason): the ROCm runtime would
    /// crash it at the first copy to the card. The CPU still works.
    pub gpu_off: Option<String>,
}

/// Prepares the environment of a pack's ROCm runtime; returns what was set (for the
/// log and `doctor`). Never overrides a value the user set, except a temporary folder
/// the runtime cannot use.
///
/// * `AMDGPU_ASIC_ID_TABLE_PATHS`: the pack's `share/libdrm`, then `/usr/share/libdrm`.
///   The libdrm_amdgpu that libtorch's ROCm build bundles otherwise looks for
///   `amdgpu.ids` under its build prefix only, walks the executable's directory tree
///   when that is missing (seconds), prints "(null): No such file or directory" and
///   names every card "AMD Radeon Graphics".
/// * `HSA_OVERRIDE_GFX_VERSION`: [`rocm_override_for`] the cards in the kfd topology
///   and the pack's built targets (`gpu_archs`, or [`ROCM_DEFAULT_ARCHS`]).
/// * `MIOPEN_FIND_MODE`: [`MIOPEN_FIND_MODE`] ([`miopen_find_mode_for`]): MIOpen
///   does not time every candidate convolution method for each new input shape (a
///   page size), which made the first pages over varied sizes many times slower.
/// * `GPU_PINNED_MIN_XFER_SIZE`: [`GPU_PINNED_MIN_XFER`] ([`gpu_pinned_min_xfer_for`]):
///   no host-to-card copy pins pageable memory on the fly, so a heap trim cannot pull a
///   page from under the card's copy engine (a GPU memory fault that ends the process).
/// * `ROCPROFILER_REGISTER_ENABLED`: [`ROCPROFILER_REGISTER`]
///   ([`rocprofiler_register_for`]): libtorch's bundled profiler does not attach, which
///   kept a record of every kernel of every model loaded.
/// * `TMPDIR`: see [`ensure_rocm_temp_dir`]; when no usable folder exists at all,
///   [`RocmEnv::gpu_off`] says why.
///
/// Must run before the ROCm runtime starts. It changes the process environment, so
/// it is called while the process loads its OCR backend, before any OCR thread runs.
pub fn prepare_rocm_env(pack_dir: &Path, gpu_archs: &[String]) -> RocmEnv {
    let mut env = RocmEnv::default();
    let mut dirs: Vec<String> = Vec::new();
    for d in [
        pack_dir.join("share/libdrm"),
        Path::new("/usr/share/libdrm").to_path_buf(),
    ] {
        if d.join("amdgpu.ids").is_file() {
            dirs.push(d.to_string_lossy().into_owned());
        }
    }
    let current = std::env::var(ASIC_ID_PATHS_VAR).unwrap_or_default();
    let have: Vec<&str> = current.split(':').filter(|p| !p.is_empty()).collect();
    let add: Vec<String> = dirs
        .into_iter()
        .filter(|d| !have.contains(&d.as_str()))
        .collect();
    if !add.is_empty() {
        let mut v = add;
        v.extend(have.iter().map(|s| s.to_string()));
        let value = v.join(":");
        // SAFETY: called while the backend loads, before the OCR threads that could read
        // the environment concurrently exist (see the function docs).
        unsafe { std::env::set_var(ASIC_ID_PATHS_VAR, &value) };
        env.set.push((ASIC_ID_PATHS_VAR.to_string(), value));
    }
    if std::env::var_os(HSA_OVERRIDE_VAR).is_none_or(|v| v.is_empty()) {
        let built: Vec<String> = if gpu_archs.is_empty() {
            ROCM_DEFAULT_ARCHS.iter().map(|s| s.to_string()).collect()
        } else {
            gpu_archs.to_vec()
        };
        if let Some(v) = rocm_override_for(&kfd_gfx_targets(Path::new("/sys")), &built) {
            // SAFETY: as above.
            unsafe { std::env::set_var(HSA_OVERRIDE_VAR, &v) };
            env.set.push((HSA_OVERRIDE_VAR.to_string(), v));
        }
    }
    if let Some(v) = miopen_find_mode_for(std::env::var_os(MIOPEN_FIND_MODE_VAR).as_deref()) {
        // SAFETY: as above.
        unsafe { std::env::set_var(MIOPEN_FIND_MODE_VAR, v) };
        env.set
            .push((MIOPEN_FIND_MODE_VAR.to_string(), v.to_string()));
    }
    if let Some(v) = gpu_pinned_min_xfer_for(std::env::var_os(GPU_PINNED_MIN_XFER_VAR).as_deref()) {
        // SAFETY: as above.
        unsafe { std::env::set_var(GPU_PINNED_MIN_XFER_VAR, v) };
        env.set
            .push((GPU_PINNED_MIN_XFER_VAR.to_string(), v.to_string()));
    }
    if let Some(v) = rocprofiler_register_for(std::env::var_os(ROCPROFILER_REGISTER_VAR).as_deref())
    {
        // SAFETY: as above.
        unsafe { std::env::set_var(ROCPROFILER_REGISTER_VAR, v) };
        env.set
            .push((ROCPROFILER_REGISTER_VAR.to_string(), v.to_string()));
    }
    match ensure_rocm_temp_dir(pack_dir) {
        TempDirFix::Usable => {}
        TempDirFix::Moved { from, to } => {
            let to = to.to_string_lossy().into_owned();
            env.warnings.push(format!(
                "{from} cannot be written to; the ROCm runtime compiles its copy kernels in \
                 a folder there and crashes at the first GPU copy without one: set \
                 {TMPDIR_VAR}={to}"
            ));
            env.set.push((TMPDIR_VAR.to_string(), to));
        }
        TempDirFix::NoneUsable { from, tried } => {
            env.gpu_off = Some(format!(
                "no folder the ROCm runtime can compile its copy kernels in ({from}; also \
                 tried {}): it would crash at the first GPU copy, so OCR runs on the CPU. Set \
                 {TMPDIR_VAR} to a writable folder and restart",
                tried
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    env
}

// ---------------------------------------------------------------------------
// The ROCm runtime's temporary folder
//
// Before its first copy to a card (its first stream) the HIP runtime builds its blit
// (copy) kernels with comgr, which makes a `comgr-XXXXXX` work folder in LLVM's
// `system_temp_directory` and writes the kernel source, a precompiled header and the
// bitcode there -- every process start, whatever comgr's cache holds. When the folder
// cannot be made (TMPDIR names a missing or read-only folder) the compile fails
// ("Couldn't create blit kernels!") and HIP's error path crashes the process (SIGSEGV
// in `amd::HostQueue::terminate` under `hip::Device::NullStream` or `hipStreamCreate`)
// instead of returning an error: ROCm 7.1 (the pack's) and 7.2 alike. Nothing
// in-process can catch that, so the folder is checked before the runtime starts.

/// The temporary-folder variable this module sets (it is the one LLVM reads first).
pub const TMPDIR_VAR: &str = "TMPDIR";
/// The variables LLVM's `system_temp_directory` reads, in its order; the first one set
/// wins even when it names nothing usable. Unset: `/tmp`.
const LLVM_TEMP_VARS: [&str; 4] = ["TMPDIR", "TMP", "TEMP", "TEMPDIR"];

/// Where the ROCm runtime would make its work folders, and what chose it
/// (`TMPDIR=/x`, or `/tmp (no TMPDIR set)`).
pub fn rocm_temp_dir() -> (PathBuf, String) {
    temp_dir_from(|v| std::env::var_os(v))
}

fn temp_dir_from(get: impl Fn(&str) -> Option<OsString>) -> (PathBuf, String) {
    for var in LLVM_TEMP_VARS {
        if let Some(v) = get(var) {
            let dir = PathBuf::from(&v);
            let from = format!("{var}={}", dir.display());
            return (dir, from);
        }
    }
    (PathBuf::from("/tmp"), "/tmp (no TMPDIR set)".into())
}

/// Whether a folder can be made in `dir` and a file written in that, as comgr does
/// there before its first compile (the probe is removed again).
pub fn temp_dir_usable(dir: &Path) -> bool {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let probe = dir.join(format!(
        ".mokuro-bunko-probe-{}-{}-{nanos}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if std::fs::create_dir(&probe).is_err() {
        return false;
    }
    let file = probe.join("probe");
    let ok = std::fs::write(&file, b"comgr").is_ok();
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_dir(&probe);
    ok
}

/// The folders tried, in order, when the runtime's own is unusable: `/tmp`, `/var/tmp`,
/// then `.tmp` beside the pack (in the backends folder the installer wrote the pack
/// to; made when needed).
fn temp_dir_fallbacks(pack_dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    if let Some(parent) = pack_dir.parent() {
        v.push(parent.join(".tmp"));
    }
    v
}

/// What [`ensure_rocm_temp_dir`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempDirFix {
    /// The runtime's temporary folder works: nothing changed.
    Usable,
    /// It did not (`from` says which and why it was chosen): `TMPDIR` now names `to`.
    Moved { from: String, to: PathBuf },
    /// Neither it nor any fallback works: the GPU must stay off.
    NoneUsable { from: String, tried: Vec<PathBuf> },
}

/// Makes sure the ROCm runtime gets a temporary folder it can make folders in (see the
/// section notes above): when its own is unusable, sets `TMPDIR` to the first usable of
/// [`temp_dir_fallbacks`]. Same contract as [`prepare_rocm_env`] (before the runtime
/// starts, before the OCR threads exist).
pub fn ensure_rocm_temp_dir(pack_dir: &Path) -> TempDirFix {
    let (dir, from) = rocm_temp_dir();
    // The fallback beside the pack is ours to make; nothing else is created.
    let ours = pack_dir.parent().map(|p| p.join(".tmp"));
    let fix = choose_temp_dir(&dir, from, &temp_dir_fallbacks(pack_dir), |d| {
        if Some(d) == ours.as_deref() {
            let _ = std::fs::create_dir_all(d);
        }
        temp_dir_usable(d)
    });
    if let TempDirFix::Moved { to, .. } = &fix {
        // SAFETY: as in `prepare_rocm_env`.
        unsafe { std::env::set_var(TMPDIR_VAR, to) };
    }
    fix
}

fn choose_temp_dir(
    dir: &Path,
    from: String,
    fallbacks: &[PathBuf],
    usable: impl Fn(&Path) -> bool,
) -> TempDirFix {
    if usable(dir) {
        return TempDirFix::Usable;
    }
    let tried: Vec<PathBuf> = fallbacks
        .iter()
        .filter(|f| f.as_path() != dir)
        .cloned()
        .collect();
    match tried.iter().find(|f| usable(f)) {
        Some(to) => TempDirFix::Moved {
            from,
            to: to.clone(),
        },
        None => TempDirFix::NoneUsable { from, tried },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> PackManifest {
        PackManifest {
            format: PACK_FORMAT,
            variant: "rocm7.1".into(),
            torch: "2.13.0".into(),
            abi: BT_ABI_VERSION,
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            library: library_file_name(),
            lib_dir: "lib".into(),
            files: vec![PackFile {
                path: "lib/libc10.so".into(),
                size: 1,
                sha256: "00".into(),
            }],
            requires: PackRequires::default(),
            bunko_version: RELEASE.into(),
        }
    }

    const RELEASE: &str = "0.8.0-test.1";

    #[test]
    fn a_build_opens_the_packs_of_releases_that_build_the_same_pack() {
        let mut m = manifest();
        m.check_release(RELEASE).unwrap();
        m.bunko_version = format!("v{RELEASE}");
        m.check_release(RELEASE).unwrap();
        // A development pack (built outside a release) passes.
        m.bunko_version = String::new();
        m.check_release(RELEASE).unwrap();
        // The releases from the oldest that builds the same pack up to the build's own.
        for v in ["0.7.1", "0.7.3", "v0.7.3", "0.8.0-beta.1", "0.8.0"] {
            assert!(opens(v, "0.8.0", "0.7.1"), "{v}");
        }
        assert!(opens("0.8.0-beta.1", "0.8.0-beta.2", "0.7.1"));
        // Older ones, and any newer than the build: it cannot know what those changed.
        for v in [
            "0.7.0",
            "0.7.0-beta.6",
            "0.6.9",
            "0.8.1",
            "0.8.0-rc.1",
            "0.9.0-alpha.1",
        ] {
            assert!(!opens(v, "0.8.0-beta.1", "0.7.1"), "{v}");
        }
        // A version that is not semver opens only in its own build.
        assert!(opens("custom", "custom", "0.7.1"));
        assert!(!opens("custom", "0.8.0", "0.7.1"));
        assert!(!opens("0.8.0", "custom", "0.7.1"));
        // This source's own floor and version.
        let this = env!("CARGO_PKG_VERSION");
        assert!(release_opens_pack(OLDEST_PACK_RELEASE, this));
        assert!(
            semver::Version::parse(OLDEST_PACK_RELEASE).unwrap()
                <= semver::Version::parse(this).unwrap(),
            "OLDEST_PACK_RELEASE {OLDEST_PACK_RELEASE} is later than this release {this}"
        );

        m.bunko_version = "0.6.9".into();
        let e = m.check_release(RELEASE).unwrap_err();
        assert_eq!(
            e,
            PackError::Release {
                found: "0.6.9".into(),
                wanted: RELEASE.into()
            }
        );
        let text = e.to_string();
        assert!(
            text.starts_with(&format!(
                "the backend pack is from mokuro-bunko 0.6.9, this is {RELEASE}, which opens the packs of {OLDEST_PACK_RELEASE} to {RELEASE}; "
            )),
            "{text}"
        );
        assert!(text.contains("install-ocr"), "{text}");
    }

    /// O3: packs are tied to the release. 0.8 refuses every 0.7.x pack; the floor first
    /// moved to 0.8.0-beta.1 (L11), then to 0.8.0-beta.2, whose NVIDIA pack carries the
    /// cuDNN libraries beta.1's lacks.
    #[test]
    fn the_floor_is_0_8_0_beta_2() {
        assert_eq!(OLDEST_PACK_RELEASE, "0.8.0-beta.2");
        for release in ["0.8.0-beta.2", "0.8.0"] {
            for old in ["0.7.4", "0.7.12", "0.8.0-beta.1", "v0.8.0-beta.1"] {
                assert!(!release_opens_pack(old, release), "{old} in {release}");
            }
            assert!(release_opens_pack("0.8.0-beta.2", release), "{release}");
            assert!(release_opens_pack("v0.8.0-beta.2", release), "{release}");
            assert!(
                release_opens_pack("", release),
                "a development pack in {release}"
            );
        }
        assert!(release_opens_pack("0.8.0", "0.8.0"));
        assert!(release_opens_pack("v0.8.0", "0.8.0"));
        // Never a later release's pack: a 0.8.0-beta.2 build refuses 0.8.0's.
        assert!(!release_opens_pack("0.8.0", "0.8.0-beta.2"));
        assert!(!release_opens_pack("v0.8.0", "0.8.0-beta.2"));
        assert!(release_opens_pack("0.8.0", "0.8.1"));
        assert!(!release_opens_pack("0.8.1", "0.8.0"));
        let e = PackError::Release {
            found: "0.8.0-beta.1".into(),
            wanted: "0.8.0".into(),
        }
        .to_string();
        assert!(
            e.contains("opens the packs of 0.8.0-beta.2 to 0.8.0") && e.contains("install-ocr"),
            "{e}"
        );
    }

    #[test]
    fn manifest_round_trips_and_checks() {
        let m = manifest();
        let text = serde_json::to_string(&m).unwrap();
        let back = PackManifest::parse(&text).unwrap();
        assert_eq!(back, m);
        back.check().unwrap();
        assert_eq!(back.dir_name(), "torch-rocm7.1-2.13.0");
        assert!(back.is_gpu());
    }

    #[test]
    fn bad_manifests_are_refused() {
        assert!(matches!(
            PackManifest::parse("{not json"),
            Err(PackError::Malformed(_))
        ));
        assert!(matches!(
            PackManifest::parse(r#"{"format": 1}"#),
            Err(PackError::Malformed(_))
        ));
        let mut m = manifest();
        m.abi = BT_ABI_VERSION + 1;
        assert!(matches!(m.check(), Err(PackError::Abi { .. })));
        let mut m = manifest();
        m.format = 9;
        assert_eq!(m.check(), Err(PackError::Format(9)));
        let mut m = manifest();
        m.os = "plan9".into();
        assert!(matches!(m.check(), Err(PackError::Platform { .. })));
        let mut m = manifest();
        m.library = "../../evil.so".into();
        assert!(matches!(m.check(), Err(PackError::Path(_))));
        let mut m = manifest();
        m.files[0].path = "/etc/passwd".into();
        assert!(matches!(m.check(), Err(PackError::Path(_))));
    }

    #[test]
    fn load_errors_are_explained() {
        let e = explain_load_error(
            "Error in dlopen: /x/model.so: /lib64/libc.so.6: version `GLIBC_2.38' not found (required by /x/model.so)",
        )
        .unwrap();
        assert!(
            e.starts_with("built for a newer system: needs GLIBC_2.38"),
            "{e}"
        );
        let e = explain_load_error("libstdc++.so.6: version `GLIBCXX_3.4.32' not found").unwrap();
        assert!(e.contains("GLIBCXX_3.4.32"), "{e}");
        let e = explain_load_error("libtorch_cpu.so: cannot enable executable stack as shared object requires: Invalid argument").unwrap();
        assert!(e.contains("noexecstack"), "{e}");
        let e = explain_load_error(
            "/p/lib/libtorch_cpu.so: libamd_comgr.so.3: cannot open shared object file: No such file or directory",
        )
        .unwrap();
        assert!(e.starts_with("libamd_comgr.so.3 is missing"), "{e}");
        assert!(explain_load_error("undefined symbol: foo").is_none());
        // Windows: the OS error number at the end of libloading's chain.
        let e = explain_load_error("C:\\p\\lib\\torch_cpu.dll: LoadLibraryExW failed: A dynamic link library (DLL) initialization routine failed. (os error 1114)").unwrap();
        assert!(
            e.starts_with("the DLL's start-up code failed (Windows error 1114)"),
            "{e}"
        );
        assert!(e.contains("torch_cpu.dll"), "{e}");
        let e = explain_load_error(
            "x.dll: LoadLibraryExW failed: The specified module could not be found. (os error 126)",
        )
        .unwrap();
        assert!(e.starts_with("a DLL it needs is missing"), "{e}");
        let e = explain_load_error(
            "x.dll: LoadLibraryExW failed: %1 is not a valid Win32 application. (os error 193)",
        )
        .unwrap();
        assert!(e.starts_with("not a valid 64-bit Windows DLL"), "{e}");
    }

    #[test]
    fn rocm_overrides_follow_0_5_2() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let built = v(ROCM_DEFAULT_ARCHS);
        assert_eq!(
            rocm_override_for(&v(&["gfx1032"]), &built).as_deref(),
            Some("10.3.0")
        );
        assert_eq!(
            rocm_override_for(&v(&["gfx1031"]), &built).as_deref(),
            Some("10.3.0")
        );
        assert_eq!(rocm_override_for(&v(&["gfx1030"]), &built), None);
        assert_eq!(rocm_override_for(&v(&["gfx1201"]), &built), None);
        assert_eq!(
            rocm_override_for(&v(&["gfx1103"]), &built).as_deref(),
            Some("11.0.0")
        );
        // a family the build lacks entirely: nothing to do
        assert_eq!(rocm_override_for(&v(&["gfx906"]), &built), None);
        assert_eq!(
            rocm_override_for(&v(&["gfx90c"]), &v(&["gfx900"])).as_deref(),
            Some("9.0.0")
        );
        assert_eq!(gfx_from_target_version(100302).as_deref(), Some("gfx1032"));
        assert_eq!(gfx_from_override("10.3.0").as_deref(), Some("gfx1030"));
        // a fake kfd topology
        let tmp = std::env::temp_dir().join(format!("bt-kfd-{}", std::process::id()));
        for (n, gv) in [("0", 0), ("1", 100302)] {
            let d = tmp.join("class/kfd/kfd/topology/nodes").join(n);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("properties"),
                format!("simd_count 0\ngfx_target_version {gv}\n"),
            )
            .unwrap();
        }
        assert_eq!(kfd_gfx_targets(&tmp), vec!["gfx1032"]);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn rocm_temp_dir_follows_llvm() {
        let from = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, OsString)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), OsString::from(v)))
                .collect();
            temp_dir_from(|k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
        };
        assert_eq!(
            from(&[]),
            (PathBuf::from("/tmp"), "/tmp (no TMPDIR set)".to_string())
        );
        // TMPDIR first; a set variable wins even when it names nothing usable.
        assert_eq!(
            from(&[("TMP", "/b"), ("TMPDIR", "/a")]),
            (PathBuf::from("/a"), "TMPDIR=/a".to_string())
        );
        assert_eq!(
            from(&[("TEMP", "/c"), ("TMP", "/b")]),
            (PathBuf::from("/b"), "TMP=/b".to_string())
        );
        assert_eq!(from(&[("TEMPDIR", "/d")]).0, PathBuf::from("/d"));
    }

    /// MIOpen is told not to time every candidate method for each new shape, and the HIP
    /// runtime not to pin host memory for a copy, unless the user set them: an empty
    /// value is no setting, and a value set before (the user's, or the one set by a first
    /// call) is kept and not set again. One test, as both run [`prepare_rocm_env`].
    #[test]
    fn miopen_and_hip_settings_are_set_only_where_the_user_set_none() {
        use std::ffi::OsStr;
        assert_eq!(miopen_find_mode_for(None), Some("FAST"));
        assert_eq!(miopen_find_mode_for(Some(OsStr::new(""))), Some("FAST"));
        assert_eq!(miopen_find_mode_for(Some(OsStr::new("NORMAL"))), None);
        assert_eq!(miopen_find_mode_for(Some(OsStr::new("2"))), None);
        let pack = tempfile::tempdir().unwrap();
        let found = |env: &RocmEnv| {
            env.set
                .iter()
                .find(|(k, _)| k == MIOPEN_FIND_MODE_VAR)
                .map(|(_, v)| v.clone())
        };
        let before = std::env::var_os(MIOPEN_FIND_MODE_VAR).filter(|v| !v.is_empty());
        let first = prepare_rocm_env(pack.path(), &[]);
        match &before {
            None => {
                assert_eq!(found(&first).as_deref(), Some("FAST"), "{first:?}");
                assert_eq!(std::env::var(MIOPEN_FIND_MODE_VAR).as_deref(), Ok("FAST"));
            }
            Some(theirs) => {
                assert_eq!(found(&first), None, "{first:?}");
                assert_eq!(
                    std::env::var_os(MIOPEN_FIND_MODE_VAR).as_ref(),
                    Some(theirs)
                );
            }
        }
        // Set now, whoever set it: kept as it is.
        let kept = std::env::var_os(MIOPEN_FIND_MODE_VAR);
        let second = prepare_rocm_env(pack.path(), &[]);
        assert_eq!(found(&second), None, "{second:?}");
        assert_eq!(std::env::var_os(MIOPEN_FIND_MODE_VAR), kept);
        check_pinned_min_xfer(pack.path());
        check_rocprofiler_register(pack.path());
    }

    /// libtorch's profiler stays out (`ROCPROFILER_REGISTER_ENABLED=0`) unless the user
    /// set the variable. Runs after [`prepare_rocm_env`] did.
    fn check_rocprofiler_register(pack: &Path) {
        use std::ffi::OsStr;
        assert_eq!(rocprofiler_register_for(None), Some("0"));
        assert_eq!(rocprofiler_register_for(Some(OsStr::new(""))), Some("0"));
        assert_eq!(rocprofiler_register_for(Some(OsStr::new("1"))), None);
        let kept = std::env::var_os(ROCPROFILER_REGISTER_VAR);
        assert!(kept.as_ref().is_some_and(|v| !v.is_empty()), "{kept:?}");
        let again = prepare_rocm_env(pack, &[]);
        assert!(
            !again.set.iter().any(|(k, _)| k == ROCPROFILER_REGISTER_VAR),
            "{again:?}"
        );
        assert_eq!(std::env::var_os(ROCPROFILER_REGISTER_VAR), kept);
    }

    /// The HIP runtime pins no host memory for a copy (`GPU_PINNED_MIN_XFER_SIZE`) unless
    /// the user set a size: the same rule as the find mode.
    fn check_pinned_min_xfer(pack: &Path) {
        use std::ffi::OsStr;
        assert_eq!(gpu_pinned_min_xfer_for(None), Some("1000000"));
        assert_eq!(
            gpu_pinned_min_xfer_for(Some(OsStr::new(""))),
            Some("1000000")
        );
        assert_eq!(gpu_pinned_min_xfer_for(Some(OsStr::new("128"))), None);
        // In MiB, times 1 MiB in a 64-bit size_t: no overflow.
        let mib: u64 = GPU_PINNED_MIN_XFER.parse().unwrap();
        assert!(mib.checked_mul(1 << 20).is_some());
        let found = |env: &RocmEnv| {
            env.set
                .iter()
                .find(|(k, _)| k == GPU_PINNED_MIN_XFER_VAR)
                .map(|(_, v)| v.clone())
        };
        let before = std::env::var_os(GPU_PINNED_MIN_XFER_VAR).filter(|v| !v.is_empty());
        let first = prepare_rocm_env(pack, &[]);
        match &before {
            None => {
                assert_eq!(found(&first).as_deref(), Some("1000000"), "{first:?}");
                assert_eq!(
                    std::env::var(GPU_PINNED_MIN_XFER_VAR).as_deref(),
                    Ok("1000000")
                );
            }
            Some(theirs) => {
                assert_eq!(found(&first), None, "{first:?}");
                assert_eq!(
                    std::env::var_os(GPU_PINNED_MIN_XFER_VAR).as_ref(),
                    Some(theirs)
                );
            }
        }
        let kept = std::env::var_os(GPU_PINNED_MIN_XFER_VAR);
        let second = prepare_rocm_env(pack, &[]);
        assert_eq!(found(&second), None, "{second:?}");
        assert_eq!(std::env::var_os(GPU_PINNED_MIN_XFER_VAR), kept);
    }

    #[test]
    fn temp_dir_probe_and_choice() {
        let root = std::env::temp_dir().join(format!("bt-tmpdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(temp_dir_usable(&root));
        // the probe leaves nothing behind
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        assert!(!temp_dir_usable(&root.join("missing")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = root.join("ro");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            // root ignores the mode: only check where it applies
            if std::fs::write(ro.join("x"), b"").is_err() {
                assert!(!temp_dir_usable(&ro));
            }
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::remove_dir_all(&root).unwrap();

        let fallbacks = temp_dir_fallbacks(Path::new("/s/backends/torch-rocm7.1-2.13.0"));
        assert_eq!(
            fallbacks,
            vec![
                PathBuf::from("/tmp"),
                PathBuf::from("/var/tmp"),
                PathBuf::from("/s/backends/.tmp")
            ]
        );
        let ok =
            |good: &'static [&'static str]| move |p: &Path| good.iter().any(|g| p == Path::new(g));
        let from = || "TMPDIR=/gone".to_string();
        assert_eq!(
            choose_temp_dir(Path::new("/x"), from(), &fallbacks, ok(&["/x", "/tmp"])),
            TempDirFix::Usable
        );
        assert_eq!(
            choose_temp_dir(Path::new("/gone"), from(), &fallbacks, ok(&["/tmp"])),
            TempDirFix::Moved {
                from: from(),
                to: PathBuf::from("/tmp")
            }
        );
        assert_eq!(
            choose_temp_dir(
                Path::new("/gone"),
                from(),
                &fallbacks,
                ok(&["/s/backends/.tmp"])
            ),
            TempDirFix::Moved {
                from: from(),
                to: PathBuf::from("/s/backends/.tmp")
            }
        );
        // An unusable /tmp is not tried twice.
        assert_eq!(
            choose_temp_dir(
                Path::new("/tmp"),
                "/tmp (no TMPDIR set)".into(),
                &fallbacks,
                ok(&[])
            ),
            TempDirFix::NoneUsable {
                from: "/tmp (no TMPDIR set)".into(),
                tried: vec![PathBuf::from("/var/tmp"), PathBuf::from("/s/backends/.tmp")]
            }
        );
    }

    #[test]
    fn relative_paths() {
        assert!(safe_relative("lib/libtorch_cpu.so"));
        assert!(safe_relative("bunko_torch.dll"));
        for bad in ["", "/abs", "\\abs", "a/../b", "..", "C:/x", "a//b"] {
            assert!(!safe_relative(bad), "{bad}");
        }
    }

    #[test]
    fn chars_read_json_shape() {
        let nar = CharsRead {
            text: "字".into(),
            chars: None,
        };
        assert_eq!(
            serde_json::to_string(&nar).unwrap(),
            r#"{"text":"字","chars":null}"#
        );
        let cs = CharsRead {
            text: "字".into(),
            chars: Some(vec![CharEntry("字".into(), 1.0, 2.0, 3.0, 4.0, 0.5)]),
        };
        assert_eq!(
            serde_json::to_string(&cs).unwrap(),
            r#"{"text":"字","chars":[["字",1.0,2.0,3.0,4.0,0.5]]}"#
        );
        let back: Vec<CharsRead> =
            serde_json::from_str(r#"[{"text":"字","chars":[["字",1.0,2.0,3.0,4.0,0.5]]}]"#)
                .unwrap();
        assert_eq!(back, vec![cs]);
    }

    #[test]
    fn detect_out_json_shape() {
        let d = DetectOut {
            n: 5880,
            cand: vec![[1.0, 2.0, 3.0, 4.0, 0.5]],
        };
        assert_eq!(
            serde_json::to_string(&d).unwrap(),
            r#"{"n":5880,"cand":[[1.0,2.0,3.0,4.0,0.5]]}"#
        );
        assert_eq!(DETECT_IO, "detect-1");
    }

    #[test]
    fn old_packs_never_see_max_batch() {
        let o = LoadOptions {
            tokenizer: "v.json".into(),
            ..Default::default()
        };
        assert!(!serde_json::to_string(&o).unwrap().contains("max_batch"));
        let back: LoadOptions =
            serde_json::from_str(r#"{"tokenizer":"v.json","max_batch":8}"#).unwrap();
        assert_eq!(back.max_batch, Some(8));
    }

    #[test]
    fn json_shapes() {
        let o: LoadOptions = serde_json::from_str(r#"{"tokenizer": "t.json"}"#).unwrap();
        assert_eq!(o.threads, 0);
        assert!(o.pos_table.is_none());
        let r = DevicesReport {
            abi: 1,
            torch: "2.13.0+cpu".into(),
            gpu_backend: None,
            devices: vec![DeviceEntry {
                id: "cpu".into(),
                kind: "cpu".into(),
                name: "CPU".into(),
                arch: "x86_64".into(),
                isa: vec!["avx2".into()],
                vram_mb: None,
                pci: None,
                formats: vec!["fp32".into()],
                ..Default::default()
            }],
            warnings: vec![],
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert!(v.get("gpu_backend").is_none());
        assert_eq!(v["devices"][0]["isa"][0], "avx2");
    }
}
