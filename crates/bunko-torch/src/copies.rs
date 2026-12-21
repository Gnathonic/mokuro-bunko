//! Copies between the host and a GPU.
//!
//! On CUDA and the CPU these are libtorch's own (`to_device`). On ROCm they go through a
//! HIP stream of ours, because the HIP runtime the packs ship (ROCm 7.1) never frees what
//! a blocking copy leaves on the stream it runs on:
//!
//! * Its list of completion signals takes a new one whenever the next is not marked done,
//!   and a blocking copy that finishes before the runtime looks is never marked (upstream
//!   dropped that condition in ROCm 7.2). The list only grows; the pool behind it, shared
//!   memory, doubles each time it is empty.
//! * The command object of each blocking copy stays queued until something waits for the
//!   whole stream.
//!
//! libtorch copies on the default stream, which lives as long as the process, so a worker
//! grew with every weight it loaded and every input it uploaded. Destroying a stream frees
//! both, so ours is replaced every 1,024 copies.

use tch::{Device as TDev, Tensor};

/// `t` on `dev`, as a new tensor when it has to move.
pub(crate) fn to_device(t: &Tensor, dev: TDev) -> Tensor {
    #[cfg(target_os = "linux")]
    if let Some(moved) = hip::to_device(t, dev) {
        return moved;
    }
    t.to_device(dev)
}

#[cfg(target_os = "linux")]
mod hip {
    use std::collections::HashMap;
    use std::collections::hash_map::Entry;
    use std::ffi::{c_int, c_uint, c_void};
    use std::sync::{Mutex, OnceLock};

    use libloading::os::unix::{Library, RTLD_LAZY};
    use tch::{Device as TDev, Tensor};

    /// Copies a stream carries before it is replaced: often enough that what it holds
    /// stays at a few MB, seldom enough that the swap (about 1.5 ms) does not show. No
    /// copy is ever in flight at the swap: each one blocks, under the lock of `STREAMS`.
    const COPIES_PER_STREAM: u32 = 1024;

    const SUCCESS: c_int = 0;
    const HOST_TO_DEVICE: c_int = 1;
    const DEVICE_TO_HOST: c_int = 2;
    /// `hipStreamNonBlocking`: no implicit ordering with the default stream (we wait for
    /// that one ourselves).
    const NON_BLOCKING: c_uint = 1;

    /// The entry points of the HIP runtime libtorch loaded.
    struct Api {
        get_device: unsafe extern "C" fn(*mut c_int) -> c_int,
        set_device: unsafe extern "C" fn(c_int) -> c_int,
        create: unsafe extern "C" fn(*mut *mut c_void, c_uint) -> c_int,
        destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
        synchronize: unsafe extern "C" fn(*mut c_void) -> c_int,
        copy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int, *mut c_void) -> c_int,
    }

    /// None where no HIP runtime is loaded (the CPU and CUDA packs). Asked for only once a
    /// tensor is to move to or from a GPU, when libtorch has loaded its runtime.
    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| {
            const RTLD_NOLOAD: c_int = 0x4;
            // SAFETY: NOLOAD loads nothing, so no initialiser runs.
            let lib = ["libamdhip64.so.7", "libamdhip64.so"]
                .iter()
                .find_map(|&n| unsafe { Library::open(Some(n), RTLD_LAZY | RTLD_NOLOAD) }.ok())?;
            // SAFETY: the signatures of HIP's C API. libtorch keeps the library loaded.
            unsafe {
                Some(Api {
                    get_device: *lib.get(b"hipGetDevice\0").ok()?,
                    set_device: *lib.get(b"hipSetDevice\0").ok()?,
                    create: *lib.get(b"hipStreamCreateWithFlags\0").ok()?,
                    destroy: *lib.get(b"hipStreamDestroy\0").ok()?,
                    synchronize: *lib.get(b"hipStreamSynchronize\0").ok()?,
                    copy: *lib.get(b"hipMemcpyWithStream\0").ok()?,
                })
            }
        })
        .as_ref()
    }

    struct Stream {
        handle: *mut c_void,
        copies: u32,
    }

    // SAFETY: a HIP stream handle may be used from any thread; ours are used under the
    // lock of `STREAMS`.
    unsafe impl Send for Stream {}

    /// The copy stream of each device index.
    static STREAMS: Mutex<Option<HashMap<c_int, Stream>>> = Mutex::new(None);

    /// None: not a copy between the host and a HIP device, or HIP refused it (libtorch
    /// then does the copy, and reports what is wrong).
    pub(super) fn to_device(t: &Tensor, dev: TDev) -> Option<Tensor> {
        let (index, kind) = match (t.device(), dev) {
            (TDev::Cpu, TDev::Cuda(n)) => (n, HOST_TO_DEVICE),
            (TDev::Cuda(n), TDev::Cpu) => (n, DEVICE_TO_HOST),
            _ => return None,
        };
        let api = api()?;
        let src = t.f_contiguous().ok()?;
        let dst = Tensor::f_empty(src.size(), (src.kind(), dev)).ok()?;
        let bytes = src.numel() * src.kind().elt_size_in_bytes();
        if bytes > 0 {
            copy(api, index as c_int, kind, &dst, &src, bytes)?;
        }
        Some(dst)
    }

    fn copy(
        api: &Api,
        device: c_int,
        kind: c_int,
        dst: &Tensor,
        src: &Tensor,
        bytes: usize,
    ) -> Option<()> {
        let mut streams = STREAMS.lock().unwrap_or_else(|p| p.into_inner());
        let streams = streams.get_or_insert_with(HashMap::new);
        let mut before = 0;
        // SAFETY: plain HIP calls with live out pointers. `dst` and `src` are contiguous
        // tensors of `bytes` bytes that outlive the copy, which is a blocking one. The
        // default stream (null) is waited for first: `src` may still be being written on
        // it, and the memory of `dst` may still be in use by work queued before libtorch's
        // allocator took it back.
        unsafe {
            if (api.get_device)(&mut before) != SUCCESS {
                return None;
            }
            if before != device && (api.set_device)(device) != SUCCESS {
                return None;
            }
            let done = (|| {
                if (api.synchronize)(std::ptr::null_mut()) != SUCCESS {
                    return None;
                }
                if streams
                    .get(&device)
                    .is_some_and(|s| s.copies >= COPIES_PER_STREAM)
                {
                    let old = streams.remove(&device)?;
                    (api.destroy)(old.handle);
                }
                let s = match streams.entry(device) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => {
                        let mut handle = std::ptr::null_mut();
                        if (api.create)(&mut handle, NON_BLOCKING) != SUCCESS {
                            return None;
                        }
                        e.insert(Stream { handle, copies: 0 })
                    }
                };
                s.copies += 1;
                let r = (api.copy)(dst.data_ptr(), src.data_ptr(), bytes, kind, s.handle);
                (r == SUCCESS).then_some(())
            })();
            if before != device {
                (api.set_device)(before);
            }
            done
        }
    }
}
