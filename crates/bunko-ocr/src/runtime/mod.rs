//! ONNX Runtime plumbing: execution-provider choice with CPU fallback, shared
//! sessions, and the device catalog a processor reports.
//!
//! One [`Model`] is loaded per (model file, device) and shared by every worker
//! thread. `ort` 2.0 makes `Session::run` take `&mut self` (its authors do not
//! trust ORT's own thread-safety claim); [`Model::run_f32`] calls the C API's `Run`
//! through a shared reference instead, for the EPs whose concurrent `Run` ONNX
//! Runtime documents and bunko-vlm relies on too (CPU, CUDA). There a `Model` is one
//! session whatever `copies` says; other EPs get `copies` sessions behind locks.
//!
//! ## Memory (CPU sessions)
//!
//! A session's CPU memory arena grows to the largest working set it has seen
//! (rounded up to powers of two) and never shrinks, and the detector's input size
//! changes with every page, so each detector copy used to settle at hundreds of MB.
//! CPU sessions therefore run with the arena and the memory pattern off: tensors come
//! from the C allocator and are freed after each run. Measured on a 20-page volume
//! (ppocr-manga, 3 detect workers): peak RSS 1073 → ~580 MB, same output, same
//! pages/s. GPU sessions keep both (their arenas hold device memory).
//!
//! Not on Windows: there the per-run allocations go to the system heap and both
//! settings pay for themselves. ppocr-manga, full 196-page volume, 3 detect workers
//! (Windows, Ryzen 3800X): both off 2.52 pages/s at ~0.9 GB peak working set; memory
//! pattern on 3.15 at ~0.93 GB; both on (ONNX Runtime's defaults, used here) 3.80 at
//! ~2.36 GB — faster than 0.5.2 (3.65 at 3.83 GB), same text. On Linux turning the
//! pattern back on changes nothing (6.57 pages/s either way on 8 cores).
//! `ep::CPU::default()` disables the arena, so Windows registers no CPU EP at all.
//!
//! ## External weights
//!
//! A graph whose weights live in a file of their own (ONNX external data) names that
//! file by a location relative to the graph. [`Model::load_with`] hands such files to
//! ONNX Runtime from memory instead ([`ExternalFile`]): the weights may then sit under
//! any name, in any folder, behind a link (ONNX Runtime refuses external data that
//! resolves outside the graph's folder). ONNX Runtime copies what it needs while it
//! builds the session, so the file is memory-mapped rather than read: the pages ONNX
//! Runtime copies from are the page cache's, and the process never holds a second
//! private copy of the weights. The map is dropped as soon as the session exists
//! (before `load_with` returns), so the file can be replaced or deleted afterwards,
//! Windows included. nar-small (217 MB of weights), eight 1,000-page volumes, mean RSS
//! once loaded, read into memory → mapped: 792 → 584 MiB on the `ppocr-manga`
//! detector, 898 → 792 on `animetext-blocks`; high-water mark 878 → 792 and
//! 1253 → 1203 (on `ppocr-manga` it is reached during the load and includes the mapped
//! file's pages, which are the page cache's); same output, same RSS while reading.
//!
//! The library never creates the ORT environment (`ort::init()`); the binary does,
//! so its logging and global options apply.

mod devices;
pub mod library;

pub use devices::{DeviceInfo, device_catalog, ep_compiled};

use std::borrow::Cow;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::str::FromStr;

use ort::AsPointer;
use ort::ep::{self, ExecutionProviderDispatch};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::{DynValue, Tensor, TensorRef};
use parking_lot::Mutex;
use tracing::{info, warn};

use crate::error::{Error, Result};

/// Where a session runs. Parsed from `cpu`, `cuda[:n]`, `webgpu[:n]`,
/// `directml[:n]`, `coreml`, `nnapi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionTarget {
    Cpu,
    Cuda(i32),
    WebGpu(i32),
    DirectMl(i32),
    CoreMl,
    Nnapi,
}

impl ExecutionTarget {
    /// The provider name used in reports (`cpu`, `cuda`, ...).
    pub fn provider(&self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda(_) => "cuda",
            Self::WebGpu(_) => "webgpu",
            Self::DirectMl(_) => "directml",
            Self::CoreMl => "coreml",
            Self::Nnapi => "nnapi",
        }
    }

    /// Whether ONNX Runtime's documented thread-safe `Run` is relied on for this EP
    /// (CPU, CUDA: what bunko-vlm and the 0.5/0.6 spike run concurrently). Other EPs
    /// get one session per concurrent caller, each behind a lock.
    fn concurrent_run(&self) -> bool {
        matches!(self, Self::Cpu | Self::Cuda(_))
    }

    /// The provider registration, or `None` when this build's onnxruntime lacks it.
    fn dispatch(&self) -> Option<ExecutionProviderDispatch> {
        match *self {
            Self::Cpu => Some(ep::CPU::default().build().error_on_failure()),
            #[cfg(feature = "cuda")]
            Self::Cuda(n) => Some(
                ep::CUDA::default()
                    .with_device_id(n)
                    .build()
                    .error_on_failure(),
            ),
            #[cfg(feature = "webgpu")]
            Self::WebGpu(n) => Some(
                ep::WebGPU::default()
                    .with_device_id(n)
                    .build()
                    .error_on_failure(),
            ),
            #[cfg(feature = "directml")]
            Self::DirectMl(n) => Some(
                ep::DirectML::default()
                    .with_device_id(n)
                    .build()
                    .error_on_failure(),
            ),
            #[cfg(feature = "coreml")]
            Self::CoreMl => Some(ep::CoreML::default().build().error_on_failure()),
            #[cfg(feature = "nnapi")]
            Self::Nnapi => Some(ep::NNAPI::default().build().error_on_failure()),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }
}

