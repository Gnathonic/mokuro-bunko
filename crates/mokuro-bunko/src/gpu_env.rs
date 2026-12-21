//! The GPU runtimes' settings (`bunko_torch::abi::GPU_ENV_DEFAULTS`), put into the
//! environment at the start of a process that runs OCR. Only there: the runtimes read them
//! when they start, which can be long after this process has other threads (`processor
//! serve` opens its backend pack once the library has answered, or once an installation is
//! done), and then nothing may write to the environment any more.
//!
//! The server itself opens no pack, so it sets nothing: its OCR worker is an `ocr-worker`
//! of its own and does this for itself. So does a worker of `processor serve`, should that
//! read in one.

use std::path::Path;

use crate::cli::{Command, OcrWorkerArgs, ProcessorCmd, UpdateCmd};
use crate::ocr_target::processor_backend;

/// Sets the settings the user has not set, for a `command` that may open a backend pack on
/// a GPU ([`may_use_a_gpu`]).
///
/// # Safety
/// Only from `main`, while the process has one thread.
pub unsafe fn set_defaults(command: Option<&Command>, config: Option<&Path>) {
    let backend = std::env::var("MOKURO_OCR_BACKEND").ok();
    if command.is_some_and(|c| may_use_a_gpu(c, &crate::cfgfile::resolve(config), backend)) {
        // SAFETY: the caller's promise.
        unsafe { bunko_engines::torch::abi::set_gpu_env_defaults() };
    }
}

/// Whether `command` may open a backend pack on a GPU. Not where the owner chose the CPU
/// (`ocr.backend: cpu`, or `MOKURO_OCR_BACKEND`, here `env`).
fn may_use_a_gpu(command: &Command, config: &Path, env: Option<String>) -> bool {
    let processor = || processor_backend(env).0;
    let library = || {
        crate::cfgfile::load_effective_quiet(config)
            .map(|c| c.ocr.effective_backend().to_string())
            // The command says what is wrong with the file.
            .unwrap_or_default()
    };
    let backend = match command {
        Command::OcrWorker(args) => match worker_backend(args) {
            Some(b) if b.trim().is_empty() => processor(),
            Some(b) => b,
            None => library(),
        },
        Command::Processor(ProcessorCmd::Serve { .. } | ProcessorCmd::Setup(_)) => processor(),
        Command::Doctor { processor: true } => processor(),
        Command::Doctor { .. } | Command::Models(_) => library(),
        // They open the pack they install, whatever the owner chose, to see it work.
        Command::InstallOcr(_) | Command::Update(UpdateCmd::Prefetch { .. }) => String::new(),
        _ => return false,
    };
    bunko_engines::Backend::parse(&backend) != bunko_engines::Backend::Cpu
}

/// What the worker was started with: the `backend` of its `--settings` (empty: a
/// processor's, which goes by the environment), else `--ocr`.
fn worker_backend(args: &OcrWorkerArgs) -> Option<String> {
    match &args.settings {
        Some(json) => serde_json::from_str::<crate::local_ocr::WorkerSettings>(json)
            .ok()
            .map(|s| s.backend),
        None => args.ocr.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn only_a_command_that_runs_ocr_on_a_gpu_sets_them() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let ask = |args: &[&str], env: Option<&str>| {
            let cli = Cli::parse_from(["mokuro-bunko"].iter().chain(args));
            may_use_a_gpu(&cli.command.unwrap(), &config, env.map(str::to_string))
        };
        let serve = ["processor", "serve", "--config", "p.yaml"];
        let worker =
            |settings: &'static str| ["ocr-worker", "--results", "r", "--settings", settings];
        std::fs::write(&config, "ocr:\n  backend: auto\n").unwrap();
        assert!(ask(&serve, None));
        assert!(ask(&serve, Some("rocm")));
        assert!(ask(&["doctor"], None));
        assert!(ask(&["install-ocr"], None));
        assert!(ask(&["ocr-worker", "--results", "r"], None));
        let auto = worker(r#"{"storage":"s","backend":"auto","jobs":1}"#);
        assert!(ask(&auto, None));
        // The server and the commands beside it open no pack.
        for other in [
            &["serve"][..],
            &["admin", "list-users"],
            &["update", "check"],
        ] {
            assert!(!ask(other, None), "{other:?}");
        }
        assert!(!ask(&["processor", "status", "--config", "p.yaml"], None));

        // The CPU chosen: by the environment, the worker's settings or the file.
        assert!(!ask(&serve, Some("cpu")));
        assert!(!ask(
            &worker(r#"{"storage":"s","backend":"cpu","jobs":1}"#),
            None
        ));
        std::fs::write(&config, "ocr:\n  backend: cpu\n").unwrap();
        assert!(!ask(&["doctor"], None));
        assert!(!ask(&["ocr-worker", "--results", "r"], None));
        assert!(ask(
            &["ocr-worker", "--results", "r", "--ocr", "auto"],
            None
        ));
        // What the worker was started with goes before the file; a processor's worker is
        // given no backend and goes by the environment.
        assert!(ask(&auto, None));
        let processors = worker(r#"{"storage":"s","backend":"","jobs":1}"#);
        assert!(ask(&processors, None));
        assert!(!ask(&processors, Some("cpu")));
    }
}
