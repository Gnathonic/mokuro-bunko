//! ONNX Runtime sessions, behind a small seam so `bunko-ocr`'s shared runtime module
//! can replace this one later ([`SessionFactory`]).
//!
//! ## Concurrency
//!
//! ARCHITECTURE §3 wants N engine threads sharing one session per (model, device,
//! precision). `ort` 2.0.0-rc.13 makes `Session::run` take `&mut self` (its author does
//! not trust ONNX Runtime's documented thread-safe `Run` on every EP), which would
//! serialise those threads. [`SharedSession::run`] instead calls the C API's `Run`
//! through a shared reference for the EPs whose concurrent `Run` ONNX Runtime documents
//! and the 0.5/0.6 Python spike exercised (CPU, CUDA); every other EP is serialised by a
//! mutex. [`Sharing`] lets a caller force either policy.

use std::ffi::CString;
use std::fmt;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Mutex;

use ort::AsPointer;
use ort::memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::DynValue;

use crate::VlmError;
pub use crate::device::Device;

/// ONNX Runtime execution provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Cpu,
    Cuda,
    WebGpu,
    DirectMl,
    CoreMl,
}

impl Provider {
    /// The provider a device id means on this build: the CPU EP for `cpu`; for a GPU the
    /// first compiled-in GPU EP (CUDA, then DirectML, CoreML, WebGPU).
    pub fn for_device(device: Device) -> Result<Provider, VlmError> {
        match device {
            Device::Cpu => Ok(Provider::Cpu),
            Device::Gpu(_) => {
                if cfg!(feature = "cuda") {
                    Ok(Provider::Cuda)
                } else if cfg!(feature = "directml") {
                    Ok(Provider::DirectMl)
                } else if cfg!(feature = "coreml") {
                    Ok(Provider::CoreMl)
                } else if cfg!(feature = "webgpu") {
                    Ok(Provider::WebGpu)
                } else {
                    Err(VlmError::Config(
                        "this build has no GPU execution provider".into(),
                    ))
                }
            }
        }
    }

    /// Whether ONNX Runtime's concurrent `Run` on one session is relied on for this EP.
    fn concurrent_run(self) -> bool {
        matches!(self, Provider::Cpu | Provider::Cuda)
    }
}

/// How concurrent callers share one session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Sharing {
    /// Concurrent `Run` where the EP supports it, else serialised.
    #[default]
    Auto,
    /// Always one `Run` at a time.
    Serial,
}

/// Session construction knobs.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionOptions {
    pub device: Device,
    pub provider: Provider,
    /// ORT intra-op threads; 0 = ONNX Runtime's default (one per physical core).
    pub intra_threads: usize,
    /// Let idle intra-op threads spin (ORT default true). Off is kinder when several
    /// caller threads share the pool.
    pub spinning: bool,
    pub sharing: Sharing,
}

impl SessionOptions {
    pub fn new(device: Device) -> Result<Self, VlmError> {
        Ok(Self {
            device,
            provider: Provider::for_device(device)?,
            intra_threads: 0,
            spinning: true,
            sharing: Sharing::Auto,
        })
    }

    pub fn cpu(intra_threads: usize) -> Self {
        Self {
            device: Device::Cpu,
            provider: Provider::Cpu,
            intra_threads,
            spinning: true,
            sharing: Sharing::Auto,
        }
    }
}

/// Builds sessions. The seam `bunko-ocr`'s runtime module will implement.
pub trait SessionFactory: Send + Sync {
    fn open(&self, model: &Path, opts: &SessionOptions) -> Result<SharedSession, VlmError>;
}

/// The default factory: `ort` with the downloaded ONNX Runtime build.
#[derive(Clone, Copy, Debug, Default)]
pub struct OrtSessionFactory;

fn ort_err<E: fmt::Display>(what: &str) -> impl FnOnce(E) -> VlmError + '_ {
    move |e| VlmError::Runtime(format!("{what}: {e}"))
}

