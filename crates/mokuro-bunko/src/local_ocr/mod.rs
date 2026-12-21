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
//! (`directml`/`coreml` are the deferred ONNX Runtime providers; `webgpu`, removed in
//! 0.8.0-beta.3, is read as `vulkan`), `auto` takes
//! the first GPU the installed pack can drive. `skip` turns local processing off (the
//! server never starts the processor then). Each worker runs with the OCR settings the
//! server's scheduler runs with at its spawn ([`WorkerSettings`] on its command line:
//! the backend, `serve --ocr` winning, `ocr.concurrency`), never
//! the configuration file's, so a backend chosen since is the one used and its jobs
//! are the scheduler's lanes.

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
/// `ocr.backend` and `ocr.concurrency`, from [`WorkerSettings`]).
#[cfg(feature = "ocr")]
pub fn engine_config(config: &bunko_core::Config) -> bunko_engines::EngineConfig {
    bunko_engines::EngineConfig {
        jobs: config.ocr.concurrency.max(1) as usize,
        generator: format!("mokuro-bunko {}", bunko_core::VERSION),
        fallback_backends: crate::ocr_target::shipped_backends().into_iter().collect(),
        ..bunko_engines::EngineConfig::new(
            config.storage.layout().models(),
            bunko_engines::Backend::parse(config.ocr.effective_backend()),
        )
    }
}

/// The OCR settings a worker runs with, as the server's scheduler has them when it
/// spawns the worker (`ocr-worker --settings <JSON>`). Nothing secret: it goes on the
/// command line.
#[cfg(feature = "ocr")]
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerSettings {
    /// The storage base path (the models and the backend packs are under it).
    pub storage: std::path::PathBuf,
    /// The device preference (`ocr.backend`; `serve --ocr` when it was given). Empty: a
    /// processor's.
    pub backend: String,
    /// The engines' jobs: `ocr.concurrency`, the scheduler's lanes here.
    pub jobs: u32,
}

#[cfg(feature = "ocr")]
impl WorkerSettings {
    /// What the server's `config` (and `serve --ocr`) say.
    pub fn of(config: &bunko_core::Config, cli_backend: Option<&str>) -> WorkerSettings {
        WorkerSettings {
            storage: config.storage.base_path.clone(),
            backend: cli_backend
                .unwrap_or(config.ocr.effective_backend())
                .to_string(),
            jobs: config.ocr.concurrency.max(1),
        }
    }

    /// The device preference the worker goes by, where a `processor`'s is that.
    pub fn backend(&self, processor: impl FnOnce() -> String) -> String {
        match self.backend.trim() {
            "" => processor(),
            _ => self.backend.clone(),
        }
    }

    /// A configuration holding these settings (the rest defaults), for the worker.
    pub fn config(&self) -> bunko_core::Config {
        let mut config = bunko_core::Config::default();
        config.storage.base_path = self.storage.clone();
        config.ocr.backend = self.backend(|| {
            use crate::ocr_target::{Role, preference};
            preference(Role::Processor, std::path::Path::new(""))
        });
        config.ocr.concurrency = self.jobs.max(1);
        config
    }
}

/// Wait (at most `wait`) until no worker of an earlier start of this server's OCR runs.
/// The host that killed one lets go of it after a short wait if it has not exited (stuck
/// in a GPU driver's teardown) and keeps its own next worker back until it has; a
/// restart (another backend, an install's end, a worker that offers other engines, OCR
/// turned off and on) starts a new host, which keeps that rule only through this. Err:
/// one still runs after `wait` (the start fails, and is tried again later), or the start
/// was called off.
#[cfg(feature = "ocr")]
async fn earlier_workers_gone(
    state: &state::WorkerState,
    wait: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    tokio::select! {
        gone = state.wait_gone(wait) => {
            if gone {
                return Ok(());
            }
            let pid = state.running().map(|p| format!(" (pid {p})")).unwrap_or_default();
            Err(format!(
                "the last one{pid} has not exited {} s after this server's OCR let it go: none starts beside it",
                wait.as_secs()
            ))
        }
        _ = cancel.cancelled() => Err("cancelled".to_string()),
    }
}

/// How the server starts its OCR worker.
#[cfg(feature = "ocr")]
pub struct WorkerSetup {
    /// The config file a worker started before any settings were given reads (`-c`).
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
    Some(Arc::new(full::Factory::new(control, installer, worker)))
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

    use super::spawn::{ProcessSpawner, WorkerCommand};
    use super::{WorkerSettings, WorkerSetup};

    pub struct Factory {
        control: Option<bunko_control::Control>,
        installer: Option<super::Installer>,
        worker: WorkerSetup,
        /// What the scheduler runs with ([`LocalProcessorFactory::configure`]); each
        /// spawn takes it as it is then.
        settings: Arc<Mutex<Option<WorkerSettings>>>,
    }

