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
//! grew with every weight it loaded, every input it uploaded and every poll of a decode
//! loop. Destroying a stream frees both, so ours is replaced every 1,024 copies.

use tch::{Device as TDev, TchError, Tensor};

/// `t` on `dev`, as a new tensor when it has to move.
pub(crate) fn to_device(t: &Tensor, dev: TDev) -> Tensor {
    f_to_device(t, dev).unwrap_or_else(|e| panic!("{e}"))
}

/// [`to_device`], handing libtorch's error back.
pub(crate) fn f_to_device(t: &Tensor, dev: TDev) -> Result<Tensor, TchError> {
    #[cfg(target_os = "linux")]
    if let Some(moved) = hip::to_device(t, dev) {
        return Ok(moved);
    }
    t.f_to_device(dev)
}

#[cfg(target_os = "linux")]
mod hip {
    use std::collections::HashMap;
    use std::ffi::{c_int, c_uint, c_void};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    use libloading::os::unix::Library;
    use tch::{Device as TDev, Tensor};

    /// Copies a stream carries before it is replaced: often enough that what it holds
    /// stays at a few MB, seldom enough that the swap (about 1.5 ms) does not show. No
    /// copy is ever in flight at the swap: each one blocks, under its device's lock.
    const COPIES_PER_STREAM: u32 = 1024;

    const SUCCESS: c_int = 0;
    const HOST_TO_DEVICE: c_int = 1;
    const DEVICE_TO_HOST: c_int = 2;
    /// `hipStreamNonBlocking`: no implicit ordering with the default stream (we wait for
    /// that one ourselves).
    const NON_BLOCKING: c_uint = 1;

    /// The entry points of the HIP runtime libtorch runs on.
    struct Api {
        get_device: unsafe extern "C" fn(*mut c_int) -> c_int,
        set_device: unsafe extern "C" fn(c_int) -> c_int,
        create: unsafe extern "C" fn(*mut *mut c_void, c_uint) -> c_int,
        destroy: unsafe extern "C" fn(*mut c_void) -> c_int,
        synchronize: unsafe extern "C" fn(*mut c_void) -> c_int,
        copy: unsafe extern "C" fn(*mut c_void, *const c_void, usize, c_int, *mut c_void) -> c_int,
        /// Keeps the functions above loaded.
        _lib: Option<Library>,
    }

    impl Api {
        /// The runtime that `lib` (libtorch's ROCm half) is linked to.
        fn of(lib: Library) -> Option<Api> {
            // SAFETY: the signatures of HIP's C API; `_lib` keeps the library, and with
            // it the runtime it depends on, for as long as the pointers.
            unsafe {
                Some(Api {
                    get_device: *lib.get(b"hipGetDevice\0").ok()?,
                    set_device: *lib.get(b"hipSetDevice\0").ok()?,
                    create: *lib.get(b"hipStreamCreateWithFlags\0").ok()?,
                    destroy: *lib.get(b"hipStreamDestroy\0").ok()?,
                    synchronize: *lib.get(b"hipStreamSynchronize\0").ok()?,
                    copy: *lib.get(b"hipMemcpyWithStream\0").ok()?,
                    _lib: Some(lib),
                })
            }
        }
    }