impl SessionFactory for OrtSessionFactory {
    fn open(&self, model: &Path, opts: &SessionOptions) -> Result<SharedSession, VlmError> {
        let what = format!("loading {}", model.display());
        let mut b = Session::builder()
            .map_err(ort_err(&what))?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(ort_err(&what))?
            .with_inter_threads(1)
            .map_err(ort_err(&what))?;
        if opts.intra_threads > 0 {
            b = b
                .with_intra_threads(opts.intra_threads)
                .map_err(ort_err(&what))?;
        }
        if !opts.spinning {
            b = b
                .with_intra_op_spinning(false)
                .map_err(ort_err(&what))?
                .with_inter_op_spinning(false)
                .map_err(ort_err(&what))?;
        }
        if opts.provider == Provider::Cpu {
            // Every call has new shapes (crop counts, patch grids, KV lengths), so a
            // memory pattern is planned per run and its block held in the arena on
            // top of the per-tensor chunks: off, hayai-nova's peak RSS on the CPU
            // drops by ~270 MB at the same speed. The CPU arena itself stays on: off,
            // every run's large tensors are fresh mmaps and the page faults cost ~8%
            // of the CPU time (measured, 20-page volume).
            b = b.with_memory_pattern(false).map_err(ort_err(&what))?;
        }
        b = register_provider(b, opts).map_err(ort_err(&what))?;
        let session = b.commit_from_file(model).map_err(ort_err(&what))?;
        #[cfg(all(feature = "webgpu", target_os = "linux"))]
        if opts.provider == Provider::WebGpu {
            webgpu_exit::register();
        }
        SharedSession::new(session, opts)
    }
}

#[allow(unused_variables)]
fn register_provider(
    b: ort::session::builder::SessionBuilder,
    opts: &SessionOptions,
) -> Result<ort::session::builder::SessionBuilder, String> {
    let id = match opts.device {
        Device::Cpu => 0,
        Device::Gpu(n) => i32::from(n),
    };
    let ep: Option<ort::ep::ExecutionProviderDispatch> = match opts.provider {
        Provider::Cpu => None,
        #[cfg(feature = "cuda")]
        Provider::Cuda => Some(
            ort::ep::CUDA::default()
                .with_device_id(id)
                .build()
                .error_on_failure(),
        ),
        #[cfg(feature = "webgpu")]
        Provider::WebGpu => Some(webgpu_ep(id).build().error_on_failure()),
        #[cfg(feature = "directml")]
        Provider::DirectMl => Some(
            ort::ep::DirectML::default()
                .with_device_id(id)
                .build()
                .error_on_failure(),
        ),
        #[cfg(feature = "coreml")]
        Provider::CoreMl => Some(ort::ep::CoreML::default().build().error_on_failure()),
        #[allow(unreachable_patterns)]
        other => {
            return Err(format!(
                "{other:?} execution provider is not compiled into this build"
            ));
        }
    };
    match ep {
        None => Ok(b),
        Some(ep) => b.with_execution_providers([ep]).map_err(|e| e.to_string()),
    }
}

/// Every session of the WebGPU EP shares one WebGPU context per device (its device,
/// queue, command encoder and buffer cache), which is not thread-safe: two `Run`s on
/// different sessions at once crash the process (SIGSEGV with two engine threads), and so
/// does creating or dropping device tensors on one thread while another runs ("corrupted
/// double-linked list"), both measured on RADV. All of it is serialised process-wide.
static WEBGPU_RUN: Mutex<()> = Mutex::new(());

std::thread_local! {
    static HOLDS_WEBGPU: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Holds the process-wide WebGPU lock (see [`WEBGPU_RUN`]) while alive; runs on this
/// thread then skip their own locking. Take it before creating any device tensor and
/// drop it after the last one is gone.
pub struct WebGpuGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

impl WebGpuGuard {
    pub fn lock() -> Self {
        let g = WEBGPU_RUN.lock().unwrap_or_else(|p| p.into_inner());
        HOLDS_WEBGPU.with(|h| h.set(true));
        Self(g)
    }
}

impl Drop for WebGpuGuard {
    fn drop(&mut self) {
        HOLDS_WEBGPU.with(|h| h.set(false));
    }
}

/// The WebGPU EP for context `id` (ONNX Runtime's defaults otherwise: buffer caches,
/// validation and memory patterns made no measurable difference, see
/// docs/rust-port/VULKAN.md).
#[cfg(feature = "webgpu")]
fn webgpu_ep(id: i32) -> ort::ep::WebGPU {
    ort::ep::WebGPU::default().with_device_id(id)
}

/// Releases ONNX Runtime's WebGPU contexts (and Dawn's Vulkan instance) from an `atexit`
/// handler, i.e. before the dynamic loader finalizes libraries. Otherwise `ort` releases
/// the ONNX Runtime environment from `.fini_array`, after the Vulkan loader has already
/// unloaded the driver it opened at run time, and destroying the instance jumps into the
/// unmapped driver: SIGSEGV at every exit on NVIDIA (RTX 4090, driver 595; RADV is
/// spared by luck). The handler is registered right after the first WebGPU session is
/// created, i.e. after the driver was loaded and registered its own exit handler, so
/// (last in, first out) it runs before the driver tears itself down. ONNX Runtime's own
/// cleanup later finds nothing left to release.
#[cfg(all(feature = "webgpu", target_os = "linux"))]
mod webgpu_exit {
    unsafe extern "C" {
        /// `onnxruntime::webgpu::CleanupWebGpuContexts()` (ORT's static library; what
        /// `OrtEnv`'s destructor calls). Idempotent.
        #[link_name = "_ZN11onnxruntime6webgpu21CleanupWebGpuContextsEv"]
        fn ort_cleanup_webgpu_contexts();
        fn atexit(cb: extern "C" fn()) -> i32;
    }

    extern "C" fn on_exit() {
        let _g = super::WEBGPU_RUN.lock().unwrap_or_else(|p| p.into_inner());
        // SAFETY: a plain C++ function without arguments; it locks its own state.
        unsafe { ort_cleanup_webgpu_contexts() };
    }

    pub(super) fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: registers a static function with the C runtime.
            unsafe { atexit(on_exit) };
        });
    }
}