    impl Factory {
        pub fn new(
            control: Option<bunko_control::Control>,
            installer: Option<super::Installer>,
            worker: WorkerSetup,
        ) -> Factory {
            Factory {
                control,
                installer,
                worker,
                settings: Arc::default(),
            }
        }
    }

    impl LocalProcessorFactory for Factory {
        /// The classes this binary was built to run: the permissive one, and those of
        /// the `gpl-models` and `nc-models` features it has.
        fn license_classes(&self) -> Vec<bunko_core::engines::LicenseClass> {
            crate::license_classes()
        }

        fn installer(&self) -> Option<Arc<dyn bunko_server::ocr::BackgroundInstall>> {
            self.installer
                .clone()
                .map(|i| Arc::new(i) as Arc<dyn bunko_server::ocr::BackgroundInstall>)
        }

        fn configure(&self, config: &bunko_core::Config) {
            *self.settings.lock() = Some(WorkerSettings::of(
                config,
                self.worker.cli_backend.as_deref(),
            ));
        }

        fn start(&self, results_dir: &Path, cancel: CancellationToken) -> LocalStart {
            let args = Args {
                verbose: self.worker.verbose,
                config_path: self.worker.config_path.clone(),
                cli_backend: self.worker.cli_backend.clone(),
                results_dir: results_dir.to_path_buf(),
                settings: self.settings.clone(),
            };
            let spawner = Arc::new(Gated {
                args,
                state: self.worker.state.clone(),
            });
            let options = self.host_options(results_dir);
            let state = self.worker.state.clone();
            // In a task of its own: called off, it kills a worker still starting even
            // once the server has stopped waiting for this future. Its first worker
            // never starts beside one an earlier start left exiting.
            let started = tokio::spawn(async move {
                super::earlier_workers_gone(&state, worker::host::EXIT_WAIT, &cancel).await?;
                worker::start(spawner, options, cancel).await
            });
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

    /// What a worker's command line is made of.
    struct Args {
        verbose: bool,
        config_path: std::path::PathBuf,
        cli_backend: Option<String>,
        results_dir: std::path::PathBuf,
        settings: Arc<Mutex<Option<WorkerSettings>>>,
    }

    impl Args {
        /// `[-v] ocr-worker --results <dir> --parent <pid> --settings <JSON>`, the
        /// settings as they are now; before any were given (never, once the server's
        /// OCR runs), `-c <config> … [--ocr B]`, the worker reading the file.
        fn build(&self) -> Vec<OsString> {
            let mut args: Vec<OsString> = Vec::new();
            if self.verbose {
                args.push("-v".into());
            }
            let settings = self.settings.lock().clone();
            if settings.is_none() {
                args.push("-c".into());
                args.push(self.config_path.clone().into());
            }
            args.push("ocr-worker".into());
            args.push("--results".into());
            args.push(self.results_dir.clone().into());
            args.push("--parent".into());
            args.push(std::process::id().to_string().into());
            match settings {
                Some(s) => {
                    args.push("--settings".into());
                    args.push(serde_json::to_string(&s).unwrap_or_default().into());
                }
                None => {
                    if let Some(b) = &self.cli_backend {
                        args.push("--ocr".into());
                        args.push(b.into());
                    }
                }
            }
            // Testing build: the worker runs the fake pipeline (no models, no GPU).
            #[cfg(feature = "testing")]
            if let Some(fake) = std::env::var_os("MOKURO_TEST_OCR_WORKER") {
                args.push("--fake".into());
                args.push(fake);
            }
            args
        }
    }

    impl Factory {
        /// The command line a worker spawned now gets.
        #[cfg(test)]
        pub(super) fn args(&self, results_dir: &Path) -> Vec<OsString> {
            Args {
                verbose: self.worker.verbose,
                config_path: self.worker.config_path.clone(),
                cli_backend: self.worker.cli_backend.clone(),
                results_dir: results_dir.to_path_buf(),
                settings: self.settings.clone(),
            }
            .build()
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
            options.on_exit = Some(Arc::new(move |end| state.ended(end)));
            options
        }
    }

    /// A spawner whose workers get the settings as they are at their spawn, and wait
    /// while a switch of the OCR backend (an update, a removal) holds
    /// [`super::state::WorkerState::lock_out_when_gone`]: none starts between "no worker
    /// runs" and the switch.
    struct Gated {
        args: Args,
        state: Arc<super::state::WorkerState>,
    }

    impl Spawn for Gated {
        fn spawn(&self) -> BoxFuture<'static, std::io::Result<Spawned>> {
            let permit = self.state.clone();
            let spawn = ProcessSpawner::new(
                WorkerCommand::this_exe(self.args.build()),
                self.state.clone(),
            )
            .spawn();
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

#[cfg(all(test, feature = "ocr"))]
mod tests {
    use super::*;
    use bunko_server::ocr::LocalProcessorFactory;

    /// The worker runs with the OCR settings the server's scheduler runs with (the
    /// configuration it last applied, `serve --ocr` winning for the backend), passed on
    /// its command line: it reads no configuration file of its own.
    #[test]
    fn the_worker_is_started_with_the_servers_settings_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let factory = full::Factory::new(
            None,
            None,
            WorkerSetup {
                config_path: dir.path().join("config.yaml"),
                cli_backend: Some("cpu".into()),
                verbose: false,
                state: Arc::new(state::WorkerState::new()),
            },
        );
        let mut config = bunko_core::Config::default();
        config.storage.base_path = dir.path().join("storage");
        config.ocr.backend = "auto".into();
        config.ocr.concurrency = 3;
        factory.configure(&config);
        let args = factory.args(&dir.path().join("storage/.processing"));
        let text: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!text.iter().any(|a| a == "-c"), "{text:?}");
        let at = text
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings");
        let settings: WorkerSettings = serde_json::from_str(&text[at + 1]).unwrap();
        assert_eq!(
            settings,
            WorkerSettings {
                storage: dir.path().join("storage"),
                backend: "cpu".into(),
                jobs: 3,
            }
        );
        // Settings written before 0.8.0-beta.3 (with `vulkan_backends`) still parse.
        let old: WorkerSettings = serde_json::from_str(
            r#"{"storage":"/s","backend":"auto","jobs":1,"vulkan_backends":["webgpu"]}"#,
        )
        .unwrap();
        assert_eq!(old.jobs, 1);
        let engines = engine_config(&settings.config());
        assert_eq!(engines.jobs, 3);
        assert_eq!(engines.models_dir, dir.path().join("storage/models"));
        // Applied again (a settings save), the next worker gets the new ones.
        config.ocr.concurrency = 2;
        factory.configure(&config);
        let args = factory.args(&dir.path().join("storage/.processing"));
        assert!(
            args.iter()
                .any(|a| a.to_string_lossy().contains("\"jobs\":2")),
            "{args:?}"
        );
    }

    /// A worker an earlier start's host killed and let go of before it exited keeps the
    /// next start's first worker back until it has (two never share the GPU), up to a
    /// bound that fails the start; a start called off meanwhile ends at once.
    #[tokio::test]
    async fn a_start_waits_for_a_worker_an_earlier_start_left_exiting() {
        use std::time::{Duration, Instant};
        let s = Arc::new(state::WorkerState::new());
        let cancel = tokio_util::sync::CancellationToken::new();
        let long = Duration::from_secs(10);
        earlier_workers_gone(&s, long, &cancel).await.unwrap();

        s.spawned(4242);
        let s2 = s.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            s2.exited(4242);
        });
        let t = Instant::now();
        earlier_workers_gone(&s, long, &cancel).await.unwrap();
        assert!(
            t.elapsed() >= Duration::from_millis(60),
            "{:?}",
            t.elapsed()
        );