impl std::fmt::Display for ExecutionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cuda(n) | Self::WebGpu(n) | Self::DirectMl(n) => {
                write!(f, "{}:{n}", self.provider())
            }
            _ => f.write_str(self.provider()),
        }
    }
}

impl FromStr for ExecutionTarget {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim().to_ascii_lowercase();
        let (name, index) = match s.split_once(':') {
            Some((n, i)) => (
                n.to_string(),
                Some(
                    i.parse::<i32>()
                        .map_err(|_| Error::Invalid(format!("bad device index in '{s}'")))?,
                ),
            ),
            None => (s.clone(), None),
        };
        let idx = index.unwrap_or(0);
        Ok(match name.as_str() {
            "cpu" => Self::Cpu,
            "cuda" | "gpu" => Self::Cuda(idx),
            "webgpu" => Self::WebGpu(idx),
            "directml" | "dml" => Self::DirectMl(idx),
            "coreml" => Self::CoreMl,
            "nnapi" => Self::Nnapi,
            _ => return Err(Error::Invalid(format!("unknown execution provider '{s}'"))),
        })
    }
}

/// How sessions are built.
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    /// ORT intra-op threads per session (0 = ORT's default: one per core).
    pub intra_threads: usize,
    /// Preference order; the first that registers wins, CPU is always the last resort.
    pub targets: Vec<ExecutionTarget>,
    /// Concurrent runs per model: sessions for EPs whose concurrent `Run` is not
    /// relied on (one session serves any number of callers on the CPU and CUDA).
    pub copies: usize,
    /// Let idle ORT worker threads spin (ORT's default). Off on shared hosts: spinning
    /// burns CPU other work could use, for a few percent of latency.
    pub spinning: bool,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            intra_threads: 4,
            targets: vec![ExecutionTarget::Cpu],
            copies: 1,
            spinning: true,
        }
    }
}

/// A file of external data a graph reads: the graph names it `location`, its bytes are
/// read from `path` (see "External weights" in the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFile {
    /// The `location` the graph's external-data entries give.
    pub location: String,
    /// Where the bytes are.
    pub path: PathBuf,
}

/// A tensor's elements, by type.
#[derive(Debug, Clone, PartialEq)]
pub enum Elements {
    F32(Vec<f32>),
    I32(Vec<i32>),
    I64(Vec<i64>),
}