/// One loaded graph that any number of threads may run.
pub struct SharedSession {
    /// Dropped by hand (see the `Drop` impl): a WebGPU session's buffers go back to the
    /// shared context under its lock.
    session: std::mem::ManuallyDrop<Session>,
    inputs: Vec<CString>,
    outputs: Vec<CString>,
    serial: Option<Mutex<()>>,
    device: Device,
    provider: Provider,
}

impl fmt::Debug for SharedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedSession")
            .field("inputs", &self.inputs)
            .field("outputs", &self.outputs)
            .field("serial", &self.serial.is_some())
            .field("device", &self.device)
            .finish()
    }
}

impl Drop for SharedSession {
    fn drop(&mut self) {
        let _guard = (self.provider == Provider::WebGpu && !HOLDS_WEBGPU.with(|h| h.get()))
            .then(|| WEBGPU_RUN.lock().unwrap_or_else(|p| p.into_inner()));
        // SAFETY: dropped exactly once, here; the field is never used afterwards.
        unsafe { std::mem::ManuallyDrop::drop(&mut self.session) };
    }
}

impl SharedSession {
    /// Wraps an already built session (for factories other than [`OrtSessionFactory`]).
    pub fn new(session: Session, opts: &SessionOptions) -> Result<Self, VlmError> {
        let cs = |n: &str| {
            CString::new(n).map_err(|_| VlmError::Runtime(format!("bad tensor name {n:?}")))
        };
        let inputs = session
            .inputs()
            .iter()
            .map(|o| cs(o.name()))
            .collect::<Result<_, _>>()?;
        let outputs = session
            .outputs()
            .iter()
            .map(|o| cs(o.name()))
            .collect::<Result<_, _>>()?;
        let concurrent = opts.sharing == Sharing::Auto && opts.provider.concurrent_run();
        Ok(Self {
            session: std::mem::ManuallyDrop::new(session),
            inputs,
            outputs,
            serial: (!concurrent).then(|| Mutex::new(())),
            device: opts.device,
            provider: opts.provider,
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn device(&self) -> Device {
        self.device
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    pub fn input_names(&self) -> impl Iterator<Item = &str> {
        self.inputs.iter().map(|c| c.to_str().unwrap_or(""))
    }

    pub fn output_names(&self) -> impl Iterator<Item = &str> {
        self.outputs.iter().map(|c| c.to_str().unwrap_or(""))
    }

    /// Element type of input `i`.
    pub fn input_type(&self, i: usize) -> Option<ort::value::TensorElementType> {
        self.session
            .inputs()
            .get(i)
            .and_then(|o| o.dtype().tensor_type())
    }

    /// Element type of output `i`.
    pub fn output_type(&self, i: usize) -> Option<ort::value::TensorElementType> {
        self.session
            .outputs()
            .get(i)
            .and_then(|o| o.dtype().tensor_type())
    }

    /// An allocator for device memory of this session's EP, when outputs should stay on
    /// the device (KV caches). `None` on the CPU.
    pub fn device_allocator(&self) -> Result<Option<Allocator>, VlmError> {
        let (dev, id) = match (self.provider, self.device) {
            (Provider::Cuda, Device::Gpu(n)) => (AllocationDevice::CUDA, i32::from(n)),
            // The WebGPU EP's buffers (one adapter per session: device id 0 of its context).
            (Provider::WebGpu, Device::Gpu(_)) => (AllocationDevice::WEBGPU_BUFFER, 0),
            _ => return Ok(None),
        };
        let info = MemoryInfo::new(dev, id, AllocatorType::Device, MemoryType::Default)
            .map_err(ort_err("memory info"))?;
        Allocator::new(&self.session, info)
            .map(Some)
            .map_err(ort_err("device allocator"))
    }

    /// Runs the graph with every input, in graph order. `prealloc[i]`, when given, is the
    /// value output `i` is written into (it must have the output's shape); other outputs
    /// are allocated by ONNX Runtime in CPU memory. Returns all outputs in graph order.
    pub fn run(
        &self,
        inputs: &[&DynValue],
        mut prealloc: Vec<Option<DynValue>>,
    ) -> Result<Vec<DynValue>, VlmError> {
        if inputs.len() != self.inputs.len() {
            return Err(VlmError::Runtime(format!(
                "{} inputs given, graph takes {}",
                inputs.len(),
                self.inputs.len()
            )));
        }
        prealloc.resize_with(self.outputs.len(), || None);
        const STACK: usize = 64;
        let in_len = self.inputs.len();
        let out_len = self.outputs.len();
        let mut in_names_arr = [ptr::null::<std::ffi::c_char>(); STACK];
        let mut in_vals_arr = [ptr::null::<ort::sys::OrtValue>(); STACK];
        let mut out_names_arr = [ptr::null::<std::ffi::c_char>(); STACK];
        let mut out_vals_arr = [ptr::null_mut::<ort::sys::OrtValue>(); STACK];
        let mut in_names_vec = Vec::new();
        let mut in_vals_vec = Vec::new();
        let mut out_names_vec = Vec::new();
        let mut out_vals_vec = Vec::new();
        let (in_names_ptr, in_vals_ptr) = if in_len <= STACK {
            for i in 0..in_len {
                in_names_arr[i] = self.inputs[i].as_ptr();
                in_vals_arr[i] = inputs[i].ptr();
            }
            (in_names_arr.as_ptr(), in_vals_arr.as_ptr())
        } else {
            in_names_vec.extend(self.inputs.iter().map(|c| c.as_ptr()));
            in_vals_vec.extend(inputs.iter().map(|v| v.ptr()));
            (in_names_vec.as_ptr(), in_vals_vec.as_ptr())
        };
        let (out_names_ptr, out_vals_slice): (
            *const *const std::ffi::c_char,
            &mut [*mut ort::sys::OrtValue],
        ) = if out_len <= STACK {
            for i in 0..out_len {
                out_names_arr[i] = self.outputs[i].as_ptr();
                out_vals_arr[i] = prealloc[i]
                    .as_mut()
                    .map_or(ptr::null_mut(), |v| v.ptr_mut());
            }
            (out_names_arr.as_ptr(), &mut out_vals_arr[..out_len])
        } else {
            out_names_vec.extend(self.outputs.iter().map(|c| c.as_ptr()));
            out_vals_vec.extend(
                prealloc
                    .iter_mut()
                    .map(|v| v.as_mut().map_or(ptr::null_mut(), |v| v.ptr_mut())),
            );
            (out_names_vec.as_ptr(), out_vals_vec.as_mut_slice())
        };
        let _guard = if self.provider == Provider::WebGpu {
            (!HOLDS_WEBGPU.with(|h| h.get()))
                .then(|| WEBGPU_RUN.lock().unwrap_or_else(|p| p.into_inner()))
        } else {
            self.serial
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|p| p.into_inner()))
        };
        // SAFETY: names and values outlive the call; `out_vals_slice` has one slot per output,
        // pre-filled with owned values or null. Concurrency: see the module docs.
        let status = unsafe {
            (ort::api().Run)(
                self.session.ptr().cast_mut(),
                ptr::null(),
                in_names_ptr,
                in_vals_ptr,
                in_len,
                out_names_ptr,
                out_len,
                out_vals_slice.as_mut_ptr(),
            )
        };
        let out_vals = out_vals_slice;
        // SAFETY: `status` comes straight from the C API.
        unsafe { ort::Error::result_from_status(status) }.map_err(ort_err("run"))?;
        let mut out = Vec::with_capacity(out_vals.len());
        for (slot, &p) in prealloc.into_iter().zip(out_vals.iter()) {
            match slot {
                Some(v) => out.push(v),
                None => {
                    let p = NonNull::new(p)
                        .ok_or_else(|| VlmError::Runtime("run returned a null output".into()))?;
                    // SAFETY: an output ORT allocated for us; we take ownership, keeping
                    // the session alive as long as the value.
                    out.push(unsafe { DynValue::from_ptr(p, Some(self.session.inner())) });
                }
            }
        }
        Ok(out)
    }
}