    /// None unless this pack's GPU half is ROCm's. (A CUDA pack's tensors are on
    /// `Cuda` devices too, and another library of this process may have loaded a HIP
    /// runtime.) Asked for only once a tensor is to move to or from a GPU, when the GPU
    /// half is loaded.
    fn copier() -> Option<&'static Copier> {
        static COPIER: OnceLock<Option<Copier>> = OnceLock::new();
        COPIER
            .get_or_init(|| {
                let rocm = crate::gpu::backend() == Some("rocm");
                let api = Api::of(rocm.then(|| crate::gpu::gpu_half("libtorch_hip.so"))??)?;
                Some(Copier::new(api))
            })
            .as_ref()
    }

    /// None: not a copy between the host and a HIP device, or HIP refused it (libtorch
    /// then does the copy, and reports what is wrong).
    pub(super) fn to_device(t: &Tensor, dev: TDev) -> Option<Tensor> {
        let (index, kind) = match (t.device(), dev) {
            (TDev::Cpu, TDev::Cuda(n)) => (n, HOST_TO_DEVICE),
            (TDev::Cuda(n), TDev::Cpu) => (n, DEVICE_TO_HOST),
            _ => return None,
        };
        let copier = copier()?;
        let src = t.f_contiguous().ok()?;
        let dst = Tensor::f_empty(src.size(), (src.kind(), dev)).ok()?;
        let bytes = src.numel() * src.kind().elt_size_in_bytes();
        if bytes > 0 {
            // SAFETY: contiguous tensors of `bytes` bytes that outlive the call.
            unsafe { copier.copy(index as c_int, kind, dst.data_ptr(), src.data_ptr(), bytes)? };
        }
        Some(dst)
    }

    /// A device's copy stream. Null: none made yet.
    struct Stream {
        handle: *mut c_void,
        copies: u32,
    }

    // SAFETY: a HIP stream handle may be used from any thread; ours are used under their
    // lock.
    unsafe impl Send for Stream {}

    struct Copier {
        api: Api,
        /// The stream of each device index, each with a lock of its own: a copy waits for
        /// earlier work of its card, which must not hold up another card.
        streams: Mutex<HashMap<c_int, Arc<Mutex<Stream>>>>,
    }

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    impl Copier {
        fn new(api: Api) -> Copier {
            Copier {
                api,
                streams: Mutex::default(),
            }
        }

        /// A blocking copy of `bytes` on the stream of `device`; None when HIP refused.
        ///
        /// # Safety
        /// `dst` and `src` are `bytes` long, on the sides `kind` says, and outlive the call.
        unsafe fn copy(
            &self,
            device: c_int,
            kind: c_int,
            dst: *mut c_void,
            src: *const c_void,
            bytes: usize,
        ) -> Option<()> {
            let api = &self.api;
            let stream = lock(&self.streams)
                .entry(device)
                .or_insert_with(|| {
                    Arc::new(Mutex::new(Stream {
                        handle: std::ptr::null_mut(),
                        copies: 0,
                    }))
                })
                .clone();
            let mut s = lock(&stream);
            let mut before = 0;
            // SAFETY: plain HIP calls with live out pointers, and the caller's promise. The
            // default stream (null) is waited for first: `src` may still be being written on
            // it, and the memory of `dst` may still be in use by work queued before
            // libtorch's allocator took it back. The current device is this thread's own.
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
                    if s.copies >= COPIES_PER_STREAM {
                        (api.destroy)(s.handle);
                        s.handle = std::ptr::null_mut();
                        s.copies = 0;
                    }
                    if s.handle.is_null() {
                        let mut handle = std::ptr::null_mut();
                        if (api.create)(&mut handle, NON_BLOCKING) != SUCCESS {
                            return None;
                        }
                        s.handle = handle;
                    }
                    s.copies += 1;
                    ((api.copy)(dst, src, bytes, kind, s.handle) == SUCCESS).then_some(())
                })();
                if before != device {
                    (api.set_device)(before);
                }
                done
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::path::Path;
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc::channel;
        use std::time::Duration;

        use super::*;

        static CREATED: AtomicUsize = AtomicUsize::new(0);
        static DESTROYED: AtomicUsize = AtomicUsize::new(0);
        static COPIED: AtomicUsize = AtomicUsize::new(0);
        /// Device 0's first copy waits here twice: once running, once to go on.
        static GATE: Barrier = Barrier::new(2);
        static GATED: AtomicUsize = AtomicUsize::new(0);
        thread_local!(static CURRENT: std::cell::Cell<c_int> = const { std::cell::Cell::new(0) });

        unsafe extern "C" fn get(d: *mut c_int) -> c_int {
            unsafe { *d = CURRENT.get() };
            0
        }
        unsafe extern "C" fn set(d: c_int) -> c_int {
            CURRENT.set(d);
            0
        }
        unsafe extern "C" fn create(s: *mut *mut c_void, _: c_uint) -> c_int {
            let n = CREATED.fetch_add(1, Ordering::SeqCst) + 1;
            unsafe { *s = std::ptr::without_provenance_mut(n) };
            0
        }
        unsafe extern "C" fn destroy(_: *mut c_void) -> c_int {
            DESTROYED.fetch_add(1, Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn synchronize(_: *mut c_void) -> c_int {
            if CURRENT.get() == 0 && GATED.fetch_add(1, Ordering::SeqCst) == 0 {
                GATE.wait();
                GATE.wait();
            }
            0
        }
        unsafe extern "C" fn copy(
            _: *mut c_void,
            _: *const c_void,
            _: usize,
            _: c_int,
            s: *mut c_void,
        ) -> c_int {
            assert!(!s.is_null(), "a copy on the default stream");
            COPIED.fetch_add(1, Ordering::SeqCst);
            0
        }

        /// A card that is busy holds up its own copies only, and callers that share a card
        /// replace its stream once per 1,024 copies.
        #[test]
        fn a_busy_card_holds_up_no_other_and_a_stream_is_replaced_once() {
            let copier = Copier::new(Api {
                get_device: get,
                set_device: set,
                create,
                destroy,
                synchronize,
                copy,
                _lib: None,
            });
            let one = |device| {
                let (mut dst, src) = (0u8, 1u8);
                // SAFETY: one byte each; the fake copies nothing.
                let r = unsafe {
                    copier.copy(
                        device,
                        HOST_TO_DEVICE,
                        (&raw mut dst).cast(),
                        (&raw const src).cast(),
                        1,
                    )
                };
                assert_eq!(r, Some(()));
                assert_eq!(CURRENT.get(), 0, "the thread's device is put back");
            };
            std::thread::scope(|s| {
                s.spawn(|| one(0));
                GATE.wait();
                let (done, wait) = channel();
                s.spawn(move || {
                    one(1);
                    done.send(()).unwrap();
                });
                let other = wait.recv_timeout(Duration::from_secs(10));
                GATE.wait();
                other.expect("device 1 waited for device 0");
            });
            assert_eq!(CREATED.load(Ordering::SeqCst), 2);
            // Device 0 has carried one copy: 1,023 more fit its stream, the next does not.
            let copies = |n: usize| {
                std::thread::scope(|s| {
                    for t in 0..8 {
                        s.spawn(move || (0..n / 8 + usize::from(t < n % 8)).for_each(|_| one(0)));
                    }
                })
            };
            copies(1023);
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 0);
            copies(1024);
            assert_eq!(DESTROYED.load(Ordering::SeqCst), 1);
            assert_eq!(CREATED.load(Ordering::SeqCst), 3);
            assert_eq!(COPIED.load(Ordering::SeqCst), 2 + 1023 + 1024);
        }

        /// A library that counts the calls into the HIP functions it exports.
        const COUNTING_HIP: &str = r#"
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
static CALLS: AtomicUsize = AtomicUsize::new(0);
#[unsafe(no_mangle)] pub extern "C" fn stand_in_calls() -> usize { CALLS.load(SeqCst) }
fn count() -> i32 { CALLS.fetch_add(1, SeqCst); 0 }
#[unsafe(no_mangle)] pub extern "C" fn hipGetDevice(d: *mut i32) -> i32 { unsafe { *d = 0 }; count() }
#[unsafe(no_mangle)] pub extern "C" fn hipSetDevice(_: i32) -> i32 { count() }
#[unsafe(no_mangle)] pub extern "C" fn hipStreamCreateWithFlags(s: *mut usize, _: u32) -> i32 { unsafe { *s = 1 }; count() }
#[unsafe(no_mangle)] pub extern "C" fn hipStreamDestroy(_: usize) -> i32 { count() }
#[unsafe(no_mangle)] pub extern "C" fn hipStreamSynchronize(_: usize) -> i32 { count() }
#[unsafe(no_mangle)] pub extern "C" fn hipMemcpyWithStream(_: usize, _: usize, _: usize, _: i32, _: usize) -> i32 { count() }
"#;

        /// With a CUDA pack no HIP function is called, though a HIP runtime is loaded; a
        /// ROCm pack uses the one its own half of libtorch brings. Each in a process of its
        /// own, as the pack's kind is decided once per process.
        #[test]
        fn hip_is_used_by_a_rocm_pack_only() {
            const CHILD: &str = "BUNKO_TEST_HIP_CHILD";
            if let Some(dir) = std::env::var_os(CHILD) {
                return child(Path::new(&dir));
            }
            let me = std::env::current_exe().unwrap();
            for half in ["libtorch_cuda.so", "libtorch_hip.so"] {
                let dir = tempfile::tempdir().unwrap();
                let rs = dir.path().join("hip.rs");
                std::fs::write(&rs, COUNTING_HIP).unwrap();
                for (crate_name, out) in [("half", half), ("system", "libamdhip64.so.7")] {
                    let built = std::process::Command::new("rustc")
                        .args(["--edition", "2024", "--crate-type", "cdylib"])
                        .args(["--crate-name", crate_name, "-A", "warnings", "-o"])
                        .arg(dir.path().join(out))
                        .arg(&rs)
                        .arg("-Clink-arg=-Wl,-soname,".to_string() + out)
                        .status()
                        .unwrap();
                    assert!(built.success());
                }
                let out = std::process::Command::new(&me)
                    .args(["--exact", "--nocapture"])
                    .arg("copies::hip::tests::hip_is_used_by_a_rocm_pack_only")
                    .env(CHILD, dir.path())
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(
                    out.status.success() && text.contains("1 passed"),
                    "{half}: {text}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }

        fn child(dir: &Path) {
            use libloading::os::unix::{RTLD_GLOBAL, RTLD_NOW};
            type Calls = unsafe extern "C" fn() -> usize;
            // Somebody else's HIP runtime, its symbols global.
            let system = dir.join("libamdhip64.so.7");
            // SAFETY: the library built above.
            let system = unsafe { Library::open(Some(system), RTLD_NOW | RTLD_GLOBAL) }.unwrap();
            crate::gpu::init(Some(dir), false).unwrap();
            let rocm = dir.join("libtorch_hip.so").is_file();
            let backend = if rocm { "rocm" } else { "cuda" };
            assert_eq!(crate::gpu::backend(), Some(backend));
            let half = crate::gpu::gpu_half(if rocm {
                "libtorch_hip.so"
            } else {
                "libtorch_cuda.so"
            })
            .unwrap();
            // SAFETY: the signature of `stand_in_calls`.
            let calls = |l: &Library| unsafe { l.get::<Calls>(b"stand_in_calls\0").unwrap()() };
            let t = Tensor::from_slice(&[1u8, 2]);
            // (This libtorch has no GPU: with ROCm it is the copy itself that is tried.)
            assert!(to_device(&t, TDev::Cuda(0)).is_none());
            match copier() {
                None => assert!(!rocm, "a ROCm pack without HIP"),
                Some(c) => {
                    assert!(rocm, "a CUDA pack with HIP");
                    let (mut dst, src) = (0u8, 1u8);
                    // SAFETY: one byte each; the stand-in copies nothing.
                    let r = unsafe {
                        let (d, s) = ((&raw mut dst).cast(), (&raw const src).cast());
                        c.copy(0, DEVICE_TO_HOST, d, s, 1)
                    };
                    assert_eq!(r, Some(()));
                }
            }
            // Get the device, wait for the default stream, create a stream, copy.
            assert_eq!(calls(&half), if rocm { 4 } else { 0 });
            assert_eq!(calls(&system), 0, "the wrong HIP runtime was used");
        }
    }
}
