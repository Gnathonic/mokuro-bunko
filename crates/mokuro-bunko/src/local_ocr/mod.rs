//! Local OCR: this server's OCR runs in a worker process of its own (full build only).
//!
//! The server never loads an OCR backend, a model or a GPU runtime itself. Its local
//! processor is `bunko_processor::worker`'s host, which the scheduler sees as a local
//! processor that is always there; the OCR runs in `mokuro-bunko ocr-worker`
//! (`cmd::ocr_worker`), started when there is a volume or a benchmark to run and gone
//! a minute after the last one, its memory (GPU memory included) given back. The first
//! worker starts with the server's OCR, to say what this machine can run.
//!
//! `ocr.backend` picks the devices: `cpu` keeps everything on the CPU, `cuda` / `rocm`
//! limit the recognizer to the libtorch backend pack's NVIDIA / AMD GPUs
//! (`webgpu`/`directml`/`coreml` are the deferred ONNX Runtime providers), `auto` takes
//! the first GPU the installed pack can drive. `skip` turns local processing off (the
//! server never starts the processor then). The worker reads the configuration (and the
//! server's `--ocr`) each time it starts, so a backend chosen since is the one used.

#[cfg(feature = "ocr")]
pub mod spawn;
#[cfg(feature = "ocr")]
pub mod state;
#[cfg(feature = "ocr")]
mod worker_log;

use bunko_server::ocr::LocalProcessorFactory;
use std::sync::Arc;

/// The lite build has no local OCR: the server waits for remote processors.
#[cfg(not(feature = "ocr"))]
pub fn factory(
    _config: &bunko_core::Config,
    _control: Option<bunko_control::Control>,
) -> Option<Arc<dyn LocalProcessorFactory>> {
    None
}

/// The installer the full build's factory carries (none in the lite build).
#[cfg(feature = "ocr")]
pub type Installer = crate::ocr_install::Installer;

/// The engines' configuration for `config`: what the OCR worker runs with (its
/// `ocr.backend`, `ocr.concurrency` and `ocr.vulkan_backends` as of its start).
#[cfg(feature = "ocr")]
pub fn engine_config(config: &bunko_core::Config) -> bunko_engines::EngineConfig {
    bunko_engines::EngineConfig {
        models_dir: config.storage.layout().models(),
        backend: bunko_engines::Backend::parse(config.ocr.effective_backend()),
        jobs: config.ocr.concurrency.max(1) as usize,
        generator: format!("mokuro-bunko {}", bunko_core::VERSION),
        fallback_backends: crate::ocr_target::shipped_backends().into_iter().collect(),
        vulkan_backends: config.ocr.vulkan_backends.clone(),
    }
}

/// How the server starts its OCR worker.
#[cfg(feature = "ocr")]
pub struct WorkerSetup {
    /// The config file the worker reads (`-c`).
    pub config_path: std::path::PathBuf,
    /// `serve --ocr` (wins over `ocr.backend`).
    pub cli_backend: Option<String>,
    /// `-v`: the worker logs at debug too.
    pub verbose: bool,
    /// What the admin overview and the removal read of it.
    pub state: Arc<state::WorkerState>,
}

/// Full build: the worker host over `mokuro-bunko ocr-worker` processes. Under the
/// control API (`control`), the local OCR obeys its pause and reports into its status
/// (GUI.md §2, §3): the host taps the ops and events as the in-process hub did.
#[cfg(feature = "ocr")]
pub fn factory(
    _config: &bunko_core::Config,
    control: Option<bunko_control::Control>,
    installer: Option<Installer>,
    worker: WorkerSetup,
) -> Option<Arc<dyn LocalProcessorFactory>> {
    Some(Arc::new(full::Factory {
        control,
        installer,
        worker,
    }))
}

#[cfg(feature = "ocr")]
mod full {
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::Arc;

    use bunko_processor::HubControl;
    use bunko_processor::worker::wire::Hello;
    use bunko_processor::worker::{self, HostOptions, Spawn, Spawned};
    use bunko_proto::{Catalog, HostInfo};
    use bunko_server::ocr::{LocalChannels, LocalProcessorFactory, LocalStart};
    use futures_util::future::BoxFuture;
    use parking_lot::Mutex;
    use tokio_util::sync::CancellationToken;

    use super::WorkerSetup;
    use super::spawn::{ProcessSpawner, WorkerCommand};

    pub struct Factory {
        pub control: Option<bunko_control::Control>,
        pub installer: Option<super::Installer>,
        pub worker: WorkerSetup,
    }

