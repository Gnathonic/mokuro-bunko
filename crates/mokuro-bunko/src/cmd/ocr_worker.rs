//! `ocr-worker` (hidden): the OCR of this server, or of this processor (`processor
//! serve`), in a process either starts when it has OCR to do (`crate::local_ocr`;
//! "server" below is whichever started it). Frames on standard input and output
//! (`bunko_processor::worker`), the log on standard error. In order:
//!
//! 1. The frames get a descriptor of their own and standard output becomes standard
//!    error, before any OCR backend loads: a native library that prints cannot corrupt
//!    a frame.
//! 2. Plain log lines on standard error, which the server logs as its own.
//! 3. A watchdog: the worker exits once the server is no longer its parent (the end of
//!    its input makes it leave as well).
//! 4. The OCR settings are the server's (`--settings`, what its scheduler runs with;
//!    started by hand, the configuration file and `--ocr`), the engines opened
//!    (`describe()`), and `hello` says what they run.
//! 5. It serves until told to leave, or until its input ends, then exits 0.
//!
//! A worker that cannot start says `failed` instead of `hello` and exits 1.

use super::Ctx;
use crate::cli::OcrWorkerArgs;
use crate::local_ocr::WorkerSettings;
use crate::local_ocr::state::{LoadedPack, WorkerReport};
use crate::out::{CmdResult, Fail};
use bunko_processor::worker::wire::{self, FromWorker};
use bunko_processor::worker::{ChildOptions, serve_child};
use bunko_processor::{BenchConfig, MachineInfo, PagePipeline};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub fn run(ctx: &Ctx, args: OcrWorkerArgs) -> CmdResult {
    let started = Instant::now();
    let frames = protocol_output().map_err(|e| Fail::msg(format!("no frame output: {e}")))?;
    crate::logging::init_worker(ctx.verbose);
    // Started as `/proc/self/exe`, it would show as `exe` in ps and top.
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"bunko-ocr".as_ptr());
    }
    if let Some(parent) = args.parent {
        watch_parent(parent);
        // What the server does is no other load on this host (`stats.other_cpu`).
        bunko_processor::hostload::count_as_own(parent);
    }
    tracing::info!(
        "OCR worker {} (pid {}) for {}",
        bunko_core::VERSION,
        std::process::id(),
        args.results.display()
    );
    let settings = worker_settings(&args);
    // A processor's: it fetches its volumes and uploads what it read itself.
    let remote = settings
        .as_ref()
        .ok()
        .and_then(|s| s.as_ref())
        .and_then(|s| {
            let p = s.processor.as_ref()?;
            Some((
                s.jobs,
                bunko_processor::remote::remote_options(
                    s.storage.clone(),
                    p.archive_memory_mb,
                    s.jobs,
                ),
            ))
        });
    let opened = settings.and_then(|s| open(ctx, &args, s, started));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("ocr-worker")
        .build()?;
    let served = runtime.block_on(async move {
        let mut output = tokio::fs::File::from_std(frames);
        let (pipeline, machine, report) = match opened {
            Ok(o) => o,
            Err(error) => {
                tracing::error!("this OCR worker cannot start: {error}");
                let _ = wire::write_frame(&mut output, &FromWorker::Failed { error }).await;
                return Err(Fail::Exit(1));
            }
        };
        let mut bench = BenchConfig::default();
        let remote = remote.map(|(sessions, remote)| {
            bench.jobs = sessions.max(1) as usize;
            remote
        });
        let options = ChildOptions {
            results_dir: args.results,
            machine,
            report,
            bench,
            remote,
        };
        serve_child(pipeline, options, tokio::io::stdin(), output).await;
        Ok(())
    });
    // The standard input reader may still block in a thread of its own.
    runtime.shutdown_timeout(Duration::from_secs(1));
    if served.is_ok() {
        tracing::info!("OCR worker: done");
    }
    served
}

type Opened = (Arc<dyn PagePipeline>, MachineInfo, serde_json::Value);

/// The pipeline the worker serves, what it runs and its report.
fn open(
    ctx: &Ctx,
    args: &OcrWorkerArgs,
    settings: Option<WorkerSettings>,
    started: Instant,
) -> Result<Opened, String> {
    let processor = settings.as_ref().is_some_and(|s| s.processor.is_some());
    let config = worker_config(ctx, args, settings)?;
    #[cfg(feature = "testing")]
    if let Some(json) = &args.fake {
        let pipeline: Arc<dyn PagePipeline> = Arc::new(fake::pipeline(json)?);
        let machine = pipeline.describe();
        let report = fake::report(&config, started);
        return Ok((pipeline, machine, to_value(&report)));
    }
    if processor {
        // Nobody reads a processor's report: its library has the catalog.
        let engines =
            crate::cmd::processor::engine_config(&config.storage.base_path, config.ocr.concurrency);
        let pipeline = Arc::new(bunko_engines::EnginePipeline::new(engines));
        let machine = pipeline.describe();
        return Ok((pipeline, machine, serde_json::Value::Null));
    }
    let engines = crate::local_ocr::engine_config(&config);
    let pipeline = Arc::new(bunko_engines::EnginePipeline::new(engines));
    let machine = pipeline.describe();
    let report = worker_report(&config, &pipeline, started);
    Ok((pipeline, machine, to_value(&report)))
}