/// Borrowed tensor elements returned to a [`Model::run_named_with`] callback.
#[derive(Debug, Clone, Copy)]
pub enum ElementsRef<'a> {
    F32(&'a [f32]),
    I32(&'a [i32]),
    I64(&'a [i64]),
}

/// Borrowed output tensor backed directly by an ONNX Runtime buffer (zero copy).
#[derive(Debug, Clone)]
pub struct TensorView<'a> {
    pub shape: Vec<usize>,
    pub data: ElementsRef<'a>,
}

impl<'a> TensorView<'a> {
    pub fn as_f32(&self) -> Option<&'a [f32]> {
        match self.data {
            ElementsRef::F32(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<&'a [i64]> {
        match self.data {
            ElementsRef::I64(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<&'a [i32]> {
        match self.data {
            ElementsRef::I32(s) => Some(s),
            _ => None,
        }
    }

    pub fn to_owned_buf(&self) -> TensorBuf {
        let data = match self.data {
            ElementsRef::F32(s) => Elements::F32(s.to_vec()),
            ElementsRef::I32(s) => Elements::I32(s.to_vec()),
            ElementsRef::I64(s) => Elements::I64(s.to_vec()),
        };
        TensorBuf {
            shape: self.shape.clone(),
            data,
        }
    }
}

/// A tensor going into or coming out of [`Model::run_named`].
#[derive(Debug, Clone, PartialEq)]
pub struct TensorBuf {
    pub shape: Vec<usize>,
    pub data: Elements,
}

impl TensorBuf {
    pub fn f32(shape: &[usize], data: Vec<f32>) -> Self {
        Self {
            shape: shape.to_vec(),
            data: Elements::F32(data),
        }
    }

    pub fn i32(shape: &[usize], data: Vec<i32>) -> Self {
        Self {
            shape: shape.to_vec(),
            data: Elements::I32(data),
        }
    }

    pub fn i64(shape: &[usize], data: Vec<i64>) -> Self {
        Self {
            shape: shape.to_vec(),
            data: Elements::I64(data),
        }
    }

    pub fn as_f32(&self) -> Option<&[f32]> {
        match &self.data {
            Elements::F32(v) => Some(v),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<&[i64]> {
        match &self.data {
            Elements::I64(v) => Some(v),
            _ => None,
        }
    }
}

/// A loaded model shared across threads.
pub struct Model {
    /// One session where concurrent `Run` is relied on; else `copies` sessions.
    sessions: Vec<Session>,
    /// One lock per session for EPs whose concurrent `Run` is not relied on.
    locks: Option<Vec<Mutex<()>>>,
    input_name: CString,
    output_name: CString,
    target: ExecutionTarget,
    fallback_reason: Option<String>,
}

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("target", &self.target)
            .field("sessions", &self.sessions.len())
            .field("concurrent", &self.locks.is_none())
            .finish()
    }
}

fn build_session(
    path: &Path,
    external: &[ExternalFile],
    opts: &RuntimeOptions,
    target: ExecutionTarget,
) -> Result<Session> {
    // See "External weights" in the module docs. Declared before the builder, which
    // holds pointers into them, so they are dropped after it.
    let maps = external
        .iter()
        .map(|f| map_file(&f.path))
        .collect::<Result<Vec<_>>>()?;
    library::ensure()?;
    let threads = opts.intra_threads;
    let mut builder = Session::builder()?
        .with_optimization_level(GraphOptimizationLevel::All)?
        .with_inter_threads(1)?
        .with_log_level(ort::logging::LogLevel::Error)?;
    if threads > 0 {
        builder = builder.with_intra_threads(threads)?;
    }
    if !opts.spinning {
        builder = builder
            .with_intra_op_spinning(false)?
            .with_inter_op_spinning(false)?;
    }
    if target != ExecutionTarget::Cpu {
        let dispatch = target.dispatch().ok_or_else(|| {
            Error::Invalid(format!(
                "execution provider '{}' is not compiled into this build",
                target.provider()
            ))
        })?;
        builder = builder.with_execution_providers([dispatch])?;
    } else if !cfg!(windows) {
        // See "Memory" in the module docs.
        builder = builder
            .with_memory_pattern(false)?
            .with_execution_providers([ep::CPU::default()
                .with_arena_allocator(false)
                .build()
                .error_on_failure()])?;
    }
    for (f, map) in external.iter().zip(&maps) {
        // SAFETY: `ort` asks for a `'static` buffer only because the builder keeps it;
        // ONNX Runtime reads it while it builds the session below and copies what it
        // keeps (the session holds no pointer into it). The builder, and every error
        // that could carry it, is gone before `maps` is dropped (end of this function).
        let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(map.as_ptr(), map.len()) };
        builder =
            builder.with_external_initializer_file_in_memory(&f.location, Cow::Borrowed(bytes))?;
    }
    let session = builder.commit_from_file(path);
    drop(builder);
    drop(maps);
    session.map_err(|e| {
        if external.is_empty() {
            return e.into();
        }
        // ONNX Runtime's message names the tensor, not the file (a short file, say).
        let files: Vec<String> = external
            .iter()
            .map(|f| format!("{} from {}", f.location, f.path.display()))
            .collect();
        Error::Invalid(format!(
            "onnx runtime: {e} (external data: {})",
            files.join(", ")
        ))
    })
}

/// `path` mapped read-only. A file truncated while mapped would fault on access; the
/// store replaces model files by renaming a new file into place, which leaves this
/// map's file untouched, and the map lives only while a session is being built.
fn map_file(path: &Path) -> Result<memmap2::Mmap> {
    let file = std::fs::File::open(path).map_err(|e| Error::io(path, e))?;
    // SAFETY: see above: the file is not written to in place while it is mapped.
    unsafe { memmap2::Mmap::map(&file) }.map_err(|e| Error::io(path, e))
}

impl Model {
    /// Load `path` on the first target of `opts.targets` that works; CPU otherwise.
    pub fn load(path: &Path, opts: &RuntimeOptions) -> Result<Self> {
        Self::load_with(path, &[], opts)
    }

    /// [`Model::load`] for a graph whose external data comes from `external` (any
    /// name or folder) rather than from files beside the graph.
    pub fn load_with(
        path: &Path,
        external: &[ExternalFile],
        opts: &RuntimeOptions,
    ) -> Result<Self> {
        let mut reasons: Vec<String> = Vec::new();
        let mut chosen: Option<(ExecutionTarget, Session)> = None;
        for &target in &opts.targets {
            match build_session(path, external, opts, target) {
                Ok(s) => {
                    chosen = Some((target, s));
                    break;
                }
                Err(e) => {
                    warn!(model = %path.display(), %target, error = %e, "execution provider unusable, trying the next");
                    reasons.push(format!("{target}: {e}"));
                }
            }
        }
        let (target, first) = match chosen {
            Some(c) => c,
            None => (
                ExecutionTarget::Cpu,
                build_session(path, external, opts, ExecutionTarget::Cpu)?,
            ),
        };
        let fallback_reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        let name = |n: Option<&str>, what: &str| {
            let n =
                n.ok_or_else(|| Error::ModelOutput(format!("{} has no {what}", path.display())))?;
            CString::new(n).map_err(|_| Error::ModelOutput(format!("bad {what} name {n:?}")))
        };
        let input_name = name(first.inputs().first().map(|i| i.name()), "inputs")?;
        let output_name = name(first.outputs().first().map(|o| o.name()), "outputs")?;
        let concurrent = target.concurrent_run();
        let mut sessions = vec![first];
        if !concurrent {
            for _ in 1..opts.copies.max(1) {
                sessions.push(build_session(path, external, opts, target)?);
            }
        }
        let locks = (!concurrent).then(|| sessions.iter().map(|_| Mutex::new(())).collect());
        info!(model = %path.display(), %target, sessions = sessions.len(), concurrent, "model loaded");
        Ok(Self {
            sessions,
            locks,
            input_name,
            output_name,
            target,
            fallback_reason,
        })
    }

    /// The target the sessions run on.
    pub fn target(&self) -> ExecutionTarget {
        self.target
    }

    /// Why a preferred target was skipped, if one was.
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    /// Run the model on one float32 input and inspect the first output directly in place
    /// (zero copy of the ORT output buffer; input tensor is dropped before `f` runs).
    pub fn run_f32_with<R>(
        &self,
        shape: &[usize],
        data: Vec<f32>,
        f: impl FnOnce(&[usize], &[f32]) -> Result<R>,
    ) -> Result<R> {
        let dims: Vec<i64> = shape.iter().map(|&d| d as i64).collect();
        let tensor = Tensor::from_array((dims, data))?;
        let out = self.run_single_value(tensor.ptr())?;
        // Free the input tensor before inspecting/reducing the output so input and any
        // caller allocations do not overlap at peak RSS.
        drop(tensor);
        let (out_shape, slice) = out.try_extract_tensor::<f32>()?;
        let out_shape: Vec<usize> = out_shape.iter().map(|&d| d.max(0) as usize).collect();
        f(&out_shape, slice)
    }

    /// Run the model on a borrowed float32 input slice and inspect the first output in
    /// place (zero copy on both input and output).
    pub fn run_f32_ref_with<R>(
        &self,
        shape: &[usize],
        data: &[f32],
        f: impl FnOnce(&[usize], &[f32]) -> Result<R>,
    ) -> Result<R> {
        let dims: Vec<i64> = shape.iter().map(|&d| d as i64).collect();
        let tensor = TensorRef::from_array_view((dims, data))?;
        let out = self.run_single_value(tensor.ptr())?;
        drop(tensor);
        let (out_shape, slice) = out.try_extract_tensor::<f32>()?;
        let out_shape: Vec<usize> = out_shape.iter().map(|&d| d.max(0) as usize).collect();
        f(&out_shape, slice)
    }

    fn run_single_value(&self, in_ptr: *const ort::sys::OrtValue) -> Result<DynValue> {
        // Concurrent EPs: the one session. Else a free session if there is one, else
        // wait for the first.
        let (session, _guard) = match &self.locks {
            None => (&self.sessions[0], None),
            Some(locks) => {
                let (i, guard) = locks
                    .iter()
                    .enumerate()
                    .find_map(|(i, l)| l.try_lock().map(|g| (i, g)))
                    .unwrap_or_else(|| (0, locks[0].lock()));
                (&self.sessions[i], Some(guard))
            }
        };
        let in_names = [self.input_name.as_ptr()];
        let in_vals = [in_ptr];
        let out_names = [self.output_name.as_ptr()];
        let mut out_vals: [*mut ort::sys::OrtValue; 1] = [ptr::null_mut()];
        // SAFETY: the names and the input value outlive the call, and `out_vals` has
        // one (null) slot per requested output. `ort` 2.0 makes `Session::run` take
        // `&mut self`; ONNX Runtime documents `Run` as thread-safe, which is relied on
        // only for the EPs of `ExecutionTarget::concurrent_run` (others hold a lock).
        let status = unsafe {
            (ort::api().Run)(
                session.ptr().cast_mut(),
                ptr::null(),
                in_names.as_ptr(),
                in_vals.as_ptr(),
                1,
                out_names.as_ptr(),
                1,
                out_vals.as_mut_ptr(),
            )
        };
        // SAFETY: `status` comes straight from the C API.
        unsafe { ort::Error::result_from_status(status) }?;
        let out = NonNull::new(out_vals[0])
            .ok_or_else(|| Error::ModelOutput("run returned a null output".into()))?;
        // SAFETY: an output ONNX Runtime allocated for this call; we own it now and keep
        // the session alive as long as the value.
        Ok(unsafe { DynValue::from_ptr(out, Some(session.inner())) })
    }

    /// Run the model on one float32 input; returns the first output's shape and data.
    pub fn run_f32(&self, shape: &[usize], data: Vec<f32>) -> Result<(Vec<usize>, Vec<f32>)> {
        self.run_f32_with(shape, data, |out_shape, out| {
            Ok((out_shape.to_vec(), out.to_vec()))
        })
    }

    /// Run the model on named inputs and inspect the named outputs directly in place
    /// (zero copy of ORT output buffers; inputs are dropped before `f` runs).
    pub fn run_named_with<R>(
        &self,
        inputs: Vec<(&str, TensorBuf)>,
        outputs: &[&str],
        f: impl FnOnce(&[TensorView<'_>]) -> Result<R>,
    ) -> Result<R> {
        // Pack NUL-terminated tensor names into one flat stack/small buffer to avoid
        // per-name `CString` heap allocations on every block call.
        let mut name_buf: Vec<u8> = Vec::with_capacity(
            inputs.iter().map(|(n, _)| n.len() + 1).sum::<usize>()
                + outputs.iter().map(|n| n.len() + 1).sum::<usize>(),
        );
        let mut in_offs: [usize; 8] = [0; 8];
        let mut in_offs_vec: Vec<usize> = Vec::new();
        let mut out_offs: [usize; 8] = [0; 8];
        let mut out_offs_vec: Vec<usize> = Vec::new();
        let small_in = inputs.len() <= 8;
        let small_out = outputs.len() <= 8;
        if !small_in {
            in_offs_vec.reserve(inputs.len());
        }
        if !small_out {
            out_offs_vec.reserve(outputs.len());
        }
        for (i, (n, _)) in inputs.iter().enumerate() {
            if n.as_bytes().contains(&0) {
                return Err(Error::ModelOutput(format!("bad tensor name {n:?}")));
            }
            let off = name_buf.len();
            name_buf.extend_from_slice(n.as_bytes());
            name_buf.push(0);
            if small_in {
                in_offs[i] = off;
            } else {
                in_offs_vec.push(off);
            }
        }
        for (i, n) in outputs.iter().enumerate() {
            if n.as_bytes().contains(&0) {
                return Err(Error::ModelOutput(format!("bad tensor name {n:?}")));
            }
            let off = name_buf.len();
            name_buf.extend_from_slice(n.as_bytes());
            name_buf.push(0);
            if small_out {
                out_offs[i] = off;
            } else {
                out_offs_vec.push(off);
            }
        }
        let in_len = inputs.len();
        let out_len = outputs.len();
        let mut values: Vec<DynValue> = Vec::with_capacity(in_len);
        for (_, t) in inputs {
            let dims: Vec<i64> = t.shape.iter().map(|&d| d as i64).collect();
            values.push(match t.data {
                Elements::F32(v) => Tensor::from_array((dims, v))?.into_dyn(),
                Elements::I32(v) => Tensor::from_array((dims, v))?.into_dyn(),
                Elements::I64(v) => Tensor::from_array((dims, v))?.into_dyn(),
            });
        }
        let owned: Vec<Option<DynValue>> = {
            let (session, _guard) = match &self.locks {
                None => (&self.sessions[0], None),
                Some(locks) => {
                    let (i, guard) = locks
                        .iter()
                        .enumerate()
                        .find_map(|(i, l)| l.try_lock().map(|g| (i, g)))
                        .unwrap_or_else(|| (0, locks[0].lock()));
                    (&self.sessions[i], Some(guard))
                }
            };
            let base = name_buf.as_ptr().cast::<std::ffi::c_char>();
            let mut in_ptrs_arr = [ptr::null::<std::ffi::c_char>(); 8];
            let mut in_vals_arr = [ptr::null::<ort::sys::OrtValue>(); 8];
            let mut out_ptrs_arr = [ptr::null::<std::ffi::c_char>(); 8];
            let mut out_vals_arr = [ptr::null_mut::<ort::sys::OrtValue>(); 8];
            let mut in_ptrs_vec = Vec::new();
            let mut in_vals_vec = Vec::new();
            let mut out_ptrs_vec = Vec::new();
            let mut out_vals_vec = Vec::new();
            let (in_ptrs_ptr, in_vals_ptr) = if small_in {
                for i in 0..in_len {
                    // SAFETY: `in_offs[i]` points to the NUL-terminated string inside `name_buf`.
                    in_ptrs_arr[i] = unsafe { base.add(in_offs[i]) };
                    in_vals_arr[i] = values[i].ptr();
                }
                (in_ptrs_arr.as_ptr(), in_vals_arr.as_ptr())
            } else {
                in_ptrs_vec.extend(in_offs_vec.iter().map(|&o| unsafe { base.add(o) }));
                in_vals_vec.extend(values.iter().map(|v| v.ptr()));
                (in_ptrs_vec.as_ptr(), in_vals_vec.as_ptr())
            };
            let (out_ptrs_ptr, out_vals_slice): (
                *const *const std::ffi::c_char,
                &mut [*mut ort::sys::OrtValue],
            ) = if small_out {
                for i in 0..out_len {
                    // SAFETY: `out_offs[i]` points to the NUL-terminated string inside `name_buf`.
                    out_ptrs_arr[i] = unsafe { base.add(out_offs[i]) };
                }
                (out_ptrs_arr.as_ptr(), &mut out_vals_arr[..out_len])
            } else {
                out_ptrs_vec.extend(out_offs_vec.iter().map(|&o| unsafe { base.add(o) }));
                out_vals_vec.resize(out_len, ptr::null_mut());
                (out_ptrs_vec.as_ptr(), out_vals_vec.as_mut_slice())
            };
            // SAFETY: as in `run_f32`: the names and input values outlive the call, and
            // `out_vals_slice` has one (null) slot per requested output.
            let status = unsafe {
                (ort::api().Run)(
                    session.ptr().cast_mut(),
                    ptr::null(),
                    in_ptrs_ptr,
                    in_vals_ptr,
                    in_len,
                    out_ptrs_ptr,
                    out_len,
                    out_vals_slice.as_mut_ptr(),
                )
            };
            // Take ownership of whatever came back before looking at the status, so that
            // nothing leaks when a later output is missing.
            let owned: Vec<Option<DynValue>> = out_vals_slice
                .iter()
                // SAFETY: outputs ONNX Runtime allocated for this call; we own them now and
                // keep the session alive as long as the values.
                .map(|p| {
                    NonNull::new(*p)
                        .map(|p| unsafe { DynValue::from_ptr(p, Some(session.inner())) })
                })
                .collect();
            // SAFETY: `status` comes straight from the C API.
            unsafe { ort::Error::result_from_status(status) }?;
            owned
        };
        drop(name_buf);
        // Release input tensors before inspecting/reducing outputs to reduce peak RSS.
        drop(values);
        let mut present: Vec<DynValue> = Vec::with_capacity(owned.len());
        for (value, name) in owned.into_iter().zip(outputs) {
            present
                .push(value.ok_or_else(|| Error::ModelOutput(format!("run returned no {name}")))?);
        }
        let mut views: Vec<TensorView<'_>> = Vec::with_capacity(present.len());
        for (value, name) in present.iter().zip(outputs) {
            views.push(extract_tensor_view(value, name)?);
        }
        f(&views)
    }

    /// Zero-copy variant of [`Model::run_named_with`] that borrows caller input slices
    /// directly via `TensorRef::from_array_view` without allocating or moving input `Vec`s.
    pub fn run_named_ref_with<R>(
        &self,
        inputs: &[(&str, TensorView<'_>)],
        outputs: &[&str],
        f: impl FnOnce(&[TensorView<'_>]) -> Result<R>,
    ) -> Result<R> {
        let mut name_buf: Vec<u8> = Vec::with_capacity(
            inputs.iter().map(|(n, _)| n.len() + 1).sum::<usize>()
                + outputs.iter().map(|n| n.len() + 1).sum::<usize>(),
        );
        let mut in_offs: [usize; 8] = [0; 8];
        let mut in_offs_vec: Vec<usize> = Vec::new();
        let mut out_offs: [usize; 8] = [0; 8];
        let mut out_offs_vec: Vec<usize> = Vec::new();
        let small_in = inputs.len() <= 8;
        let small_out = outputs.len() <= 8;
        if !small_in {
            in_offs_vec.reserve(inputs.len());
        }
        if !small_out {
            out_offs_vec.reserve(outputs.len());
        }
        for (i, (n, _)) in inputs.iter().enumerate() {
            if n.as_bytes().contains(&0) {
                return Err(Error::ModelOutput(format!("bad tensor name {n:?}")));
            }
            let off = name_buf.len();
            name_buf.extend_from_slice(n.as_bytes());
            name_buf.push(0);
            if small_in {
                in_offs[i] = off;
            } else {
                in_offs_vec.push(off);
            }
        }
        for (i, n) in outputs.iter().enumerate() {
            if n.as_bytes().contains(&0) {
                return Err(Error::ModelOutput(format!("bad tensor name {n:?}")));
            }
            let off = name_buf.len();
            name_buf.extend_from_slice(n.as_bytes());
            name_buf.push(0);
            if small_out {
                out_offs[i] = off;
            } else {
                out_offs_vec.push(off);
            }
        }
        let in_len = inputs.len();
        let out_len = outputs.len();
        // Keep TensorRef wrappers alive across `Run`.
        enum RefVal<'a> {
            F32(TensorRef<'a, f32>),
            I32(TensorRef<'a, i32>),
            I64(TensorRef<'a, i64>),
        }
        impl RefVal<'_> {
            fn ptr(&self) -> *const ort::sys::OrtValue {
                match self {
                    Self::F32(v) => v.ptr(),
                    Self::I32(v) => v.ptr(),
                    Self::I64(v) => v.ptr(),
                }
            }
        }
        let mut ref_vals: Vec<RefVal<'_>> = Vec::with_capacity(in_len);
        for (_, t) in inputs {
            let dims: Vec<i64> = t.shape.iter().map(|&d| d as i64).collect();
            ref_vals.push(match t.data {
                ElementsRef::F32(s) => RefVal::F32(TensorRef::from_array_view((dims, s))?),
                ElementsRef::I32(s) => RefVal::I32(TensorRef::from_array_view((dims, s))?),
                ElementsRef::I64(s) => RefVal::I64(TensorRef::from_array_view((dims, s))?),
            });
        }
        let owned: Vec<Option<DynValue>> = {
            let (session, _guard) = match &self.locks {
                None => (&self.sessions[0], None),
                Some(locks) => {
                    let (i, guard) = locks
                        .iter()
                        .enumerate()
                        .find_map(|(i, l)| l.try_lock().map(|g| (i, g)))
                        .unwrap_or_else(|| (0, locks[0].lock()));
                    (&self.sessions[i], Some(guard))
                }
            };
            let base = name_buf.as_ptr().cast::<std::ffi::c_char>();
            let mut in_ptrs_arr = [ptr::null::<std::ffi::c_char>(); 8];
            let mut in_vals_arr = [ptr::null::<ort::sys::OrtValue>(); 8];
            let mut out_ptrs_arr = [ptr::null::<std::ffi::c_char>(); 8];
            let mut out_vals_arr = [ptr::null_mut::<ort::sys::OrtValue>(); 8];
            let mut in_ptrs_vec = Vec::new();
            let mut in_vals_vec = Vec::new();
            let mut out_ptrs_vec = Vec::new();
            let mut out_vals_vec = Vec::new();
            let (in_ptrs_ptr, in_vals_ptr) = if small_in {
                for i in 0..in_len {
                    in_ptrs_arr[i] = unsafe { base.add(in_offs[i]) };
                    in_vals_arr[i] = ref_vals[i].ptr();
                }
                (in_ptrs_arr.as_ptr(), in_vals_arr.as_ptr())
            } else {
                in_ptrs_vec.extend(in_offs_vec.iter().map(|&o| unsafe { base.add(o) }));
                in_vals_vec.extend(ref_vals.iter().map(RefVal::ptr));
                (in_ptrs_vec.as_ptr(), in_vals_vec.as_ptr())
            };
            let (out_ptrs_ptr, out_vals_slice): (
                *const *const std::ffi::c_char,
                &mut [*mut ort::sys::OrtValue],
            ) = if small_out {
                for i in 0..out_len {
                    out_ptrs_arr[i] = unsafe { base.add(out_offs[i]) };
                }
                (out_ptrs_arr.as_ptr(), &mut out_vals_arr[..out_len])
            } else {
                out_ptrs_vec.extend(out_offs_vec.iter().map(|&o| unsafe { base.add(o) }));
                out_vals_vec.resize(out_len, ptr::null_mut());
                (out_ptrs_vec.as_ptr(), out_vals_vec.as_mut_slice())
            };
            let status = unsafe {
                (ort::api().Run)(
                    session.ptr().cast_mut(),
                    ptr::null(),
                    in_ptrs_ptr,
                    in_vals_ptr,
                    in_len,
                    out_ptrs_ptr,
                    out_len,
                    out_vals_slice.as_mut_ptr(),
                )
            };
            let owned: Vec<Option<DynValue>> = out_vals_slice
                .iter()
                .map(|p| {
                    NonNull::new(*p)
                        .map(|p| unsafe { DynValue::from_ptr(p, Some(session.inner())) })
                })
                .collect();
            unsafe { ort::Error::result_from_status(status) }?;
            owned
        };
        drop(name_buf);
        drop(ref_vals);
        let mut present: Vec<DynValue> = Vec::with_capacity(owned.len());
        for (value, name) in owned.into_iter().zip(outputs) {
            present
                .push(value.ok_or_else(|| Error::ModelOutput(format!("run returned no {name}")))?);
        }
        let mut views: Vec<TensorView<'_>> = Vec::with_capacity(present.len());
        for (value, name) in present.iter().zip(outputs) {
            views.push(extract_tensor_view(value, name)?);
        }
        f(&views)
    }

    /// Run the model on named inputs and return the named outputs, in the order asked
    /// for. For models with several inputs or outputs, or tensors that are not float32
    /// (the detectors and recognizers beside PP-OCR); [`Model::run_f32`] stays the path
    /// of the one-in one-out models.
    pub fn run_named(
        &self,
        inputs: Vec<(&str, TensorBuf)>,
        outputs: &[&str],
    ) -> Result<Vec<TensorBuf>> {
        self.run_named_with(inputs, outputs, |views| {
            Ok(views.iter().map(TensorView::to_owned_buf).collect())
        })
    }
}

/// Extract a zero-copy [`TensorView`] by inspecting `value.dtype()` directly, avoiding
/// probing `try_extract_tensor::<f32>()` (and allocating/discarding `ort::Error`s) on
/// `i64`/`i32` outputs.
fn extract_tensor_view<'a>(value: &'a DynValue, name: &str) -> Result<TensorView<'a>> {
    use ort::value::TensorElementType;
    let dims = |shape: &ort::value::Shape| -> Vec<usize> {
        shape.iter().map(|&d| d.max(0) as usize).collect()
    };
    match value.dtype().tensor_type() {
        Some(TensorElementType::Float32) => {
            let (shape, data) = value.try_extract_tensor::<f32>()?;
            Ok(TensorView {
                shape: dims(shape),
                data: ElementsRef::F32(data),
            })
        }
        Some(TensorElementType::Int64) => {
            let (shape, data) = value.try_extract_tensor::<i64>()?;
            Ok(TensorView {
                shape: dims(shape),
                data: ElementsRef::I64(data),
            })
        }
        Some(TensorElementType::Int32) => {
            let (shape, data) = value.try_extract_tensor::<i32>()?;
            Ok(TensorView {
                shape: dims(shape),
                data: ElementsRef::I32(data),
            })
        }
        _ => Err(Error::ModelOutput(format!(
            "output {name} is not a float32, int64 or int32 tensor"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_parse_and_print() {
        assert_eq!(
            "cpu".parse::<ExecutionTarget>().unwrap(),
            ExecutionTarget::Cpu
        );
        assert_eq!(
            "CUDA:1".parse::<ExecutionTarget>().unwrap(),
            ExecutionTarget::Cuda(1)
        );
        assert_eq!(
            "webgpu".parse::<ExecutionTarget>().unwrap(),
            ExecutionTarget::WebGpu(0)
        );
        assert_eq!(ExecutionTarget::DirectMl(2).to_string(), "directml:2");
        assert!("tpu".parse::<ExecutionTarget>().is_err());
        assert!("cuda:x".parse::<ExecutionTarget>().is_err());
    }

    #[test]
    fn catalog_lists_the_cpu_first() {
        let devices = device_catalog();
        assert_eq!(devices[0].id, "cpu");
        let json = serde_json::to_value(&devices[0]).unwrap();
        assert_eq!(json["provider"], "cpu");
        assert!(ep_compiled().contains(&"cpu"));
    }

    /// A protobuf field: `(number, wire type)` then the payload.
    fn field(out: &mut Vec<u8>, number: u64, payload: Field<'_>) {
        fn varint(out: &mut Vec<u8>, mut v: u64) {
            while v >= 0x80 {
                out.push((v as u8) | 0x80);
                v >>= 7;
            }
            out.push(v as u8);
        }
        match payload {
            Field::Int(v) => {
                varint(out, number << 3);
                varint(out, v);
            }
            Field::Bytes(b) => {
                varint(out, (number << 3) | 2);
                varint(out, b.len() as u64);
                out.extend_from_slice(b);
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Field<'a> {
        Int(u64),
        Bytes(&'a [u8]),
    }

    /// A protobuf message of `fields`, in order.
    fn message(fields: &[(u64, Field<'_>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(n, f) in fields {
            field(&mut out, n, f);
        }
        out
    }

    /// `y = x + w`, `x`, `w` and `y` float32 [4], `w` an external initializer at
    /// `location`, bytes 8..24.
    fn add_graph(location: &str) -> Vec<u8> {
        use Field::{Bytes, Int};
        let value_info = |name: &str| {
            let dim = message(&[(1, Int(4))]);
            let shape = message(&[(1, Bytes(&dim))]);
            let tensor = message(&[(1, Int(1)), (2, Bytes(&shape))]);
            let ty = message(&[(1, Bytes(&tensor))]);
            message(&[(1, Bytes(name.as_bytes())), (2, Bytes(&ty))])
        };
        let entry =
            |k: &str, v: &str| message(&[(1, Bytes(k.as_bytes())), (2, Bytes(v.as_bytes()))]);
        let (loc, off, len) = (
            entry("location", location),
            entry("offset", "8"),
            entry("length", "16"),
        );
        let w = message(&[
            (1, Int(4)),
            (2, Int(1)),
            (8, Bytes(b"w")),
            (13, Bytes(&loc)),
            (13, Bytes(&off)),
            (13, Bytes(&len)),
            (14, Int(1)),
        ]);
        let node = message(&[
            (1, Bytes(b"x")),
            (1, Bytes(b"w")),
            (2, Bytes(b"y")),
            (4, Bytes(b"Add")),
        ]);
        let (x, y) = (value_info("x"), value_info("y"));
        let graph = message(&[
            (1, Bytes(&node)),
            (2, Bytes(b"g")),
            (5, Bytes(&w)),
            (11, Bytes(&x)),
            (12, Bytes(&y)),
        ]);
        let opset = message(&[(2, Int(17))]);
        message(&[(1, Int(8)), (7, Bytes(&graph)), (8, Bytes(&opset))])
    }

    /// The external weights may sit under another name, in another folder, behind a
    /// link: they reach ONNX Runtime from memory.
    #[test]
    fn external_weights_load_from_any_name_or_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let graph_dir = tmp.path().join("graph");
        let other = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&graph_dir).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let graph = graph_dir.join("add.onnx");
        std::fs::write(&graph, add_graph("model.safetensors")).unwrap();
        let mut bytes = vec![0xAAu8; 8];
        for v in [1.0f32, 2.0, 3.0, 4.0] {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        let weights = other.join("r16_model.safetensors");
        std::fs::write(&weights, &bytes).unwrap();
        let opts = RuntimeOptions {
            intra_threads: 1,
            ..Default::default()
        };
        let run = |m: &Model| {
            let out = m
                .run_named(vec![("x", TensorBuf::f32(&[4], vec![10.0; 4]))], &["y"])
                .unwrap();
            out[0].as_f32().unwrap().to_vec()
        };
        let external = |path: &Path| {
            [ExternalFile {
                location: "model.safetensors".into(),
                path: path.to_path_buf(),
            }]
        };
        let m = Model::load_with(&graph, &external(&weights), &opts).unwrap();
        assert_eq!(run(&m), [11.0, 12.0, 13.0, 14.0]);
        // Nothing named model.safetensors beside the graph: a plain load has no weights.
        assert!(Model::load(&graph, &opts).is_err());
        // A link to the weights in another folder (ONNX Runtime refuses such a link as
        // a file beside the graph).
        #[cfg(unix)]
        {
            let link = graph_dir.join("weights-link");
            std::os::unix::fs::symlink(&weights, &link).unwrap();
            let m = Model::load_with(&graph, &external(&link), &opts).unwrap();
            assert_eq!(run(&m), [11.0, 12.0, 13.0, 14.0]);
        }
        // A missing weights file is an error that names it.
        let gone = other.join("gone.safetensors");
        let e = Model::load_with(&graph, &external(&gone), &opts).unwrap_err();
        assert!(e.to_string().contains("gone.safetensors"), "{e}");
        // A file too short for the graph's offsets is refused, not read past its end;
        // an empty one (which maps to nothing) too.
        for len in [20, 0] {
            let short = other.join(format!("short{len}.safetensors"));
            std::fs::write(&short, &bytes[..len]).unwrap();
            let e = Model::load_with(&graph, &external(&short), &opts).unwrap_err();
            let e = e.to_string();
            assert!(
                e.contains("out of bounds") && e.contains(&format!("short{len}")),
                "{e}"
            );
        }
        // The map is gone once the model is loaded: the weights can be replaced.
        let m = Model::load_with(&graph, &external(&weights), &opts).unwrap();
        std::fs::remove_file(&weights).unwrap();
        assert_eq!(run(&m), [11.0, 12.0, 13.0, 14.0]);
    }

    #[test]
    fn unavailable_provider_falls_back_to_cpu_with_a_reason() {
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join(".cache/huggingface/hub/models--Kellenok--PP-OCRv6_manga/snapshots/d65838996a00ef6b1c73ca3a700d7a8c5fbbef8a/det/manga_det.onnx");
        if !dir.is_file() {
            return;
        }
        let opts = RuntimeOptions {
            intra_threads: 1,
            targets: vec![ExecutionTarget::Cuda(0), ExecutionTarget::Cpu],
            copies: 2,
            spinning: false,
        };
        let m = Model::load(&dir, &opts).unwrap();
        if !cfg!(feature = "cuda") {
            assert_eq!(m.target(), ExecutionTarget::Cpu);
            assert!(m.fallback_reason().is_some_and(|r| r.contains("cuda")));
        }
        let (shape, out) = m.run_f32(&[1, 3, 64, 64], vec![0.0; 3 * 64 * 64]).unwrap();
        assert_eq!(shape, vec![1, 1, 64, 64]);
        assert_eq!(out.len(), 64 * 64);
    }
}