    impl LocalProcessorFactory for Factory {
        fn installer(&self) -> Option<Arc<dyn bunko_server::ocr::BackgroundInstall>> {
            self.installer
                .clone()
                .map(|i| Arc::new(i) as Arc<dyn bunko_server::ocr::BackgroundInstall>)
        }

        fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart {
            let spawner = Arc::new(Gated {
                inner: ProcessSpawner::new(
                    WorkerCommand::this_exe(self.args(results_dir)),
                    self.worker.state.clone(),
                ),
                state: self.worker.state.clone(),
            });
            let options = self.host_options(results_dir);
            // In a task of its own: called off, it kills a worker still starting even
            // once the server has stopped waiting for this future.
            let started = tokio::spawn(worker::start(spawner, options, cancel));
            Box::pin(async move {
                let link = started
                    .await
                    .map_err(|e| format!("the OCR worker's host stopped: {e}"))??;
                // Dropping the op sender (local OCR off, the server stopping) retires the
                // host: its worker leaves (or is killed), then `finished` ends.
                Ok(LocalChannels {
                    ops: link.ops,
                    events: link.events,
                    catalog: link.hello.catalog,
                    host: link.hello.host,
                    finished: Some(link.finished),
                    changed: Some(link.changed),
                })
            })
        }
    }

    impl Factory {
        /// `[-v] -c <config> ocr-worker --results <dir> --parent <pid> [--ocr B]`.
        fn args(&self, results_dir: &Path) -> Vec<OsString> {
            let w = &self.worker;
            let mut args: Vec<OsString> = Vec::new();
            if w.verbose {
                args.push("-v".into());
            }
            args.push("-c".into());
            args.push(w.config_path.clone().into());
            args.push("ocr-worker".into());
            args.push("--results".into());
            args.push(results_dir.to_path_buf().into());
            args.push("--parent".into());
            args.push(std::process::id().to_string().into());
            if let Some(b) = &w.cli_backend {
                args.push("--ocr".into());
                args.push(b.into());
            }
            // Testing build: the worker runs the fake pipeline (no models, no GPU).
            #[cfg(feature = "testing")]
            if let Some(fake) = std::env::var_os("MOKURO_TEST_OCR_WORKER") {
                args.push("--fake".into());
                args.push(fake);
            }
            args
        }

        fn host_options(&self, results_dir: &Path) -> HostOptions {
            let mut options = HostOptions::new(results_dir.to_path_buf());
            let hub = HubControl::from_control(self.control.as_ref());
            options.pause = hub.pause;
            options.activity = hub.activity;
            #[cfg(feature = "testing")]
            if let Some(ms) = std::env::var("MOKURO_TEST_OCR_WORKER_IDLE_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                options.idle_exit = std::time::Duration::from_millis(ms);
            }
            let control = self.control.clone();
            let state = self.worker.state.clone();
            let said: Mutex<Option<(Catalog, HostInfo)>> = Mutex::new(None);
            options.on_hello = Some(Arc::new(move |hello: &Hello| {
                state.hello(hello.pid, &hello.report);
                if let Some(c) = &control {
                    c.set_devices(&hello.catalog.devices);
                }
                let machine = (hello.catalog.clone(), hello.host.clone());
                let mut said = said.lock();
                if said.as_ref() != Some(&machine) {
                    announce(hello);
                    *said = Some(machine);
                }
            }));
            let state = self.worker.state.clone();
            options.on_exit = Some(Arc::new(move |exit| state.ended(exit)));
            options
        }
    }

    /// A spawner whose workers wait while a switch of the OCR backend (an update, a
    /// removal) holds [`super::state::WorkerState::lock_out_when_gone`]: none starts
    /// between "no worker runs" and the switch.
    struct Gated {
        inner: ProcessSpawner,
        state: Arc<super::state::WorkerState>,
    }

    impl Spawn for Gated {
        fn spawn(&self) -> BoxFuture<'static, std::io::Result<Spawned>> {
            let permit = self.state.clone();
            let spawn = self.inner.spawn();
            Box::pin(async move {
                // Held until the process counts as running (the spawn says so before it
                // hands the pipes over).
                let _permit = permit.spawn_permit().await;
                spawn.await
            })
        }
    }

    /// What this machine runs, as the server said it when its OCR ran in process.
    fn announce(hello: &Hello) {
        tracing::info!(
            "Local OCR: {} on {} ({}); engines: {}",
            hello.host.runner_build,
            hello.host.cpu,
            hello.host.backend,
            if hello.catalog.engines.is_empty() {
                "none yet (models missing and downloads off)".to_string()
            } else {
                hello.catalog.engines.join(", ")
            }
        );
    }
}