/// What the server passed (`--settings`).
fn worker_settings(args: &OcrWorkerArgs) -> Result<Option<WorkerSettings>, String> {
    let Some(json) = &args.settings else {
        return Ok(None);
    };
    serde_json::from_str(json)
        .map(Some)
        .map_err(|e| format!("--settings is not valid: {e}"))
}

/// The configuration the worker runs with: the server's settings, else (started by hand)
/// the configuration file with `--ocr`.
fn worker_config(
    ctx: &Ctx,
    args: &OcrWorkerArgs,
    settings: Option<WorkerSettings>,
) -> Result<bunko_core::Config, String> {
    if let Some(settings) = settings {
        return Ok(settings.config());
    }
    let mut config = crate::cfgfile::load_effective_quiet(&ctx.config_path)
        .map_err(|e| format!("could not read {}: {e}", ctx.config_path.display()))?;
    if let Some(b) = &args.ocr {
        config.ocr.backend = b.clone();
    }
    Ok(config)
}

fn to_value(report: &WorkerReport) -> serde_json::Value {
    serde_json::to_value(report).unwrap_or_default()
}

/// What the admin overview shows of this machine's OCR that only an open backend knows,
/// as of this start: the packs open now (and those installed), what the recognizers run
/// on, the Vulkan runtimes. The server plans the models itself from that.
fn worker_report(
    config: &bunko_core::Config,
    pipeline: &bunko_engines::EnginePipeline,
    started: Instant,
) -> WorkerReport {
    let target = crate::ocr_target::OcrTarget {
        role: crate::ocr_target::Role::Library,
        storage: config.storage.base_path.clone(),
        processor_config: None,
        library: Some(config.clone()),
        reason: String::new(),
    };
    WorkerReport {
        torch_pack: bunko_engines::torch::backend_if_open().map(|b| LoadedPack {
            dir: b.pack.dir.clone(),
            variant: b.pack.manifest.variant.clone(),
            bunko_version: b.pack.manifest.bunko_version.clone(),
        }),
        vulkan_pack: bunko_engines::vulkan::backend_if_open().map(|b| b.pack.dir.clone()),
        vulkan: serde_json::to_value(pipeline.vulkan_report()).unwrap_or_default(),
        packages: Some(crate::cmd::models::ReportedPackages::of(pipeline)),
        backend: target.backend_preference(),
        installed: crate::local_ocr::state::installed_packs(&target.backends_dirs()),
        gpu_providers: bunko_ocr::runtime::ep_compiled().len() > 1,
        load_seconds: started.elapsed().as_secs_f64(),
    }
}

/// Exit at once when `parent` is no longer this process's parent (it died; the
/// worker was handed to another). Linux also has the kernel's `PR_SET_PDEATHSIG`, set
/// by the server; Windows the server's job object.
fn watch_parent(parent: u32) {
    #[cfg(unix)]
    {
        let gone = move || {
            // SAFETY: getppid cannot fail and touches no memory.
            (unsafe { libc::getppid() }) as u32 != parent
        };
        if gone() {
            // SAFETY: _exit ends the process at once (no handler of this process runs:
            // nothing here may wait for the server that is gone).
            unsafe { libc::_exit(1) };
        }
        let _ = std::thread::Builder::new()
            .name("parent-watch".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    if gone() {
                        tracing::warn!("this OCR worker's server is gone: exiting");
                        // SAFETY: as above.
                        unsafe { libc::_exit(1) };
                    }
                }
            });
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, TerminateProcess,
            WaitForSingleObject,
        };
        // SAFETY: a handle opened here and waited on by the thread that owns it until the
        // process ends; terminating this process is what it is for.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
        if handle.is_null() {
            // Already gone (or not ours to watch): the job object stays the guard.
            tracing::warn!("cannot watch this OCR worker's server (pid {parent})");
            return;
        }
        let handle = handle as usize;
        let _ = std::thread::Builder::new()
            .name("parent-watch".into())
            .spawn(move || unsafe {
                WaitForSingleObject(handle as _, INFINITE);
                tracing::warn!("this OCR worker's server is gone: exiting");
                TerminateProcess(GetCurrentProcess(), 1);
            });
    }
}

/// A file for the frames, and standard output pointed at standard error.
#[cfg(unix)]
fn protocol_output() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    // SAFETY: fcntl/dup2 on this process's own standard descriptors; the duplicate is
    // owned by the File returned and by nothing else.
    unsafe {
        let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::dup2(2, 1) < 0 {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(std::fs::File::from_raw_fd(fd))
    }
}