        s.spawned(4343);
        let error = earlier_workers_gone(&s, Duration::from_millis(50), &cancel)
            .await
            .unwrap_err();
        assert!(error.contains("pid 4343"), "{error}");

        let off = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            off.cancel();
        });
        let t = Instant::now();
        let error = earlier_workers_gone(&s, long, &cancel).await.unwrap_err();
        assert_eq!(error, "cancelled");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    /// The factory's start spawns nothing while an earlier worker still runs: called
    /// off, it ends without a worker of its own ever having started.
    #[tokio::test]
    async fn the_factorys_start_spawns_no_worker_beside_an_exiting_one() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let worker = Arc::new(state::WorkerState::new());
        let factory = full::Factory::new(
            None,
            None,
            WorkerSetup {
                config_path: dir.path().join("config.yaml"),
                cli_backend: None,
                verbose: false,
                state: worker.clone(),
            },
        );
        worker.spawned(4242);
        let cancel = tokio_util::sync::CancellationToken::new();
        let start = factory.start(&dir.path().join(".processing"), cancel.clone());
        tokio::pin!(start);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut start)
                .await
                .is_err(),
            "the start waits"
        );
        assert!(worker.is_running(4242));
        assert_eq!(worker.running(), Some(4242), "no worker was spawned");
        cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .expect("a start called off ends");
        assert!(ended.is_err());
        assert_eq!(worker.running(), Some(4242), "no worker was spawned");
    }
}
