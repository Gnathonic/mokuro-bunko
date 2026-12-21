//! `serve`: validate, set up logging and the runtime, assemble the server and run it.
//!
//! The CLI has already loaded the config (file + `MOKURO_*` env) and applied the
//! explicitly passed flags; `config_path` is where the admin API saves.

use crate::cli::ServeArgs;
use bunko_core::Config;
use bunko_server::app::{self, ServeOptions, Services};
use std::path::PathBuf;
use std::time::Duration;
use tracing::{info, warn};

pub fn run(mut args: ServeArgs, config: Config, config_path: PathBuf) -> anyhow::Result<()> {
    if let Err(msg) = app::validate_startup(&config) {
        // Logging is not up yet: the config's warnings would otherwise go unsaid.
        for w in &config.warnings {
            eprintln!("Warning: {w}");
        }
        println!("Startup validation failed: {msg}");
        std::process::exit(2);
    }
    crate::logging::init_server(&config.storage.base_path, args.verbose);
    for w in &config.warnings {
        warn!("{w}");
    }
    // `serve --ocr webgpu`: the runtime is gone, read as the config file's would be.
    if let Some(b) = args.ocr.take() {
        let (b, gone) = bunko_core::config::backend_without_webgpu(&b);
        if gone {
            warn!("{}", bunko_core::config::WEBGPU_GONE);
        }
        args.ocr = Some(b);
    }
    let threads = match config.server.threads {
        0 => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .min(4),
        n => n as usize,
    };
    // Before the runtimes start their threads (crate::memory).
    crate::memory::configure_server();
    let runtime = StopsInTime::new(crate::memory::request_runtime(threads)?);
    // Background work (metadata passes, cache refreshes, thumbnails, OCR control, update
    // checks) runs on a runtime of its own, so no burst of it can make a request wait
    // (bunko_server::rt).
    let background = StopsInTime::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(32)
            .thread_name("bunko-bg")
            .enable_all()
            .build()?,
    );
    bunko_server::rt::set_background(background.handle().clone());
    background.spawn(crate::memory::purge_periodically());
    // Before anything loads an OCR backend pack (the update probe below, OCR): delete
    // what a removal left, and honour an older 0.8's removal put off to this start
    // (crate::pack_removal).
    #[cfg(feature = "ocr")]
    {
        let mut library = config.clone();
        if let Some(b) = &args.ocr {
            library.ocr.backend = b.clone();
        }
        let local_on = library.processes_locally(true);
        let target = crate::ocr_target::OcrTarget {
            role: crate::ocr_target::Role::Library,
            storage: config.storage.base_path.clone(),
            processor_config: None,
            library: Some(library),
            reason: String::new(),
        };
        crate::pack_removal::at_start(&target.backends_dir(), local_on);
    }
    let flavor = crate::update_flavor();
    // An automatic update the previous run made: check the new release's OCR backend
    // (a rollback restarts into the previous release and does not return).
    let who = crate::autoupdate::Who::Library {
        cli_config: Some(config_path.clone()),
    };
    let started =
        crate::autoupdate::after_restart(&config.storage.base_path, config.update.auto, || {
            if cfg!(feature = "ocr") {
                crate::autoupdate::probe_child(&who)
            } else {
                Ok(())
            }
        });
    if started.proven {
        crate::autoupdate::prune_models(&config.storage.base_path);
    }
    if config.update.auto && bunko_update::InstallKind::detect().can_apply() {
        info!(
            "Automatic updates are on (update.auto): a newer release on the {} channel installs itself when nothing is running",
            bunko_update::resolve_channel(&config.update.channel, bunko_core::VERSION)
        );
    }
    // This server's OCR worker, as the admin overview, the removal and an update's
    // switch see it.
    #[cfg(feature = "ocr")]
    let worker = std::sync::Arc::new(crate::local_ocr::state::WorkerState::new());
    let release_installer = crate::autoupdate::Installer::new(
        &config.update.manifest_url,
        &config.update.channel,
        &config.update.public_key,
        who,
        &config.storage.base_path,
    );
    #[cfg(feature = "ocr")]
    release_installer.wait_for_worker(worker.clone());
    let installer: std::sync::Arc<dyn bunko_update::auto::ReleaseInstaller> =
        std::sync::Arc::new(release_installer);
    runtime
        .block_on(async move {
            info!("mokuro-bunko {} ({flavor})", bunko_core::VERSION);
            info!("Storage path: {}", config.storage.base_path.display());
            info!(
                "Server log: {}",
                config
                    .storage
                    .base_path
                    .join("logs")
                    .join(crate::logging::SERVER_LOG_NAME)
                    .display()
            );
            // The local control API (GUI.md §2): the tray and the desktop app pages.
            let ocr_here = config.processes_locally(cfg!(feature = "ocr"));
            let control = bunko_control::enabled_from_env().then(|| {
                bunko_control::Control::new(crate::control::config(
                    bunko_control::Role::Server,
                    crate::control::hostname(),
                    &config.storage.base_path,
                    ocr_here,
                ))
            });
            // The OCR backend installs in the background when it is missing: serving
            // never waits for it (crate::ocr_install).
            #[cfg(feature = "ocr")]
            let ocr_installer = {
                let i = crate::ocr_install::Installer::new(crate::ocr_install::Who::Library {
                    config_path: config_path.clone(),
                    backend: args.ocr.clone(),
                });
                if let Some(c) = &control {
                    i.attach_control(c);
                }
                i
            };
            let machine = std::sync::Arc::new(crate::server_machine::ServerMachine::new(
                config_path.clone(),
                config.storage.base_path.clone(),
                args.ocr.clone(),
                #[cfg(feature = "ocr")]
                Some(ocr_installer.clone()),
                #[cfg(feature = "ocr")]
                worker.clone(),
            ));
            let opts = ServeOptions {
                verbose: args.verbose,
                flavor,
                #[cfg(feature = "ocr")]
                local: crate::local_ocr::factory(
                    &config,
                    control.clone(),
                    Some(ocr_installer.clone()),
                    crate::local_ocr::WorkerSetup {
                        config_path: config_path.clone(),
                        cli_backend: args.ocr.clone(),
                        verbose: args.verbose,
                        state: worker,
                    },
                ),
                #[cfg(not(feature = "ocr"))]
                local: crate::local_ocr::factory(&config, control.clone()),
                machine: Some(machine),
                bcrypt_cost: None,
                library_policy: None,
            };
            #[cfg_attr(not(feature = "ocr"), allow(unused_mut))]
            let mut control_setup = control
                .as_ref()
                .map(|_| ControlSetup::of(&config, ocr_here));
            #[cfg(feature = "ocr")]
            if let Some(s) = control_setup.as_mut() {
                s.installer = Some(ocr_installer.clone());
            }
            let services = Services::new(config, Some(config_path.clone()), &opts)?;
            // The setup code while there still is no admin.
            app::announce_setup(&services);
            // The OCR backend installs by itself once set up: before that, the setup's
            // "OCR on this machine" decides (its finish starts the install).
            #[cfg(feature = "ocr")]
            match services.setup.needs_setup(&services.db) {
                Ok(false) => {
                    ocr_installer.start_if_needed();
                }
                Ok(true) => info!("OCR backend: the first-run setup decides whether to install it"),
                Err(e) => warn!("OCR backend: could not tell whether setup is done: {e}"),
            }
            services.updates.set_view(started.view, started.problems);
            if let Some(c) = &control {
                let c = c.clone();
                services
                    .updates
                    .set_reporter(std::sync::Arc::new(move |view, problems| {
                        c.set_update(view);
                        c.set_update_problems(problems);
                    }));
            }
            let routers = app::assemble_all(&services, &opts);
            let control_server = match (&control, control_setup) {
                (Some(c), Some(setup)) => {
                    setup
                        .start(c, &services, config_path, routers.app)
                        .await
                }
                _ => None,
            };
            if services.core.app_interface() && control_server.is_none() {
                tracing::error!(
                    "This Bunko's setup and admin pages are the desktop app's (admin.in_app), but its control channel did not start, so they cannot be opened. Start it without MOKURO_CONTROL=off, or remove `in_app: true` from the admin section of {} to serve them on the network port.",
                    config_path_shown(&services)
                );
            }
            println!("Press Ctrl+C to stop");
            let served = app::serve_router_with(&services, routers.main, Some(installer)).await;
            let restarting = services
                .restart_requested
                .load(std::sync::atomic::Ordering::SeqCst);
            if let Some(server) = control_server {
                // A restart keeps the control listener's address and token: a page the
                // desktop app has open stays signed in.
                if restarting {
                    server.shutdown_for_restart().await;
                } else {
                    server.shutdown().await;
                }
            }
            served?;
            Ok::<_, anyhow::Error>(
                services
                    .restart_requested
                    .load(std::sync::atomic::Ordering::SeqCst),
            )
        })
        .and_then(|restart| {
            if restart {
                info!("Restarting into the updated binary");
                bunko_update::restart()?;
            }
            Ok(())
        })
}