/// A handle for the frames, and standard output pointed at standard error: the
/// process's standard output handle (what a DLL with a C runtime of its own takes when
/// it loads) and the shared C runtime's descriptor 1 (what `printf` and `std::cout`
/// write through in this executable and in every DLL built against the shared UCRT,
/// libtorch and the MSVC C++ runtime among them: that runtime set it up from the
/// original handle when the process started, so moving the handle alone leaves it on
/// a handle that is closed here, or reused).
#[cfg(windows)]
fn protocol_output() -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the standard handles and the C runtime's descriptors are this process's
    // own, and nothing else runs yet. The duplicate (not inheritable, so nothing the
    // worker starts holds the pipe open) is owned by the File returned. The original is
    // closed once: by `_dup2`, when the runtime's descriptor 1 held it, else here.
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        if out.is_null() || out == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::other("no standard output"));
        }
        let mut dup = std::ptr::null_mut();
        let me = GetCurrentProcess();
        if DuplicateHandle(me, out, me, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE)) == 0 {
            let e = std::io::Error::last_os_error();
            CloseHandle(dup);
            return Err(e);
        }
        // The handle the runtime's descriptor 1 holds (-1 or -2: none).
        let crt_out = libc::get_osfhandle(1) as HANDLE;
        // Descriptor 1 becomes a duplicate of descriptor 2 (closing what it held; a
        // console program's runtime also points the standard output handle at it).
        if libc::dup2(2, 1) != 0 {
            let e = std::io::Error::last_os_error();
            CloseHandle(dup);
            return Err(std::io::Error::other(format!(
                "the C runtime's standard output could not be pointed at standard error ({e})"
            )));
        }
        if crt_out != out {
            CloseHandle(out);
        }
        Ok(std::fs::File::from_raw_handle(dup as _))
    }
}

#[cfg(feature = "testing")]
mod fake {
    //! `--fake`: `bunko-processor`'s FakePipeline, as `processor-fake` runs it.

    use crate::local_ocr::state::{LoadedPack, WorkerReport};
    use bunko_processor::{FakeConfig, FakePipeline};
    use std::path::PathBuf;
    use std::time::Duration;

    #[derive(serde::Deserialize, Default)]
    #[serde(default, deny_unknown_fields)]
    struct Fake {
        hold_file: Option<PathBuf>,
        page_delay_ms: u64,
        load_delay_ms: u64,
        /// Default: every engine this build knows.
        engines: Vec<String>,
        page_text: Option<String>,
        engine_revision: Option<u32>,
    }

    /// A report as a worker with the backend open makes it: the first libtorch pack
    /// installed counts as open (the fake opens nothing), and the recognizers run on a
    /// made-up CPU.
    pub fn report(config: &bunko_core::Config, started: std::time::Instant) -> WorkerReport {
        use crate::cmd::models::{NeedFacts, ReportedNeed, ReportedPackages};
        let target = crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Library,
            storage: config.storage.base_path.clone(),
            processor_config: None,
            library: Some(config.clone()),
            reason: String::new(),
        };
        let dirs = target.backends_dirs();
        let torch_pack = dirs
            .iter()
            .flat_map(|d| bunko_update::backend::installed(d))
            .find(|(_, m)| m.variant != "vulkan")
            .map(|(dir, m)| LoadedPack {
                dir,
                variant: m.variant,
                bunko_version: m.bunko_version,
            });
        let mut needs = Vec::new();
        for engine in [bunko_engines::models::HAYAI, bunko_engines::models::PADDLE] {
            for mode in bunko_core::engines::PRECISION_MODES {
                needs.push(ReportedNeed {
                    engine: engine.to_string(),
                    mode: mode.to_string(),
                    need: Ok(NeedFacts {
                        device: "cpu".into(),
                        label: "Fake CPU".into(),
                        precision: "fp32".into(),
                        targets: Vec::new(),
                        fallback: None,
                        vulkan_runtimes: None,
                    }),
                });
            }
        }
        WorkerReport {
            torch_pack,
            vulkan_pack: None,
            vulkan: serde_json::Value::Null,
            packages: Some(ReportedPackages {
                backend_error: None,
                needs,
            }),
            backend: target.backend_preference(),
            installed: crate::local_ocr::state::installed_packs(&dirs),
            gpu_providers: false,
            load_seconds: started.elapsed().as_secs_f64(),
        }
    }

    pub fn pipeline(json: &str) -> Result<FakePipeline, String> {
        let fake: Fake =
            serde_json::from_str(json).map_err(|e| format!("--fake is not valid: {e}"))?;
        let engines = if fake.engines.is_empty() {
            bunko_core::engines::ENGINES
                .iter()
                .map(|e| e.id.to_string())
                .collect()
        } else {
            fake.engines
        };
        Ok(FakePipeline::new(FakeConfig {
            load_delay: Duration::from_millis(fake.load_delay_ms),
            page_delay: Duration::from_millis(fake.page_delay_ms),
            engines,
            hold_file: fake.hold_file,
            engine_revision: fake.engine_revision,
            page_text: fake.page_text,
            ..FakeConfig::default()
        }))
    }
}