/// The config file this server saves to, for a message.
fn config_path_shown(services: &Services) -> String {
    services
        .core
        .config_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "config.yaml".into())
}

/// A runtime shut down when `run` returns, within [`STOP_WAIT`]: a job stuck in a
/// blocking call (a library on a network mount that hangs) must not hold up the exit
/// (dropping a runtime waits for them all).
struct StopsInTime {
    rt: Option<tokio::runtime::Runtime>,
    wait: Duration,
}

/// How long the exit waits for the blocking work of each runtime.
const STOP_WAIT: Duration = Duration::from_secs(5);

impl StopsInTime {
    fn new(rt: tokio::runtime::Runtime) -> Self {
        Self {
            rt: Some(rt),
            wait: STOP_WAIT,
        }
    }
}

impl std::ops::Deref for StopsInTime {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &Self::Target {
        self.rt.as_ref().expect("taken only by the drop")
    }
}

impl Drop for StopsInTime {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(self.wait);
        }
    }
}

/// What the server's control API needs from the config before `Services` takes it.
struct ControlSetup {
    storage: PathBuf,
    library_url: String,
    #[cfg(feature = "ocr")]
    target: Option<crate::ocr_target::OcrTarget>,
    #[cfg(feature = "ocr")]
    installer: Option<crate::ocr_install::Installer>,
}

impl ControlSetup {
    fn of(config: &Config, ocr_here: bool) -> ControlSetup {
        #[cfg(not(feature = "ocr"))]
        let _ = ocr_here;
        ControlSetup {
            storage: config.storage.base_path.clone(),
            library_url: crate::control::library_url(config),
            // The backend pack only matters when this server reads OCR itself.
            #[cfg(feature = "ocr")]
            // With the configuration: its `ocr.backend` decides which pack fits.
            target: ocr_here.then(|| crate::ocr_target::OcrTarget {
                role: crate::ocr_target::Role::Library,
                storage: config.storage.base_path.clone(),
                processor_config: None,
                library: Some(config.clone()),
                reason: String::new(),
            }),
            #[cfg(feature = "ocr")]
            installer: None,
        }
    }

    /// Keep the control current (stop, queue, problems, load) and start its listener,
    /// with the desktop app's pages of this server (`app_pages`).
    async fn start(
        self,
        control: &bunko_control::Control,
        services: &Services,
        config_path: PathBuf,
        app_pages: axum::Router,
    ) -> Option<bunko_control::ControlServer> {
        let stop = services.stop.clone();
        let storage_control = services.storage_control.clone();
        control.set_stop(stop.clone());
        // The tray's Quit (not a restart for an update) hands a cloud library over.
        control.set_release_on_quit(services.release_on_quit.clone());
        if !services.core.app_interface() {
            control.set_library_url(&self.library_url);
        }
        crate::control::watch_queue(
            control.clone(),
            self.library_url.clone(),
            services.core.clone(),
            services.ocr.clone(),
            services.storage_control.clone(),
            {
                let (flag, db) = (services.setup.clone(), services.db.clone());
                std::sync::Arc::new(move || flag.needs_setup(&db).unwrap_or(false))
            },
            stop.clone(),
        );
        #[cfg(feature = "ocr")]
        if let Some(target) = &self.target {
            control.set_backend_pack(crate::control::pack_name(&target.backends_dirs()));
            control.set_load_probe(crate::server_machine::load_probe());
        }
        let storage = self.storage;
        #[cfg(feature = "ocr")]
        let target = self.target;
        #[cfg(feature = "ocr")]
        let installer = self.installer;
        #[cfg(feature = "ocr")]
        let again = installer
            .as_ref()
            .map(bunko_server::ocr::BackgroundInstall::finished);
        #[cfg(not(feature = "ocr"))]
        let again = None;
        crate::control::watch_problems(control.clone(), stop, again, move || {
            #[allow(unused_mut)]
            let mut problems = Vec::new();
            #[cfg(feature = "ocr")]
            if let Some(t) = &target
                && !crate::ocr_install::speaks_for_backend(installer.as_ref())
            {
                problems.extend(crate::cmd::doctor::backend_problem(t));
            }
            problems.extend(crate::cmd::doctor::control_problems(&storage, true));
            problems
        });
        crate::control::start(
            control,
            config_path,
            None,
            Some(storage_control),
            Some(app_pages),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job that never comes back (a library on a mount that hangs) does not hold up
    /// the exit of either runtime.
    #[test]
    fn a_stuck_job_does_not_hold_up_the_exit() {
        let (done, left) = std::sync::mpsc::channel();
        let (_open, door) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let mut rt = StopsInTime::new(crate::memory::request_runtime(1).unwrap());
            rt.wait = Duration::from_millis(100);
            let (started, running) = std::sync::mpsc::channel();
            rt.block_on(async {
                drop(bunko_core::mem::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = door.recv();
                }));
            });
            running.recv().unwrap();
            drop(rt);
            done.send(()).unwrap();
        });
        assert!(
            left.recv_timeout(Duration::from_secs(20)).is_ok(),
            "the exit waits for the stuck job"
        );
    }
}
